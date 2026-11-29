import { describe, expect, it } from "vitest"
import {
    candidatePairRttMs,
    formatDelayMs,
    receiverDelayCounters,
    sampleReceiverDelays,
    selectedCandidatePair,
    type ReceiverDelayCounters,
} from "./rtc-stats-sample"

function report(entries: Record<string, any>[]): RTCStatsReport {
    return new Map(entries.map(entry => [entry.id, entry])) as unknown as RTCStatsReport
}

const hostPair = {
    id: "pair-host",
    type: "candidate-pair",
    state: "succeeded",
    localCandidateId: "local-host",
    currentRoundTripTime: 0.004,
}
const relayPair = {
    id: "pair-relay",
    type: "candidate-pair",
    state: "succeeded",
    localCandidateId: "local-relay",
    currentRoundTripTime: 0.12,
}

describe("selectedCandidatePair", () => {
    it("follows the transport's selected pair even when it is not the last succeeded pair", () => {
        const stats = report([
            hostPair,
            relayPair,
            { id: "transport", type: "transport", selectedCandidatePairId: "pair-host" },
        ])
        expect(selectedCandidatePair(stats)?.id).toBe("pair-host")
        expect(candidatePairRttMs(selectedCandidatePair(stats))).toBe(4)
    })

    it("uses the pair flagged selected when the transport does not name one", () => {
        const stats = report([hostPair, { ...relayPair, selected: true }])
        expect(selectedCandidatePair(stats)?.id).toBe("pair-relay")
    })

    it("falls back to the nominated succeeded pair", () => {
        const stats = report([{ ...hostPair, nominated: true }, relayPair])
        expect(selectedCandidatePair(stats)?.id).toBe("pair-host")
    })

    it("uses a lone succeeded pair and refuses to guess between several", () => {
        expect(selectedCandidatePair(report([hostPair]))?.id).toBe("pair-host")
        expect(selectedCandidatePair(report([hostPair, relayPair]))).toBeNull()
    })

    it("reports no pair when the transport names one that is absent", () => {
        const stats = report([
            relayPair,
            { id: "transport", type: "transport", selectedCandidatePairId: "pair-gone" },
        ])
        expect(selectedCandidatePair(stats)).toBeNull()
    })
})

describe("candidatePairRttMs", () => {
    it("prefers the current RTT, falls back to the last RTT, and keeps a measured 0", () => {
        expect(candidatePairRttMs({ currentRoundTripTime: 0.0302, roundTripTime: 0.5 })).toBe(30)
        expect(candidatePairRttMs({ roundTripTime: 0.05 })).toBe(50)
        expect(candidatePairRttMs({ currentRoundTripTime: 0.0002 })).toBe(0)
        expect(candidatePairRttMs({})).toBeNull()
        expect(candidatePairRttMs(null)).toBeNull()
    })
})

describe("sampleReceiverDelays", () => {
    const base: ReceiverDelayCounters = {
        framesDecoded: 100,
        totalDecodeTime: 0.5,
        totalProcessingDelay: 3,
        jitterBufferDelay: 1,
        jitterBufferEmittedCount: 100,
    }

    it("averages each stage over the window rather than the whole session", () => {
        const next: ReceiverDelayCounters = {
            framesDecoded: 130,
            totalDecodeTime: 0.5 + 30 * 0.006,
            totalProcessingDelay: 3 + 30 * 0.045,
            jitterBufferDelay: 1 + 30 * 0.02,
            jitterBufferEmittedCount: 130,
        }
        expect(sampleReceiverDelays(base, next)).toEqual({
            processingMs: 45,
            jitterBufferMs: 20,
            decodeMs: 6,
        })
    })

    it("reports no measurement without a baseline or without new frames", () => {
        const empty = { processingMs: null, jitterBufferMs: null, decodeMs: null }
        expect(sampleReceiverDelays(null, base)).toEqual(empty)
        expect(sampleReceiverDelays(base, base)).toEqual(empty)
    })

    it("reports no measurement when counters restart below the baseline", () => {
        const restarted = receiverDelayCounters({ framesDecoded: 5, totalDecodeTime: 0.01 })
        expect(sampleReceiverDelays(base, restarted).decodeMs).toBeNull()
    })

    it("reads missing counters as zero", () => {
        expect(receiverDelayCounters({ framesDecoded: 3 })).toEqual({
            framesDecoded: 3,
            totalDecodeTime: 0,
            totalProcessingDelay: 0,
            jitterBufferDelay: 0,
            jitterBufferEmittedCount: 0,
        })
    })
})

describe("formatDelayMs", () => {
    it("shows unmeasured delays as a dash", () => {
        expect(formatDelayMs(null)).toBe("-")
        expect(formatDelayMs(0)).toBe("0 ms")
        expect(formatDelayMs(42)).toBe("42 ms")
    })
})
