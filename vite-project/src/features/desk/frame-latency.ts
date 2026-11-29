/**
 * Input-to-display latency from host echoes, computed on the browser's own
 * clock.
 *
 * While the stats panel is open, user input carries `client_time`
 * (`performance.now()`). The host echoes it on the `frame_stats` channel
 * together with the RTP timestamp of the next eligible video frame captured
 * after that input, and the host's own processing span (`host_us`, measured
 * on one host clock). `requestVideoFrameCallback` reports the same frame's
 * `rtpTimestamp`, `receiveTime` and `expectedDisplayTime` on the page clock
 * `client_time` was taken from, so no clock is compared across machines.
 */

/** One host echo as sent on the `frame_stats` DataChannel. */
export interface FrameStatsRecord {
    rtp_ts: number
    client_time: number
    host_us: number
}

/** The rVFC metadata of one displayed remote frame. */
export interface DisplayedFrame {
    rtpTimestamp: number
    receiveTime: number
    expectedDisplayTime: number
}

/** Per-frame segments in milliseconds; they add up to `inputToDisplay`. */
export interface LatencySegments {
    inputToDisplay: number
    host: number
    network: number
    receiveToDisplay: number
}

export interface LatencyReading {
    segments: LatencySegments
    /** No paired frame in the current window; these are the last values. */
    stale: boolean
}

export const LATENCY_WINDOW_MS = 1000
const RETAIN_MS = 2000
const MAX_INPUT_TO_DISPLAY_MS = 10_000

const isFiniteNumber = (value: unknown): value is number =>
    typeof value === "number" && Number.isFinite(value)

/** Parses a `frame_stats` message; anything malformed is `null`. */
export function parseFrameStatsRecord(text: unknown): FrameStatsRecord | null {
    if (typeof text !== "string") return null
    let value: unknown
    try {
        value = JSON.parse(text)
    } catch {
        return null
    }
    if (typeof value !== "object" || value === null) return null
    const { rtp_ts, client_time, host_us } = value as Record<string, unknown>
    if (!isFiniteNumber(rtp_ts) || !Number.isInteger(rtp_ts) || rtp_ts < 0 || rtp_ts > 0xffff_ffff) return null
    if (!isFiniteNumber(client_time) || !isFiniteNumber(host_us) || host_us < 0) return null
    return { rtp_ts, client_time, host_us }
}

/** Reads the fields a displayed frame needs; `null` when any is missing. */
export function displayedFrameFrom(metadata: {
    rtpTimestamp?: number
    receiveTime?: number
    expectedDisplayTime?: number
}): DisplayedFrame | null {
    const { rtpTimestamp, receiveTime, expectedDisplayTime } = metadata
    if (!isFiniteNumber(rtpTimestamp) || !isFiniteNumber(receiveTime) || !isFiniteNumber(expectedDisplayTime)) {
        return null
    }
    return { rtpTimestamp, receiveTime, expectedDisplayTime }
}

/**
 * Splits one paired frame into segments, or `null` when the pair is
 * implausible (a negative segment or more than ten seconds end to end).
 * The filter only drops obvious errors such as a mismatched time base.
 */
export function segmentsFor(record: FrameStatsRecord, frame: DisplayedFrame): LatencySegments | null {
    const inputToDisplay = frame.expectedDisplayTime - record.client_time
    const host = record.host_us / 1000
    const receiveToDisplay = frame.expectedDisplayTime - frame.receiveTime
    const network = inputToDisplay - host - receiveToDisplay
    if (inputToDisplay > MAX_INPUT_TO_DISPLAY_MS) return null
    if ([inputToDisplay, host, receiveToDisplay, network].some((v) => !Number.isFinite(v) || v < 0)) return null
    return { inputToDisplay, host, network, receiveToDisplay }
}

interface Pending<T> {
    value: T
    addedAt: number
}

interface PairedSample {
    segments: LatencySegments
    displayAt: number
}

/**
 * Pairs host echoes with displayed frames by RTP timestamp, whichever
 * arrives first, and averages the pairs displayed in the last second.
 */
export class FrameLatencyTracker {
    private records = new Map<number, Pending<FrameStatsRecord>>()
    private frames = new Map<number, Pending<DisplayedFrame>>()
    private samples: PairedSample[] = []
    private last: LatencySegments | null = null
    private earliestValid = Number.NEGATIVE_INFINITY

    /**
     * Forgets everything and ignores echoes of input sent before `now`:
     * late records from a previous channel, PC, codec or control state can
     * no longer fill the reading back in.
     */
    reset(now: number): void {
        this.records.clear()
        this.frames.clear()
        this.samples = []
        this.last = null
        this.earliestValid = now
    }

    addRecord(record: FrameStatsRecord, now: number): void {
        if (record.client_time < this.earliestValid) return
        const key = record.rtp_ts >>> 0
        const frame = this.frames.get(key)
        if (frame) {
            this.frames.delete(key)
            this.pair(record, frame.value)
        } else {
            this.records.set(key, { value: record, addedAt: now })
        }
        this.evict(now)
    }

    addFrame(frame: DisplayedFrame, now: number): void {
        const key = frame.rtpTimestamp >>> 0
        const record = this.records.get(key)
        if (record) {
            this.records.delete(key)
            this.pair(record.value, frame)
        } else {
            this.frames.set(key, { value: frame, addedAt: now })
        }
        this.evict(now)
    }

    /** The average of pairs displayed within the last window, else the last one. */
    reading(now: number): LatencyReading | null {
        this.samples = this.samples.filter((s) => s.displayAt > now - LATENCY_WINDOW_MS)
        if (this.samples.length === 0) {
            return this.last ? { segments: this.last, stale: true } : null
        }
        const total = this.samples.reduce(
            (sum, { segments }) => ({
                inputToDisplay: sum.inputToDisplay + segments.inputToDisplay,
                host: sum.host + segments.host,
                network: sum.network + segments.network,
                receiveToDisplay: sum.receiveToDisplay + segments.receiveToDisplay,
            }),
            { inputToDisplay: 0, host: 0, network: 0, receiveToDisplay: 0 },
        )
        const n = this.samples.length
        this.last = {
            inputToDisplay: total.inputToDisplay / n,
            host: total.host / n,
            network: total.network / n,
            receiveToDisplay: total.receiveToDisplay / n,
        }
        return { segments: this.last, stale: false }
    }

    private pair(record: FrameStatsRecord, frame: DisplayedFrame): void {
        const segments = segmentsFor(record, frame)
        if (segments) this.samples.push({ segments, displayAt: frame.expectedDisplayTime })
    }

    private evict(now: number): void {
        for (const pending of [this.records, this.frames] as Map<number, Pending<unknown>>[]) {
            for (const [key, { addedAt }] of pending) {
                if (now - addedAt > RETAIN_MS) pending.delete(key)
            }
        }
    }
}
