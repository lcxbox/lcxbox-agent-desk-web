import { useEffect, useState, type RefObject } from "react"

import {
    FrameLatencyTracker,
    displayedFrameFrom,
    parseFrameStatsRecord,
    type LatencyReading,
} from "./frame-latency"

export const FRAME_STATS_CHANNEL_LABEL = "frame_stats"
const READING_INTERVAL_MS = 500

type UseFrameLatencyProps = {
    videoRef: RefObject<HTMLVideoElement | null>
    peerConnection: RefObject<RTCPeerConnection | null>
    /** Stats panel visible on a connected session that holds control. */
    enabled: boolean
    /** A change (for example the video codec) starts a fresh measurement. */
    resetKey: string
}

/**
 * Samples input-to-display latency while `enabled`.
 *
 * The `frame_stats` channel is opened, and input stamping switched on, only
 * after the first remote frame shows that this browser reports every rVFC
 * field the pairing needs; otherwise the reading stays `null` ("-").
 */
export function useFrameLatency({ videoRef, peerConnection, enabled, resetKey }: UseFrameLatencyProps) {
    const [reading, setReading] = useState<LatencyReading | null>(null)
    const [stamping, setStamping] = useState(false)

    useEffect(() => {
        setReading(null)
        setStamping(false)
        const video = videoRef.current
        const pc = peerConnection.current
        if (!enabled || !video || !pc || typeof video.requestVideoFrameCallback !== "function") return

        let active = true
        let channel: RTCDataChannel | null = null
        let callbackId = 0
        const tracker = new FrameLatencyTracker()

        const openChannel = () => {
            try {
                channel = pc.createDataChannel(FRAME_STATS_CHANNEL_LABEL, { ordered: false, maxRetransmits: 0 })
            } catch {
                return
            }
            tracker.reset(performance.now())
            channel.onmessage = (event) => {
                if (!active) return
                const record = parseFrameStatsRecord(event.data)
                if (record) tracker.addRecord(record, performance.now())
            }
            setStamping(true)
        }

        const onFrame = (now: number, metadata: VideoFrameCallbackMetadata) => {
            if (!active) return
            const frame = displayedFrameFrom(metadata)
            if (frame) {
                if (!channel) openChannel()
                tracker.addFrame(frame, now)
            }
            callbackId = video.requestVideoFrameCallback(onFrame)
        }
        callbackId = video.requestVideoFrameCallback(onFrame)

        const interval = window.setInterval(() => {
            if (channel) setReading(tracker.reading(performance.now()))
        }, READING_INTERVAL_MS)

        return () => {
            active = false
            window.clearInterval(interval)
            video.cancelVideoFrameCallback(callbackId)
            if (channel) {
                channel.onmessage = null
                channel.close()
            }
        }
    }, [enabled, resetKey, videoRef, peerConnection])

    return { reading, stamping }
}
