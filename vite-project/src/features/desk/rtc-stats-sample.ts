/**
 * Pure helpers that turn a browser `RTCStatsReport` into the values the
 * remote-desktop stats panel shows. Kept free of React so each derivation can
 * be tested against hand-built reports.
 */

type StatsEntry = Record<string, any>

/**
 * The ICE candidate pair media is actually flowing over.
 *
 * Several pairs can be `succeeded` at once (for example a host pair and a
 * relay pair), and only one of them carries the session, so "any succeeded
 * pair" can report another path's RTT and candidate type. The selection
 * follows the standard `transport.selectedCandidatePairId` first, then the
 * pair flagged `selected` (Firefox, which does not expose the transport id),
 * then the nominated succeeded pair. A lone succeeded pair is used only when
 * nothing else identifies the selection, since it is unambiguous.
 */
export function selectedCandidatePair(stats: RTCStatsReport): StatsEntry | null {
    const pairs: StatsEntry[] = []
    let selectedId: string | undefined
    stats.forEach((report: StatsEntry) => {
        if (report.type === "transport" && report.selectedCandidatePairId) {
            selectedId ??= report.selectedCandidatePairId
        }
        if (report.type === "candidate-pair") pairs.push(report)
    })
    if (selectedId !== undefined) {
        return pairs.find(pair => pair.id === selectedId) ?? null
    }
    const flagged = pairs.find(pair => pair.selected === true)
    if (flagged) return flagged
    const succeeded = pairs.filter(pair => pair.state === "succeeded")
    const nominated = succeeded.find(pair => pair.nominated === true)
    if (nominated) return nominated
    return succeeded.length === 1 ? succeeded[0] : null
}

/** Round-trip time of a candidate pair in milliseconds, or `null` if unmeasured. */
export function candidatePairRttMs(pair: StatsEntry | null): number | null {
    const seconds = pair?.currentRoundTripTime ?? pair?.roundTripTime
    return typeof seconds === "number" ? Math.round(seconds * 1000) : null
}

/** Cumulative inbound video counters the receiver-delay averages are derived from. */
export interface ReceiverDelayCounters {
    framesDecoded: number
    totalDecodeTime: number
    totalProcessingDelay: number
    jitterBufferDelay: number
    jitterBufferEmittedCount: number
}

/** Per-frame receiver delays over one sampling window, in milliseconds. */
export interface ReceiverDelaySample {
    /** First packet received → frame decoded. */
    processingMs: number | null
    /** Time a frame waited in the jitter buffer. */
    jitterBufferMs: number | null
    /** Decoder time per frame. */
    decodeMs: number | null
}

/** Reads the receiver-delay counters from an inbound video report. */
export function receiverDelayCounters(report: StatsEntry): ReceiverDelayCounters {
    return {
        framesDecoded: report.framesDecoded ?? 0,
        totalDecodeTime: report.totalDecodeTime ?? 0,
        totalProcessingDelay: report.totalProcessingDelay ?? 0,
        jitterBufferDelay: report.jitterBufferDelay ?? 0,
        jitterBufferEmittedCount: report.jitterBufferEmittedCount ?? 0,
    }
}

function perFrameMs(totalSecondsDelta: number, framesDelta: number): number | null {
    if (framesDelta <= 0 || totalSecondsDelta < 0) return null
    return Math.round((totalSecondsDelta / framesDelta) * 1000)
}

/**
 * Average per-frame receiver delays over the window since `previous`.
 *
 * The cumulative totals average over the whole session, which hides the
 * current state of a long-running connection, so each value is the window's
 * delta divided by the frames in that window. A field is `null` when there is
 * no baseline yet or no frame passed through that stage during the window
 * (a static desktop can go a full window without a new frame); callers keep
 * the previous reading in that case.
 */
export function sampleReceiverDelays(
    previous: ReceiverDelayCounters | null,
    current: ReceiverDelayCounters,
): ReceiverDelaySample {
    if (previous === null) {
        return { processingMs: null, jitterBufferMs: null, decodeMs: null }
    }
    const framesDelta = current.framesDecoded - previous.framesDecoded
    return {
        processingMs: perFrameMs(
            current.totalProcessingDelay - previous.totalProcessingDelay,
            framesDelta,
        ),
        jitterBufferMs: perFrameMs(
            current.jitterBufferDelay - previous.jitterBufferDelay,
            current.jitterBufferEmittedCount - previous.jitterBufferEmittedCount,
        ),
        decodeMs: perFrameMs(current.totalDecodeTime - previous.totalDecodeTime, framesDelta),
    }
}

/** Renders a delay reading; an unmeasured value shows as "-". */
export function formatDelayMs(value: number | null): string {
    return value === null ? "-" : `${value} ms`
}
