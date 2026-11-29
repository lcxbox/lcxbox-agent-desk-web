import { act, renderHook } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import { FRAME_STATS_CHANNEL_LABEL, useFrameLatency } from "./use-frame-latency"

type FrameCallback = (now: number, metadata: Partial<VideoFrameCallbackMetadata>) => void

function setup(options: { withRvfc?: boolean } = {}) {
    let pendingFrame: FrameCallback | null = null
    const video = document.createElement("video")
    if (options.withRvfc !== false) {
        Object.assign(video, {
            requestVideoFrameCallback: vi.fn((cb: FrameCallback) => {
                pendingFrame = cb
                return 1
            }),
            cancelVideoFrameCallback: vi.fn(() => {
                pendingFrame = null
            }),
        })
    }
    const channels: { label: string; options: RTCDataChannelInit; close: ReturnType<typeof vi.fn>; onmessage: ((e: { data: unknown }) => void) | null }[] = []
    const pc = {
        createDataChannel: vi.fn((label: string, init: RTCDataChannelInit) => {
            const channel = { label, options: init, close: vi.fn(), onmessage: null }
            channels.push(channel)
            return channel
        }),
    }
    const videoRef = { current: video }
    const peerConnection = { current: pc as unknown as RTCPeerConnection }
    const hook = renderHook(
        ({ enabled, resetKey }) => useFrameLatency({ videoRef, peerConnection, enabled, resetKey }),
        { initialProps: { enabled: true, resetKey: "H264" } },
    )
    const presentFrame = (now: number, metadata: Partial<VideoFrameCallbackMetadata>) => {
        act(() => pendingFrame?.(now, metadata))
    }
    const tick = () => act(() => vi.advanceTimersByTime(500))
    return { hook, channels, pc, presentFrame, tick }
}

const fullFrame = (rtpTimestamp: number, receiveTime: number, expectedDisplayTime: number) => ({
    rtpTimestamp,
    receiveTime,
    expectedDisplayTime,
})

let clock = 0
beforeEach(() => {
    vi.useFakeTimers()
    clock = 0
    vi.spyOn(performance, "now").mockImplementation(() => clock)
})
afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
})

describe("useFrameLatency", () => {
    it("waits for a frame carrying every needed field before opening the channel", () => {
        const { hook, channels, presentFrame } = setup()
        presentFrame(10, { expectedDisplayTime: 10, receiveTime: 5 })
        expect(channels).toHaveLength(0)
        expect(hook.result.current.stamping).toBe(false)

        presentFrame(20, fullFrame(1, 15, 20))
        expect(channels).toHaveLength(1)
        expect(channels[0].label).toBe(FRAME_STATS_CHANNEL_LABEL)
        expect(channels[0].options).toEqual({ ordered: false, maxRetransmits: 0 })
        expect(hook.result.current.stamping).toBe(true)
    })

    it("never samples without requestVideoFrameCallback", () => {
        const { hook, channels, tick } = setup({ withRvfc: false })
        tick()
        expect(channels).toHaveLength(0)
        expect(hook.result.current).toEqual({ reading: null, stamping: false })
    })

    it("pairs an echo with its displayed frame into a reading", () => {
        const { hook, channels, presentFrame, tick } = setup()
        clock = 50
        presentFrame(50, fullFrame(1, 45, 50))
        clock = 100
        act(() => channels[0].onmessage?.({ data: JSON.stringify({ rtp_ts: 9, client_time: 100, host_us: 30_000 }) }))
        presentFrame(175, fullFrame(9, 160, 175))
        clock = 180
        tick()
        expect(hook.result.current.reading).toEqual({
            segments: { inputToDisplay: 75, host: 30, network: 30, receiveToDisplay: 15 },
            stale: false,
        })
    })

    it("closing the panel closes the channel, stops stamping and ignores late echoes", () => {
        const { hook, channels, presentFrame } = setup()
        presentFrame(20, fullFrame(1, 15, 20))
        const channel = channels[0]
        hook.rerender({ enabled: false, resetKey: "H264" })
        expect(channel.close).toHaveBeenCalled()
        expect(channel.onmessage).toBeNull()
        expect(hook.result.current).toEqual({ reading: null, stamping: false })
    })

    it("a codec change starts a fresh measurement on a new channel", () => {
        const { hook, channels, presentFrame, tick } = setup()
        clock = 100
        presentFrame(100, fullFrame(1, 95, 100))
        act(() => channels[0].onmessage?.({ data: JSON.stringify({ rtp_ts: 2, client_time: 100, host_us: 0 }) }))
        presentFrame(150, fullFrame(2, 140, 150))
        clock = 150
        tick()
        expect(hook.result.current.reading).not.toBeNull()

        hook.rerender({ enabled: true, resetKey: "AV1" })
        expect(channels[0].close).toHaveBeenCalled()
        expect(hook.result.current.reading).toBeNull()
        presentFrame(200, fullFrame(3, 195, 200))
        expect(channels).toHaveLength(2)
    })
})
