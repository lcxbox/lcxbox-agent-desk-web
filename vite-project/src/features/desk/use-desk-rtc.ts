
import { useEffect, useRef, useState, useCallback } from 'react';
import { v4 } from 'uuid';
import {
    SIGNALING_TYPE_CODE_REMOTE_ACCESS_INITIALIZED,
    SIGNALING_TYPE_CODE_OFFER,
    SIGNALING_TYPE_CODE_ANSWER,
    SIGNALING_TYPE_CODE_ICE_CANDIDATE,
    SIGNALING_TYPE_CODE_MEDIA_CAPABILITIES_STATE_CHANGED,
} from './constants';
import type {
    SignalingMessage,
    SignalingSubscriber,
    SendTrackedOptions,
    SendTrackedResult,
} from './use-desk-signaling';
import {
    createIceRetryCoordinator,
    type IceRetryCoordinator,
} from './ice-retry-coordinator';
import { normalizeOpusStereoSdp } from './opus-sdp';
import {
    samplePacketLossPercent,
    type PacketCounters,
} from './connection-quality';
import {
    candidatePairRttMs,
    receiverDelayCounters,
    sampleReceiverDelays,
    selectedCandidatePair,
    type ReceiverDelayCounters,
    type ReceiverDelaySample,
} from './rtc-stats-sample';
import type {
    RemoteAccessInitializedData,
    RemoteSessionSettings,
} from '@/services/types';
import {
    classifyVideoEncoderCapabilities,
    videoEncoderId,
} from './desk-config-model';

// Auto-retry tuning. With lossless candidate delivery in place a healthy
// attempt completes its ICE checks in well under a couple of seconds on a
// wired LAN, so these windows are deliberately wide: a retry should fire
// only when checking genuinely stalls (a real network fault), never while
// legitimate gathering/checking is still in progress. The `checking` stall
// window uses capped exponential backoff (5s -> 10s -> 15s -> 15s ...) so a
// weak network gets progressively more patience without churny restarts,
// and the budget is small because — the message-loss root cause aside —
// deep retrying rarely helps.
const ICE_ANSWER_TIMEOUT_MS = 5000;
const ICE_STALL_BASE_MS = 5000;
const ICE_STALL_MAX_MS = 15000;
const MAX_ICE_RETRY = 4;

async function createAndSetStereoOffer(
    pc: RTCPeerConnection,
    options?: RTCOfferOptions,
): Promise<void> {
    const offer = await pc.createOffer(options);
    const normalizedSdp = normalizeOpusStereoSdp(offer.sdp);
    const normalizedOffer = normalizedSdp === offer.sdp
        ? offer
        : { ...offer, sdp: normalizedSdp };
    await pc.setLocalDescription(normalizedOffer);
}

/** Pull the `ice-ufrag` out of an SDP blob so trickled candidates can be
 *  matched to the generation they belong to. */
function parseIceUfrag(sdp: string | undefined | null): string | null {
    if (!sdp) return null;
    const m = sdp.match(/^a=ice-ufrag:(.+)$/m);
    return m ? m[1].trim() : null;
}

/** Stable signaling-queue dedup key for this desk's OFFER, so a superseded
 *  OFFER queued while offline is replaced rather than piling up. */
function offerReplaceKey(id: string | null): string {
    return `offer:${id ?? ''}`;
}

type UseDeskRTCProps = {
    deskId: string | null;
    subscribe: (handler: SignalingSubscriber) => () => void;
    sendTracked: (opts: SendTrackedOptions) => SendTrackedResult;
    cancelQueued: (replaceKey: string) => void;
    cancelQueuedScope: (scope: string) => void;
};

type IceCandidatePayload = {
    connection_epoch: string;
    candidate: RTCIceCandidateInit;
};

type OfferPayload = {
    offer: RTCSessionDescription | null;
    connection_epoch: string;
    session_settings: RemoteSessionSettings | null;
};

export type RTCStatsData = {
    fps: number;
    bitrate: number; // kbps
    rtt: number; // ms
    width: number;
    height: number;
    videoCodec: string;
    audioCodec: string;
    packetLoss: number;
    networkType: string;
    // Frame-level diagnostics surfaced from the browser's
    // `RTCInboundRtpStreamStats`. These are the closest signal we have
    // for "what is actually arriving and decoding" — a backend-side
    // counter would give the encoder's view, but for triage of the
    // P/I-frame storm class of bugs the receiver's view is the one
    // that matters.
    framesDecoded: number;       // total decoded video frames since start
    keyFramesDecoded: number;    // I frames (the absolute counter)
    pFramesDecoded: number;      // derived = framesDecoded - keyFramesDecoded
    framesDecodedDelta: number;  // framesDecoded change over the last sample window (~1s)
    keyFramesDelta: number;      // I-frame rate (per sample window)
    pliCount: number;            // total PLI we've sent to the sender
    nackCount: number;
    firCount: number;
    pliDelta: number;            // PLI rate (per sample window)
    framesDropped: number;
    // `qpSum / framesDecoded` — lower is sharper. `null` means the
    // browser did not report `qpSum` for this codec/decoder path,
    // which is expected on Chromium with GPU-accelerated H.264 on
    // many Windows GPUs (NVDEC / QuickSync drivers don't expose QP
    // out of the hw decoder). Distinguish that from "0 frames decoded
    // yet" so the UI can render "N/A" honestly instead of a misleading
    // "0" or "-".
    avgQp: number | null;
    freezeCount: number;
    totalFreezesDurationMs: number;
    jitterMs: number;
    // Per-frame receiver delays over the last sample window, in ms.
    // `null` until a window with decoded frames has been measured.
    receiverProcessingMs: number | null; // first packet received -> decoded
    jitterBufferMs: number | null;
    decodeMs: number | null;
};

function detachPeerHandlers(pc: RTCPeerConnection) {
    pc.onicecandidate = null;
    pc.oniceconnectionstatechange = null;
    pc.onconnectionstatechange = null;
    pc.onsignalingstatechange = null;
    pc.ontrack = null;
}

function isVideoOfferAllowed(
    initData: RemoteAccessInitializedData | null,
    encoder: string | null | undefined,
): boolean {
    if (!initData) return false;
    const state = classifyVideoEncoderCapabilities(
        initData.video_encoder_capabilities,
        initData.video_encoder_list ?? [],
    );
    if (state.kind === 'explicit_empty' || state.kind === 'all_unknown') {
        return false;
    }
    if (state.kind === 'supported') {
        const requestedId = videoEncoderId(encoder);
        return !!requestedId && state.knownIds.includes(requestedId);
    }
    return true;
}

export function useDeskRTC({ deskId, subscribe, sendTracked, cancelQueued, cancelQueuedScope }: UseDeskRTCProps) {
    const peerConnection = useRef<RTCPeerConnection | null>(null);
    const [remoteStream, setRemoteStream] = useState<MediaStream | null>(null);
    const [initData, setInitData] = useState<RemoteAccessInitializedData | null>(null);
    const connectionEpochRef = useRef<string | null>(null);
    const mouseChannel = useRef<RTCDataChannel | null>(null);
    const keyboardChannel = useRef<RTCDataChannel | null>(null);
    const mouseMoveChannel = useRef<RTCDataChannel | null>(null);
    const clipboardChannel = useRef<RTCDataChannel | null>(null); // Added clipboardChannel ref
    const [clipboardChannelState, setClipboardChannelState] = useState<RTCDataChannel | null>(null);
    const [fileTransferChannel, setFileTransferChannel] = useState<RTCDataChannel | null>(null);
    const whiteboardChannel = useRef<RTCDataChannel | null>(null);
    // Cursor sync is state (not a ref) so consumers re-render and attach their
    // message listener immediately after the channel is created, before the
    // remote peer can replay its cached initial cursor on `open`.
    const [cursorSyncChannel, setCursorSyncChannel] = useState<RTCDataChannel | null>(null);
    const [isRTCConnected, setIsRTCConnected] = useState(false);
    // Terminal ICE failure, distinct from a transient `disconnected`. ICE
    // routinely dips to `disconnected` (consent refresh, relay path changes)
    // and recovers on its own; only `failed` means negotiation gave up. The UI
    // uses this to decide whether to reopen the config dialog — a transient
    // drop must not, or the recovered video ends up behind a spurious dialog.
    const [rtcFailed, setRtcFailed] = useState(false);

    const [rtcStats, setRtcStats] = useState<RTCStatsData>({
        fps: 0, bitrate: 0, rtt: 0,
        width: 0, height: 0,
        videoCodec: '', audioCodec: '',
        packetLoss: 0, networkType: '',
        framesDecoded: 0, keyFramesDecoded: 0, pFramesDecoded: 0,
        framesDecodedDelta: 0, keyFramesDelta: 0,
        pliCount: 0, nackCount: 0, firCount: 0, pliDelta: 0,
        framesDropped: 0, avgQp: null,
        freezeCount: 0, totalFreezesDurationMs: 0,
        jitterMs: 0,
        receiverProcessingMs: null, jitterBufferMs: null, decodeMs: null,
    });
    const remoteCandidatesQueue = useRef<RTCIceCandidateInit[]>([]);

    // Mutable handles the ICE-retry coordinator's callbacks read at fire
    // time, so the coordinator can be created once yet always see the
    // current deskId / signaling fns / cached OFFER. Refreshed every render
    // below.
    const rtcDeps = useRef({
        deskId,
        sendTracked,
        cancelQueued,
        settings: undefined as any,
        cachedOfferModel: undefined as any,
        pcScope: undefined as string | undefined,
    });
    rtcDeps.current.deskId = deskId;
    rtcDeps.current.sendTracked = sendTracked;
    rtcDeps.current.cancelQueued = cancelQueued;

    // Self-healing negotiation. Created once; its callbacks resend the
    // cached OFFER (signaling loss) or issue a fresh `iceRestart` OFFER
    // (ICE stall), and drive the connected/failed UI state.
    const coordinatorRef = useRef<IceRetryCoordinator | null>(null);
    if (!coordinatorRef.current) {
        coordinatorRef.current = createIceRetryCoordinator({
            resendCachedOffer: (requestId, onSent) => {
                const d = rtcDeps.current;
                d.sendTracked({
                    type: SIGNALING_TYPE_CODE_OFFER,
                    data: d.cachedOfferModel,
                    toConnectionId: d.deskId ?? undefined,
                    requestId,
                    replaceKey: offerReplaceKey(d.deskId),
                    scope: d.pcScope,
                    onSent,
                });
            },
            sendIceRestartOffer: async (requestId, onSent) => {
                const pc = peerConnection.current;
                if (!pc) throw new Error('No peer connection for ICE restart');
                await createAndSetStereoOffer(pc, { iceRestart: true });
                const d = rtcDeps.current;
                const connectionEpoch = connectionEpochRef.current;
                if (!connectionEpoch) throw new Error('No host connection epoch');
                const offerModel: OfferPayload = {
                    offer: pc.localDescription,
                    connection_epoch: connectionEpoch,
                    session_settings: d.settings,
                };
                d.cachedOfferModel = offerModel;
                d.sendTracked({
                    type: SIGNALING_TYPE_CODE_OFFER,
                    data: offerModel,
                    toConnectionId: d.deskId ?? undefined,
                    requestId,
                    replaceKey: offerReplaceKey(d.deskId),
                    scope: d.pcScope,
                    onSent,
                });
            },
            onConnected: () => {
                setIsRTCConnected(true);
                setRtcFailed(false);
            },
            onFailed: () => {
                setIsRTCConnected(false);
                setRtcFailed(true);
            },
            genRequestId: () => v4(),
            config: {
                answerTimeoutMs: ICE_ANSWER_TIMEOUT_MS,
                iceStallBaseMs: ICE_STALL_BASE_MS,
                iceStallMaxMs: ICE_STALL_MAX_MS,
                maxRetry: MAX_ICE_RETRY,
            },
        });
    }

    const lastBytesReceivedRef = useRef<number>(0);
    const lastStatsTimeRef = useRef<number>(0);
    // `null` = no baseline yet, so the first window after a fresh
    // PeerConnection reports "no measurement" instead of differencing
    // against a fabricated zero (which would read as the cumulative loss
    // since the stream started, not the current window).
    const lastPacketCountersRef = useRef<PacketCounters | null>(null);
    // Snapshots of monotonically-increasing video counters so we can
    // derive per-sample-window deltas. We display both the absolute
    // total (e.g. "120 I frames since start") and the rate (e.g.
    // "2 I frames/sample") because an absolute number is needed for
    // long-running diagnostics while the delta tells you the *current*
    // behaviour at a glance.
    const lastFramesDecodedRef = useRef<number>(0);
    const lastKeyFramesRef = useRef<number>(0);
    const lastPliCountRef = useRef<number>(0);
    // `null` = no baseline for the receiver-delay window yet; see
    // `lastPacketCountersRef`.
    const lastReceiverDelayCountersRef = useRef<ReceiverDelayCounters | null>(null);

    // Inbound signaling is buffered in a ref FIFO and drained by a single
    // serialized async loop, so a burst (trickled ICE candidates arriving
    // within one tick) is processed in arrival order with none dropped.
    // Routing this stream through a single `lastMessage` state would let
    // React coalesce rapid updates down to the burst's first and last
    // value — silently dropping the middle, which on a LAN is exactly
    // where the only routable host candidate tends to land.
    const inboundQueueRef = useRef<SignalingMessage[]>([]);
    const drainingRef = useRef(false);

    // The former effect body, parameterized by the message instead of a
    // single `lastMessage`. Stable identity (reads everything via refs)
    // so the subscription below never needs to re-register mid-stream.
    const handleSignalingMessage = useCallback(async (message: SignalingMessage) => {
        if (!rtcDeps.current.deskId) return;

        const { signaling_type, signaling_data } = message;

        // The daemon owns the WebRTC PC and
        // keeps it alive across worker swaps (UAC / lock screen /
        // session change). Browser-facing DesktopSwitching /
        // DesktopReady signals are no longer emitted, so the
        // tear-down-and-reconnect path that lived here is gone.
        if (signaling_type === SIGNALING_TYPE_CODE_REMOTE_ACCESS_INITIALIZED) {
            // Business refusals use the normal response type and may carry a
            // session-target candidate list instead of initialization data.
            // The admission owner handles those; never install them as an RTC
            // epoch/capability snapshot.
            if (message.response_state?.error_code) return;
            console.log('Received REMOTE_ACCESS_INITIALIZED', signaling_data);
            const initialized = signaling_data as RemoteAccessInitializedData;
            if (
                connectionEpochRef.current
                && connectionEpochRef.current !== initialized.connection_epoch
            ) {
                const staleScope = rtcDeps.current.pcScope;
                if (staleScope) cancelQueuedScope(staleScope);
                const stalePc = peerConnection.current;
                peerConnection.current = null;
                if (stalePc) {
                    detachPeerHandlers(stalePc);
                    stalePc.close();
                }
                mouseChannel.current = null;
                keyboardChannel.current = null;
                mouseMoveChannel.current = null;
                clipboardChannel.current = null;
                whiteboardChannel.current = null;
                setClipboardChannelState(null);
                setCursorSyncChannel(null);
                setFileTransferChannel(null);
                setRemoteStream(null);
                setIsRTCConnected(false);
                coordinatorRef.current?.resetForNewPc();
                remoteCandidatesQueue.current = [];
            }
            connectionEpochRef.current = initialized.connection_epoch;
            setInitData(initialized);

        } else if (signaling_type === SIGNALING_TYPE_CODE_MEDIA_CAPABILITIES_STATE_CHANGED) {
            const update = signaling_data as {
                connection_epoch: string;
                video_device_list: RemoteAccessInitializedData["video_device_list"];
                physical_display_mode_supported: boolean;
                physical_display_capabilities: RemoteAccessInitializedData["physical_display_capabilities"];
                physical_display_external_changes: string[];
            } | null;
            if (update && update.connection_epoch === connectionEpochRef.current) {
                setInitData((current) => current?.connection_epoch === update.connection_epoch
                    ? {
                        ...current,
                        video_device_list: update.video_device_list,
                        physical_display_mode_supported: update.physical_display_mode_supported,
                        physical_display_capabilities: update.physical_display_capabilities,
                        physical_display_external_changes: update.physical_display_external_changes,
                    }
                    : current);
            }
        } else if (
            signaling_type === SIGNALING_TYPE_CODE_OFFER
            && message.response_state?.error_code
            && message.request_id
        ) {
            // A media preflight/negotiation rejection is a terminal response
            // to this OFFER, not lost signaling. Stop the ANSWER watchdog so it
            // does not resend the same incompatible encoder configuration.
            coordinatorRef.current?.onOfferRejected(message.request_id);
        } else if (signaling_type === SIGNALING_TYPE_CODE_ANSWER) {
            console.log('Received ANSWER');
            const coordinator = coordinatorRef.current;
            // Drop a stale ANSWER from a superseded OFFER generation
            // (an in-flight initial OFFER whose ANSWER arrives after a
            // retry already rolled the generation forward).
            if (
                coordinator &&
                message.request_id &&
                !coordinator.shouldAcceptAnswer(message.request_id)
            ) {
                console.warn('[WebRTC] Dropping stale ANSWER for request', message.request_id);
                return;
            }
            const pc = peerConnection.current;
            if (pc) {
                const expectedEpoch = connectionEpochRef.current;
                await pc.setRemoteDescription(new RTCSessionDescription(signaling_data));
                if (
                    peerConnection.current !== pc
                    || connectionEpochRef.current !== expectedEpoch
                    || (coordinator && message.request_id && !coordinator.shouldAcceptAnswer(message.request_id))
                ) {
                    return;
                }
                const ufrag = parseIceUfrag(signaling_data?.sdp);
                coordinator?.onAnswerApplied(ufrag);
                // A settings-only renegotiation reuses the already-connected
                // ICE transport. In that case applying the new ANSWER does not
                // emit another `iceconnectionstatechange`, so leaving the
                // coordinator in `checking` would fire its stall watchdog five
                // seconds later and start an unnecessary ICE restart. Reconcile
                // the current state synchronously after every ANSWER; initial
                // negotiation still reports `new`/`checking`, while a stable
                // transport immediately clears the watchdog as connected.
                coordinator?.onIceStateChange(pc.iceConnectionState);
                console.log(`[WebRTC] Remote description set (ufrag=${ufrag}). Flushing ${remoteCandidatesQueue.current.length} queued candidates.`);

                // Flush queued candidates, keeping only those that belong
                // to the current generation (matching ufrag); anything
                // from a superseded generation is dropped.
                const queued = remoteCandidatesQueue.current;
                remoteCandidatesQueue.current = [];
                for (const candidate of queued) {
                    if (peerConnection.current !== pc || connectionEpochRef.current !== expectedEpoch) {
                        break;
                    }
                    const disposition = coordinator
                        ? coordinator.classifyCandidate(candidate.usernameFragment)
                        : 'apply';
                    if (disposition !== 'apply') continue;
                    try {
                        await pc.addIceCandidate(new RTCIceCandidate(candidate));
                    } catch (e) {
                        console.warn('[WebRTC] Error adding queued ICE candidate', e);
                    }
                }
            }
        } else if (signaling_type === SIGNALING_TYPE_CODE_ICE_CANDIDATE) {
            const pc = peerConnection.current;
            if (pc) {
                const coordinator = coordinatorRef.current;
                const payload = signaling_data as IceCandidatePayload;
                if (payload.connection_epoch !== connectionEpochRef.current) {
                    console.log('[WebRTC] Dropping ICE candidate from stale connection epoch');
                    return;
                }
                const candidate = payload.candidate;
                const disposition = coordinator
                    ? coordinator.classifyCandidate(candidate.usernameFragment)
                    : (pc.remoteDescription?.type ? 'apply' : 'queue');
                if (disposition === 'reject') {
                    console.log('[WebRTC] Dropping stale ICE candidate (ufrag mismatch)');
                } else if (disposition === 'queue' || !pc.remoteDescription?.type) {
                    console.log('[WebRTC] Queuing ICE candidate until the matching ANSWER is applied');
                    remoteCandidatesQueue.current.push(candidate);
                } else {
                    try {
                        await pc.addIceCandidate(new RTCIceCandidate(candidate));
                    } catch (e) {
                        console.warn('[WebRTC] Error adding ICE candidate', e);
                    }
                }
            }
        }
    }, [cancelQueuedScope]);

    // Serialized FIFO drain: guarantees in-order, lossless processing even
    // when several messages land before the first one finishes its async
    // work (so `setRemoteDescription` always precedes the `addIceCandidate`
    // calls for that generation).
    const drainInbound = useCallback(async () => {
        if (drainingRef.current) return;
        drainingRef.current = true;
        try {
            while (inboundQueueRef.current.length > 0) {
                const message = inboundQueueRef.current.shift()!;
                try {
                    await handleSignalingMessage(message);
                } catch (e) {
                    console.error('[WebRTC] signaling handler error', e);
                }
            }
        } finally {
            drainingRef.current = false;
        }
    }, [handleSignalingMessage]);

    // Subscribe to the lossless signaling stream and feed the FIFO.
    useEffect(() => {
        if (!deskId) return;
        const unsubscribe = subscribe((message) => {
            inboundQueueRef.current.push(message);
            void drainInbound();
        });
        return unsubscribe;
    }, [subscribe, deskId, drainInbound]);

    const connect = useCallback(async (settings: RemoteSessionSettings) => {
        if (!initData || !deskId) return;
        if (!isVideoOfferAllowed(initData, settings.video_encoder)) {
            console.warn('[WebRTC] Blocking incompatible video offer', settings.video_encoder);
            return;
        }

        console.log('Connecting with settings', settings);

        const priorScope = rtcDeps.current.pcScope;
        if (priorScope) cancelQueuedScope(priorScope);
        if (peerConnection.current) {
            const oldPc = peerConnection.current;
            peerConnection.current = null;
            detachPeerHandlers(oldPc);
            oldPc.close();
        }

        // Fresh PeerConnection: roll the coordinator's epoch (invalidating
        // any prior PC's late callbacks) and reset the retry budget.
        const coordinator = coordinatorRef.current;
        if (!coordinator) return;
        coordinator.resetForNewPc();
        // A fresh PeerConnection restarts the inbound RTP counters, so the
        // previous stream's totals are not a valid baseline to difference
        // against — drop them and let the first window report no measurement.
        lastPacketCountersRef.current = null;
        lastReceiverDelayCountersRef.current = null;
        const epoch = coordinator.currentEpoch();
        const hostEpoch = initData.connection_epoch;
        connectionEpochRef.current = hostEpoch;
        const pcScope = `pc:${hostEpoch}:${epoch}`;
        rtcDeps.current.pcScope = pcScope;

        const pc = new RTCPeerConnection({
            iceServers: initData.ice_servers || [],
        });
        peerConnection.current = pc;
        // Fresh attempt: clear any terminal failure from a previous connection.
        setRtcFailed(false);

        pc.onicecandidate = (event) => {
            if (peerConnection.current !== pc || epoch !== coordinator.currentEpoch()) return;
            if (event.candidate !== null) {
                console.log("[WebRTC] Send ICE canididate:", event.candidate);
                sendTracked({
                    type: SIGNALING_TYPE_CODE_ICE_CANDIDATE,
                    data: {
                        connection_epoch: hostEpoch,
                        candidate: event.candidate.toJSON(),
                    } satisfies IceCandidatePayload,
                    toConnectionId: deskId,
                    scope: pcScope,
                });
            }
        };

        pc.oniceconnectionstatechange = () => {
            console.log(`[WebRTC] ICE Connection State changed to: ${pc.iceConnectionState}`);
            // Ignore callbacks from a PeerConnection that has since been
            // replaced (epoch moved on).
            if (peerConnection.current !== pc || epoch !== coordinator.currentEpoch()) return;
            if (pc.iceConnectionState === 'disconnected') {
                // Transient: mark the link down but NOT failed — ICE usually
                // heals on its own, so the UI must not reopen the config
                // dialog. The coordinator deliberately does not retry on
                // `disconnected`.
                setIsRTCConnected(false);
                return;
            }
            // `connected`/`completed`/`failed` drive the coordinator, which
            // owns the connected/failed UI state and the auto-retry on
            // `failed`.
            coordinator.onIceStateChange(pc.iceConnectionState);
        }

        pc.onconnectionstatechange = () => {
            console.log(`[WebRTC] Connection State changed to: ${pc.connectionState}`);
            if (peerConnection.current !== pc || epoch !== coordinator.currentEpoch()) return;
            if (pc.connectionState === 'failed') coordinator.onPeerFailed();
        }

        pc.onsignalingstatechange = () => {
            if (peerConnection.current !== pc) return;
            console.log(`[WebRTC] Signaling State changed to: ${pc.signalingState}`);
        }

        pc.ontrack = (event) => {
            if (peerConnection.current !== pc || epoch !== coordinator.currentEpoch()) return;
            console.log('[WebRTC] ontrack fired!', event.track.kind, 'stream:', event.streams[0]?.id);
            console.log(`[WebRTC] Track details - kind: ${event.track.kind}, enabled: ${event.track.enabled}, muted: ${event.track.muted}, readyState: ${event.track.readyState}`);

            event.track.onmute = () => console.log(`[WebRTC] Track ${event.track.kind} muted by browser (often means no data or Safari paused it)`);
            event.track.onunmute = () => console.log(`[WebRTC] Track ${event.track.kind} unmuted`);
            event.track.onended = () => console.log(`[WebRTC] Track ${event.track.kind} ended`);

            // Disable Jitter Buffer to achieve absolute zero playout latencies
            try {
                if (event.receiver && 'playoutDelayHint' in event.receiver) {
                    // Type assertion to bypass strict missing TS checks in standard DOM lib
                    const receiverWithPlayoutDelay = event.receiver as any;
                    if (receiverWithPlayoutDelay.playoutDelayHint !== undefined) {
                        receiverWithPlayoutDelay.playoutDelayHint = 0;
                    }
                }
            } catch (e) {
                console.warn('Failed to set playoutDelayHint, likely missing in this browser (e.g. Safari)', e);
            }

            setRemoteStream(event.streams[0]);
        };

        // Add Transceivers
        pc.addTransceiver('video', { direction: 'sendrecv' });
        pc.addTransceiver('audio', { direction: 'sendrecv' });

        // Create Data Channels
        mouseChannel.current = pc.createDataChannel("mouse_event", { ordered: true });
        // keyboard events channel
        keyboardChannel.current = pc.createDataChannel('keyboard_event', {
            ordered: false,
            maxRetransmits: 0,
        });
        // clipboard events channel
        const nextClipboardChannel = pc.createDataChannel('clipboard_event', {
            ordered: true,
        });
        clipboardChannel.current = nextClipboardChannel;
        setClipboardChannelState(nextClipboardChannel);
        const nextFileTransferChannel = pc.createDataChannel('file_transfer_event', { ordered: true });
        setFileTransferChannel(nextFileTransferChannel);
        // { ordered: false, maxRetransmits: 0 } means unreliable and unordered UDP style channel for high-frequency updates
        mouseMoveChannel.current = pc.createDataChannel("mouse_move_event", { ordered: false, maxRetransmits: 0 });
        whiteboardChannel.current = pc.createDataChannel("whiteboard_event", { ordered: true });
        const nextCursorSyncChannel = pc.createDataChannel("cursor_sync_event", { ordered: true });
        setCursorSyncChannel(nextCursorSyncChannel);

        mouseChannel.current.onopen = () => console.log("Mouse channel open");
        keyboardChannel.current.onopen = () => console.log("Keyboard channel open");
        mouseMoveChannel.current.onopen = () => console.log("Mouse Move channel open");
        nextClipboardChannel.onopen = () => console.log("Clipboard channel open"); // Added onopen for clipboardChannel
        nextFileTransferChannel.onopen = () => console.log("File Transfer channel open");
        whiteboardChannel.current.onopen = () => console.log("Whiteboard channel open");
        nextCursorSyncChannel.onopen = () => console.log("Cursor Sync channel open");

        // Create Offer
        await createAndSetStereoOffer(pc);
        if (
            peerConnection.current !== pc
            || connectionEpochRef.current !== hostEpoch
            || epoch !== coordinator.currentEpoch()
        ) {
            return;
        }

        // Cache the immutable OfferModel so the coordinator can re-send it
        // verbatim on an awaiting-answer timeout (signaling loss).
        const offerModel: OfferPayload = {
            offer: pc.localDescription,
            connection_epoch: hostEpoch,
            session_settings: settings,
        };
        rtcDeps.current.settings = settings;
        rtcDeps.current.cachedOfferModel = offerModel;

        // Send Offer immediately (Trickle ICE). The ANSWER watchdog is armed
        // by the coordinator only once this OFFER actually reaches the wire
        // (`onSent`), so a queued-while-offline OFFER never burns a retry.
        const requestId = coordinator.beginOffer();
        sendTracked({
            type: SIGNALING_TYPE_CODE_OFFER,
            data: offerModel,
            toConnectionId: deskId ?? undefined,
            requestId,
            replaceKey: offerReplaceKey(deskId),
            scope: pcScope,
            onSent: (id) => coordinator.markOfferSent(id),
        });

    }, [initData, deskId, sendTracked, cancelQueuedScope]);

    const renegotiate = useCallback(async (settings: RemoteSessionSettings) => {
        if (!isVideoOfferAllowed(initData, settings.video_encoder)) {
            console.warn('[WebRTC] Blocking incompatible video renegotiation offer', settings.video_encoder);
            return;
        }
        const pc = peerConnection.current;
        if (!pc || pc.signalingState !== 'stable') {
            // An initial Offer rejection leaves the PC in `have-local-offer`;
            // only a fresh PC can recover that case safely.
            await connect(settings);
            return;
        }

        const hostEpoch = connectionEpochRef.current;
        if (!hostEpoch) return;
        const coordinator = coordinatorRef.current;
        if (!coordinator) return;
        const epoch = coordinator.currentEpoch();
        await createAndSetStereoOffer(pc);
        if (
            peerConnection.current !== pc
            || connectionEpochRef.current !== hostEpoch
            || epoch !== coordinator.currentEpoch()
        ) {
            return;
        }
        const offerModel: OfferPayload = {
            offer: pc.localDescription,
            connection_epoch: hostEpoch,
            session_settings: settings,
        };
        rtcDeps.current.settings = settings;
        rtcDeps.current.cachedOfferModel = offerModel;

        const requestId = coordinator.beginOffer();
        sendTracked({
            type: SIGNALING_TYPE_CODE_OFFER,
            data: offerModel,
            toConnectionId: deskId ?? undefined,
            requestId,
            replaceKey: offerReplaceKey(deskId),
            scope: rtcDeps.current.pcScope,
            onSent: (id) => coordinator.markOfferSent(id),
        });
    }, [connect, deskId, initData, sendTracked]);

    /** Forget a failed attempt without starting a new one, so a caller that
     *  re-admits first does not have the dialog reopened for the old failure. */
    const clearRtcFailed = useCallback(() => setRtcFailed(false), []);

    const closeRTC = useCallback(() => {
        // Tear down auto-retry first: bump the epoch so any in-flight
        // callback/timer is inert, then purge a still-queued OFFER so a later
        // signaling reconnect doesn't replay a stale negotiation.
        coordinatorRef.current?.dispose();
        cancelQueued(offerReplaceKey(rtcDeps.current.deskId));
        if (rtcDeps.current.pcScope) {
            cancelQueuedScope(rtcDeps.current.pcScope);
            rtcDeps.current.pcScope = undefined;
        }
        if (peerConnection.current) {
            const oldPc = peerConnection.current;
            peerConnection.current = null;
            detachPeerHandlers(oldPc);
            oldPc.close();
        }
        mouseChannel.current = null;
        keyboardChannel.current = null;
        mouseMoveChannel.current = null;
        clipboardChannel.current = null;
        whiteboardChannel.current = null;
        setClipboardChannelState(null);
        setIsRTCConnected(false);
        setRemoteStream(null);
        setCursorSyncChannel(null);
        setFileTransferChannel(null);
    }, [cancelQueued, cancelQueuedScope]);

    // RTCPeerConnection Stats Monitor
    useEffect(() => {
        if (!isRTCConnected || !peerConnection.current) return;

        const interval = setInterval(async () => {
            if (!peerConnection.current) return;
            try {
                const stats = await peerConnection.current.getStats();
                let currentFps = 0;
                let currentBitrate = 0;
                let currentWidth = 0;
                let currentHeight = 0;
                let currentVideoCodec = '';
                let currentAudioCodec = '';
                let currentPacketLoss: number | null = null;
                let currentNetworkType = '';

                let videoCodecId = '';
                let audioCodecId = '';
                let localCandidateId = '';

                // Frame-level counters latched from the inbound video
                // report. Defaulted to the previous sample's values so
                // a brief absence of the report (e.g. mid-renegotiation)
                // doesn't reset the displayed totals to 0.
                let framesDecoded = 0;
                let keyFramesDecoded = 0;
                let pliCount = 0;
                let nackCount = 0;
                let firCount = 0;
                let framesDropped = 0;
                // `undefined` here means the browser did NOT include
                // `qpSum` in its inbound-rtp report (codec/decoder path
                // that doesn't expose it). Tracked separately from
                // "qpSum present and equal to 0" so the UI can render
                // "N/A" only when truly unreported.
                let qpSum: number | undefined = undefined;
                let freezeCount = 0;
                let totalFreezesDurationMs = 0;
                let jitterMs = 0;
                let receiverDelays: ReceiverDelaySample = { processingMs: null, jitterBufferMs: null, decodeMs: null };

                stats.forEach(report => {
                    if (report.type === 'inbound-rtp' && report.kind === 'video') {
                        if (report.framesPerSecond !== undefined) {
                            currentFps = report.framesPerSecond;
                        }
                        if (report.frameWidth !== undefined) currentWidth = report.frameWidth;
                        if (report.frameHeight !== undefined) currentHeight = report.frameHeight;
                        if (report.codecId) videoCodecId = report.codecId;

                        // Frame-level counters: these are monotonically
                        // increasing in browsers that implement them.
                        // Spec: https://www.w3.org/TR/webrtc-stats/#dom-rtcinboundrtpstreamstats
                        framesDecoded = report.framesDecoded ?? 0;
                        keyFramesDecoded = report.keyFramesDecoded ?? 0;
                        pliCount = report.pliCount ?? 0;
                        nackCount = report.nackCount ?? 0;
                        firCount = report.firCount ?? 0;
                        framesDropped = report.framesDropped ?? 0;
                        qpSum = report.qpSum;
                        freezeCount = report.freezeCount ?? 0;
                        totalFreezesDurationMs = Math.round((report.totalFreezesDuration ?? 0) * 1000);
                        jitterMs = Math.round((report.jitter ?? 0) * 1000);

                        const bytes = report.bytesReceived;
                        const now = report.timestamp;
                        if (lastBytesReceivedRef.current && lastStatsTimeRef.current) {
                            const bytesDiff = bytes - lastBytesReceivedRef.current;
                            const timeDiff = now - lastStatsTimeRef.current;
                            if (timeDiff > 0) {
                                // kbps (8 bits / 1000)
                                currentBitrate = Math.round((bytesDiff * 8) / timeDiff);
                            }
                        }
                        lastBytesReceivedRef.current = bytes;
                        lastStatsTimeRef.current = now;

                        // Packet loss for this window. The clamping and the
                        // "no measurement" case live in the shared helper
                        // because the adaptive-quality loop averages this
                        // value — a negative sample there reads as a healthy
                        // link and pushes quality the wrong way.
                        const packetCounters: PacketCounters = {
                            packetsLost: report.packetsLost ?? 0,
                            packetsReceived: report.packetsReceived ?? 0,
                        };
                        currentPacketLoss = samplePacketLossPercent(
                            lastPacketCountersRef.current,
                            packetCounters,
                        );
                        lastPacketCountersRef.current = packetCounters;

                        const delayCounters = receiverDelayCounters(report);
                        receiverDelays = sampleReceiverDelays(
                            lastReceiverDelayCountersRef.current,
                            delayCounters,
                        );
                        lastReceiverDelayCountersRef.current = delayCounters;
                    }

                    if (report.type === 'inbound-rtp' && report.kind === 'audio') {
                        if (report.codecId) audioCodecId = report.codecId;
                    }
                });

                const activePair = selectedCandidatePair(stats);
                if (activePair?.localCandidateId) {
                    localCandidateId = activePair.localCandidateId;
                }
                const currentRtt = candidatePairRttMs(activePair);

                if (videoCodecId || audioCodecId || localCandidateId) {
                    stats.forEach(report => {
                        if (report.type === 'codec') {
                            if (report.id === videoCodecId) {
                                currentVideoCodec = report.mimeType?.replace('video/', '') || '';
                            }
                            if (report.id === audioCodecId) {
                                currentAudioCodec = report.mimeType?.replace('audio/', '') || '';
                            }
                        }
                        if (report.type === 'local-candidate' && report.id === localCandidateId) {
                            currentNetworkType = report.candidateType || '';
                        }
                    });
                }

                // Derive per-sample-window deltas. First sample after
                // (re)connect will read 0 deltas because the refs are
                // still at their initial 0 — that's the correct
                // behaviour: we don't have a baseline to subtract.
                const framesDecodedDelta = Math.max(0, framesDecoded - lastFramesDecodedRef.current);
                const keyFramesDelta = Math.max(0, keyFramesDecoded - lastKeyFramesRef.current);
                const pliDelta = Math.max(0, pliCount - lastPliCountRef.current);
                lastFramesDecodedRef.current = framesDecoded;
                lastKeyFramesRef.current = keyFramesDecoded;
                lastPliCountRef.current = pliCount;
                const pFramesDecoded = Math.max(0, framesDecoded - keyFramesDecoded);
                // null preserves the "browser didn't report it" signal
                // even after frames have been decoded. We only round
                // to an integer when both sides of the ratio are
                // meaningful.
                const avgQp = qpSum !== undefined && framesDecoded > 0
                    ? Math.round(qpSum / framesDecoded)
                    : null;

                setRtcStats(prev => ({
                    ...prev,
                    fps: currentFps || prev.fps,
                    bitrate: currentBitrate,
                    rtt: currentRtt ?? prev.rtt,
                    width: currentWidth || prev.width,
                    height: currentHeight || prev.height,
                    videoCodec: currentVideoCodec || prev.videoCodec,
                    audioCodec: currentAudioCodec || prev.audioCodec,
                    packetLoss: currentPacketLoss ?? prev.packetLoss,
                    networkType: currentNetworkType || prev.networkType,
                    framesDecoded,
                    keyFramesDecoded,
                    pFramesDecoded,
                    framesDecodedDelta,
                    keyFramesDelta,
                    pliCount,
                    nackCount,
                    firCount,
                    pliDelta,
                    framesDropped,
                    avgQp,
                    freezeCount,
                    totalFreezesDurationMs,
                    jitterMs,
                    receiverProcessingMs: receiverDelays.processingMs ?? prev.receiverProcessingMs,
                    jitterBufferMs: receiverDelays.jitterBufferMs ?? prev.jitterBufferMs,
                    decodeMs: receiverDelays.decodeMs ?? prev.decodeMs,
                }));

            } catch (err) {
                console.warn("Failed to get RTC stats", err);
            }
        }, 1000);

        return () => clearInterval(interval);
    }, [isRTCConnected]);

    // Ensure RTC connection is closed when the hook is unmounted
    useEffect(() => {
        return () => {
            if (peerConnection.current) {
                console.log("[WebRTC] Hook unmounting, closing peer connection");
                peerConnection.current.close();
                peerConnection.current = null;
            }
            setIsRTCConnected(false);
            setRemoteStream(null);
        };
    }, []);

    return {
        peerConnection,
        remoteStream,
        initData,
        connect,
        renegotiate,
        closeRTC,
        clearRtcFailed,
        mouseChannel,
        keyboardChannel,
        mouseMoveChannel,
        clipboardChannel,
        clipboardChannelState,
        fileTransferChannel,
        whiteboardChannel,
        cursorSyncChannel,
        isRTCConnected,
        rtcFailed,
        rtcStats
    };
}
