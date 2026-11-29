import { describe, expect, it } from "vitest"

import {
    FrameLatencyTracker,
    LATENCY_WINDOW_MS,
    displayedFrameFrom,
    parseFrameStatsRecord,
    segmentsFor,
    type DisplayedFrame,
    type FrameStatsRecord,
} from "./frame-latency"

const record = (rtp_ts: number, client_time: number, host_us: number): FrameStatsRecord => ({
    rtp_ts,
    client_time,
    host_us,
})
const frame = (rtpTimestamp: number, receiveTime: number, expectedDisplayTime: number): DisplayedFrame => ({
    rtpTimestamp,
    receiveTime,
    expectedDisplayTime,
})

describe("parseFrameStatsRecord", () => {
    it("accepts a well-formed record", () => {
        expect(parseFrameStatsRecord('{"rtp_ts":4294967295,"client_time":12.5,"host_us":30000}')).toEqual(
            record(4294967295, 12.5, 30000),
        )
        expect(parseFrameStatsRecord('{"rtp_ts":0,"client_time":1,"host_us":0}')).toEqual(record(0, 1, 0))
    })

    it("rejects malformed input", () => {
        for (const text of [
            "not json",
            "null",
            '{"rtp_ts":1.5,"client_time":1,"host_us":1}',
            '{"rtp_ts":4294967296,"client_time":1,"host_us":1}',
            '{"rtp_ts":-1,"client_time":1,"host_us":1}',
            '{"rtp_ts":1,"client_time":"1","host_us":1}',
            '{"rtp_ts":1,"client_time":1,"host_us":-1}',
            '{"rtp_ts":1,"client_time":1}',
        ]) {
            expect(parseFrameStatsRecord(text)).toBeNull()
        }
        expect(parseFrameStatsRecord(new ArrayBuffer(4))).toBeNull()
    })
})

describe("displayedFrameFrom", () => {
    it("requires every field the pairing uses", () => {
        expect(displayedFrameFrom({ rtpTimestamp: 0, receiveTime: 10, expectedDisplayTime: 20 })).toEqual(frame(0, 10, 20))
        expect(displayedFrameFrom({ receiveTime: 10, expectedDisplayTime: 20 })).toBeNull()
        expect(displayedFrameFrom({ rtpTimestamp: 1, expectedDisplayTime: 20 })).toBeNull()
        expect(displayedFrameFrom({ rtpTimestamp: 1, receiveTime: Number.NaN, expectedDisplayTime: 20 })).toBeNull()
    })
})

describe("segmentsFor", () => {
    it("splits input-to-display into host, network and receive-to-display", () => {
        // Input at 100, host spent 30 ms, frame fully received at 160 and
        // expected on screen at 175.
        expect(segmentsFor(record(9, 100, 30_000), frame(9, 160, 175))).toEqual({
            inputToDisplay: 75,
            host: 30,
            network: 30,
            receiveToDisplay: 15,
        })
    })

    it("drops implausible pairs", () => {
        expect(segmentsFor(record(9, 100, 80_000), frame(9, 160, 175)), "host exceeds total").toBeNull()
        expect(segmentsFor(record(9, 200, 0), frame(9, 160, 175)), "input after display").toBeNull()
        expect(segmentsFor(record(9, 100, 0), frame(9, 180, 175)), "received after display").toBeNull()
        expect(segmentsFor(record(9, 0, 0), frame(9, 10_001, 10_001)), "over ten seconds").toBeNull()
    })
})

describe("FrameLatencyTracker", () => {
    it("pairs a record and a frame whichever arrives first", () => {
        const tracker = new FrameLatencyTracker()
        tracker.addRecord(record(1, 100, 10_000), 100)
        tracker.addFrame(frame(1, 140, 150), 150)
        tracker.addFrame(frame(0, 160, 170), 170)
        tracker.addRecord(record(0, 120, 20_000), 171)

        const reading = tracker.reading(180)
        expect(reading?.stale).toBe(false)
        // Pair 1: total 50, host 10, receive→display 10, network 30.
        // Pair 2: total 50, host 20, receive→display 10, network 20.
        expect(reading?.segments).toEqual({ inputToDisplay: 50, host: 15, network: 25, receiveToDisplay: 10 })
        const { inputToDisplay, host, network, receiveToDisplay } = reading!.segments
        expect(host + network + receiveToDisplay).toBeCloseTo(inputToDisplay)
    })

    it("matches 32-bit timestamps exactly across the wrap", () => {
        const tracker = new FrameLatencyTracker()
        tracker.addRecord(record(0xffff_ffff, 100, 0), 100)
        tracker.addFrame(frame(0, 140, 150), 150)
        expect(tracker.reading(150)).toBeNull()
        tracker.addFrame(frame(0xffff_ffff, 140, 150), 150)
        expect(tracker.reading(150)?.segments.inputToDisplay).toBe(50)
    })

    it("keeps the last average, marked stale, once the window empties", () => {
        const tracker = new FrameLatencyTracker()
        tracker.addRecord(record(1, 100, 10_000), 100)
        tracker.addFrame(frame(1, 140, 150), 150)
        expect(tracker.reading(200)?.stale).toBe(false)
        const later = tracker.reading(150 + LATENCY_WINDOW_MS + 1)
        expect(later).toEqual({ segments: { inputToDisplay: 50, host: 10, network: 30, receiveToDisplay: 10 }, stale: true })
    })

    it("after a reset, ignores echoes of input sent earlier and forgets the last reading", () => {
        const tracker = new FrameLatencyTracker()
        tracker.addRecord(record(1, 100, 0), 100)
        tracker.addFrame(frame(1, 140, 150), 150)
        expect(tracker.reading(150)).not.toBeNull()

        tracker.reset(500)
        expect(tracker.reading(500)).toBeNull()
        tracker.addRecord(record(2, 450, 0), 520)
        tracker.addFrame(frame(2, 540, 550), 550)
        expect(tracker.reading(550)).toBeNull()
        tracker.addRecord(record(3, 510, 0), 560)
        tracker.addFrame(frame(3, 540, 560), 560)
        expect(tracker.reading(560)?.segments.inputToDisplay).toBe(50)
    })

    it("forgets unpaired records and frames after two seconds", () => {
        const tracker = new FrameLatencyTracker()
        tracker.addRecord(record(7, 100, 0), 100)
        tracker.addFrame(frame(8, 100, 100), 2_200)
        tracker.addFrame(frame(7, 2_240, 2_250), 2_250)
        expect(tracker.reading(2_250)).toBeNull()
    })

    it("drops implausible pairs instead of averaging them", () => {
        const tracker = new FrameLatencyTracker()
        tracker.addRecord(record(1, 100, 90_000), 100)
        tracker.addFrame(frame(1, 140, 150), 150)
        expect(tracker.reading(150)).toBeNull()
    })
})
