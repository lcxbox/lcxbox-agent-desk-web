import { useCallback, useEffect, useRef, useState } from 'react';
import i18n from '@/locales/i18n';
import { clientVersionErrorMessage, isClientVersionErrorCode } from '@/lib/desk-error-i18n';
import {
    SIGNALING_TYPE_CODE_PREVIEW_EXECUTION,
    SIGNALING_TYPE_CODE_CONTROL_EXECUTION,
    SIGNALING_TYPE_CODE_EXECUTION_PROGRESS_UPDATED,
    SIGNALING_TYPE_CODE_EXECUTION_PREVIEW_GENERATED,
    SIGNALING_TYPE_CODE_EXECUTION_COMPLETED,
    SIGNALING_TYPE_CODE_EXECUTION_STATE_REPORTED,
    SIGNALING_TYPE_CODE_RESOLVE_EXECUTION,
} from '../desk/constants';
import {
    signalingFailure,
    type SignalingMessage,
    type SignalingSubscriber,
} from '../desk/use-desk-signaling';
import {
    ExecPtyClient,
    type PtyCarrierPhase,
} from './exec-pty-client';

// Wire types — mirror `desk_agent_protocol::exec`. These ride the ConfirmExec /
// ExecPreview / ResolveExec / ExecResult signaling types as `signaling_data`;
// These signaling types are not part of the REST OpenAPI surface.
//
// Callers map suggestions into the feature-neutral `ExecRequestInput`.

export type RiskLevel = 'low' | 'medium' | 'high' | 'critical' | 'blocked';

export type ExecIoMode =
    | { type: 'non_interactive' }
    | { type: 'pty'; initial_rows: number; initial_cols: number };

export type AgentError = {
    kind: string;
    message: string;
    retryable: boolean;
    safe_for_model: boolean;
    /** Optional business code (a `DeskErrorCode`) the control end localizes. */
    error_code?: number | null;
};

export type ExecPreview = {
    exec_request_id: string | null;
    shell: string;
    command: string;
    cwd: string | null;
    approval_timeout_ms: number;
    timeout_ms: number;
    risk: RiskLevel;
    io_mode: ExecIoMode;
    requires_live_carrier: boolean;
    execution_basis: 'template' | 'owner_blocklist_only';
    requires_confirmation: boolean;
    executable: boolean;
    blocked_reason: string | null;
};

export type ExecOutput = {
    exit_code: number;
    streams:
        | {
              type: 'split';
              stdout: string;
              stderr: string;
              stdout_truncated: boolean;
              stderr_truncated: boolean;
          }
        | {
              type: 'pty_combined';
              terminal: string;
              truncated: boolean;
          };
    duration_ms: number;
    redactions: string[];
};

// `AgentOutcome` is serde-tagged `{ status: 'ok' | 'err', data }`.
export type ExecOutcome =
    | { status: 'ok'; data: { kind: 'exec'; params: ExecOutput } | unknown }
    | { status: 'err'; data: AgentError };

export type ExecResultPayload = {
    exec_request_id: string;
    outcome: ExecOutcome;
};

// Wire types — mirror `desk_agent_protocol::exec_lifecycle`.

/** What the host's own ledger says about one dispatch. */
export type ExecState =
    | 'reserved'
    | 'running'
    | 'terminal'
    | 'indeterminate'
    | 'spawn_failed'
    | 'unknown';

export type ExecLifecyclePayload = {
    execution_generation: string;
} & (
    | { event: 'accepted'; containment_identity: string | null }
    | { event: 'heartbeat'; running_ms: number }
);

export type ExecStateReplyPayload = {
    execution_generation: string;
    state: ExecState;
    containment_identity: string | null;
    running_ms: number | null;
    detail: string | null;
    /** The host's recorded outcome of a terminal execution, when it still holds it. */
    result_json?: string | null;
};

/**
 * The recorded outcome carried by a terminal state report. It is the answer the
 * host gave, replayed when the live result frame was lost.
 */
export function terminalOutcomeFromStateReport(payload: ExecStateReplyPayload): ExecOutcome | null {
    if (payload.state !== 'terminal' || !payload.result_json) return null;
    try {
        const outcome = JSON.parse(payload.result_json) as ExecOutcome;
        return outcome && (outcome.status === 'ok' || outcome.status === 'err') ? outcome : null;
    } catch {
        return null;
    }
}

/** Browser wire shape of the flattened Rust `ExecControlPayload`. */
export type ExecControlPayload =
    | {
          execution_generation: string;
          action: 'cancel';
          requested_by: string;
      }
    | {
          execution_generation: string;
          action: 'query_state';
      };

/** Whether a state settles the execution, so there is nothing left to wait for. */
function isSettled(state: ExecState): boolean {
    return state === 'terminal' || state === 'indeterminate' || state === 'spawn_failed';
}

// One execution's lifecycle, keyed by the row it belongs to.
//
// `dispatching` and `running` are deliberately distinct. Approving used to put a
// row straight into `running`, which was a guess: the host had not said anything
// yet, and a command that never started still looked like one that was working.
// `running` is now only ever entered because the host said it had started.
export type ExecPhase =
    | 'previewing'
    | 'awaiting'
    | 'preparing_carrier'
    | 'dispatching'
    | 'running'
    | 'done'
    | 'error';

export type ExecEntry = {
    phase: ExecPhase;
    preview: ExecPreview | null;
    /** Server-minted id once a preview is executable / approved. */
    execRequestId: string | null;
    /** The id of the one dispatch, known from the frame that approved it. Cancel
     *  and state queries name this rather than the task, so they can never hit a
     *  retry of the same command. */
    executionGeneration: string | null;
    /** How long the host says it has been running, from its own clock. */
    runningMs: number | null;
    /** Set once a stop has been asked for; the command is not over until the host
     *  says so, so this is shown alongside the phase rather than replacing it. */
    cancelRequested: boolean;
    /** Authenticated browser connection named by the server's preview frame. */
    browserConnectionId: string | null;
    /** Volatile PTY transport state. Contains metadata only, never input. */
    carrierPhase: PtyCarrierPhase | null;
    carrierError: string | null;
    /** Result output on success. */
    output: ExecOutput | null;
    /** Human-readable error (preview-blocked, or execution failure). */
    error: string | null;
};

/** A command to ask the host to classify and (on approval) run. */
export type ExecRequestInput = {
    shell: string;
    command: string;
    cwd: string | null;
    reason: string;
    ioMode: ExecIoMode;
};

/** Decoded exec output from an outcome, or null if it was an error / non-exec. */
function execOutputFromOutcome(outcome: ExecOutcome): ExecOutput | null {
    if (outcome.status !== 'ok') return null;
    const data = outcome.data as { kind?: string; params?: ExecOutput };
    if (data && data.kind === 'exec' && data.params) return data.params;
    return null;
}

type UseConfirmExecProps = {
    deskId: string | null;
    subscribe: (handler: SignalingSubscriber) => () => void;
    sendMessage: (
        type: number,
        data: unknown,
        connectionId?: string,
        requestId?: string,
    ) => string;
    /** Stable manager device handle used only to route the short-lived carrier. */
    deviceId?: string;
    /** Accept server-originated previews that were not initiated by requestPreview.
     * AI Agent uses this for model-selected confirmed execution. */
    acceptUnsolicitedPreviews?: boolean;
};

/**
 * Drives confirmed execution of a command over signaling: sends ConfirmExec,
 * tracks the ExecPreview, and on user approval sends ResolveExec and backfills
 * the ExecResult — all keyed by the caller's row index so each row shows its own
 * state. The server is the source of truth: it classifies, mints the
 * `exec_request_id`, and executes only server-admitted previews. The host
 * re-runs classification on the relayed command, so a control-end-reported
 * decision is never trusted.
 */
export function useConfirmExec({
    deskId,
    subscribe,
    sendMessage,
    deviceId,
    acceptUnsolicitedPreviews = false,
}: UseConfirmExecProps) {
    // Keyed by the caller's row index.
    const [entries, setEntries] = useState<Record<number, ExecEntry>>({});
    // Map an in-flight ConfirmExec signaling request_id -> row index, so the
    // ExecPreview frame (correlated by that request_id) lands on the right row.
    const previewReqToRow = useRef<Record<string, number>>({});
    // Map exec_request_id -> row index, so an ExecResult backfills the right row.
    const execIdToRow = useRef<Record<string, number>>({});
    // Map execution generation -> row index, so the host's lifecycle frames and
    // state replies land on the row that asked for that one dispatch.
    const generationToRow = useRef<Record<string, number>>({});
    // Map an in-flight ExecControl request_id -> row index, so a refused cancel or
    // state query settles the row that asked for it.
    const controlReqToRow = useRef<Record<string, number>>({});
    const ptyClients = useRef(new Map<number, ExecPtyClient>());
    const nextServerRow = useRef(-1);

    const requestPreview = useCallback(
        (rowIndex: number, input: ExecRequestInput) => {
            if (!deskId) return;
            const data = {
                operation: {
                    risk_hint: null,
                    input: {
                        kind: 'exec',
                        params: {
                            target: { type: 'shell', shell: input.shell },
                            command: input.command,
                            cwd: input.cwd,
                            io_mode: input.ioMode,
                            // ConfirmExec is an owner-typed command; hosts reject any
                            // other execution mode on this path.
                            sandbox_mode: 'unrestricted',
                            timeout_ms: 0,
                            max_stdout_bytes: 0,
                            max_stderr_bytes: 0,
                        },
                    },
                },
                reason: input.reason,
            };
            const requestId = sendMessage(SIGNALING_TYPE_CODE_PREVIEW_EXECUTION, data, deskId);
            previewReqToRow.current[requestId] = rowIndex;
            setEntries((prev) => ({
                ...prev,
                [rowIndex]: {
                    phase: 'previewing',
                    preview: null,
                    execRequestId: null,
                    executionGeneration: null,
                    runningMs: null,
                    cancelRequested: false,
                    browserConnectionId: null,
                    carrierPhase: null,
                    carrierError: null,
                    output: null,
                    error: null,
                },
            }));
        },
        [deskId, sendMessage],
    );

    const approve = useCallback(
        (rowIndex: number) => {
            const entry = entries[rowIndex];
            if (!deskId || !entry?.execRequestId) return;
            const sendApproval = (carrierId?: string) => {
                const generation = sendMessage(
                    SIGNALING_TYPE_CODE_RESOLVE_EXECUTION,
                    {
                        exec_request_id: entry.execRequestId,
                        decision: 'approve',
                        ...(carrierId ? { carrier_id: carrierId } : {}),
                    },
                    deskId,
                );
                generationToRow.current[generation] = rowIndex;
                setEntries((prev) => ({
                    ...prev,
                    [rowIndex]: {
                        ...prev[rowIndex],
                        phase: 'dispatching',
                        executionGeneration: generation,
                    },
                }));
            };
            if (entry.preview?.requires_live_carrier) {
                if (entry.preview.io_mode.type !== 'pty' || !entry.browserConnectionId) {
                    setEntries((prev) => ({
                        ...prev,
                        [rowIndex]: {
                            ...prev[rowIndex],
                            phase: 'error',
                            carrierPhase: 'error',
                            carrierError: 'The interactive carrier cannot identify this browser session.',
                            error: 'The interactive carrier cannot identify this browser session.',
                        },
                    }));
                    return;
                }
                if (ptyClients.current.has(rowIndex)) return;
                setEntries((prev) => ({
                    ...prev,
                    [rowIndex]: {
                        ...prev[rowIndex],
                        phase: 'preparing_carrier',
                        carrierPhase: 'connecting',
                        carrierError: null,
                    },
                }));
                const client = new ExecPtyClient({
                    onPhase: (phase, message, code) => {
                        if (ptyClients.current.get(rowIndex) !== client) return;
                        const displayMessage = isClientVersionErrorCode(code)
                            ? clientVersionErrorMessage(i18n.t.bind(i18n), code, message)
                            : message;
                        setEntries((prev) => {
                            const current = prev[rowIndex];
                            if (!current) return prev;
                            const isFatalVersion = phase === 'error' && isClientVersionErrorCode(code);
                            return {
                                ...prev,
                                [rowIndex]: {
                                    ...current,
                                    carrierPhase: phase,
                                    carrierError: displayMessage ?? current.carrierError,
                                    phase:
                                        phase === 'opened'
                                            && current.phase !== 'done'
                                            && current.phase !== 'error'
                                            ? 'running'
                                            : phase === 'error' && (current.phase === 'preparing_carrier' || isFatalVersion)
                                                ? 'error'
                                                : current.phase,
                                    error:
                                        phase === 'error' && (current.phase === 'preparing_carrier' || isFatalVersion)
                                            ? displayMessage ?? 'Interactive carrier failed.'
                                            : current.error,
                                },
                            };
                        });
                    },
                    onOpened: (binding) => {
                        if (ptyClients.current.get(rowIndex) !== client) {
                            client.dispose();
                            return;
                        }
                        generationToRow.current[binding.execution_generation] = rowIndex;
                    },
                    onClosed: () => {
                        if (ptyClients.current.get(rowIndex) === client) {
                            ptyClients.current.delete(rowIndex);
                        }
                    },
                });
                ptyClients.current.set(rowIndex, client);
                void client.prepare({
                        browserConnectionId: entry.browserConnectionId,
                        targetConnectionId: deskId,
                        execRequestId: entry.execRequestId,
                        deviceId,
                    })
                    .then((carrierId) => {
                        if (ptyClients.current.get(rowIndex) !== client) {
                            client.dispose();
                            return;
                        }
                        sendApproval(carrierId);
                    })
                    .catch(() => {
                        if (ptyClients.current.get(rowIndex) === client) {
                            ptyClients.current.delete(rowIndex);
                        }
                    });
                return;
            }
            sendApproval();
        },
        [deskId, deviceId, entries, sendMessage],
    );

    const reject = useCallback(
        (rowIndex: number) => {
            const entry = entries[rowIndex];
            if (deskId && entry?.execRequestId) {
                sendMessage(
                    SIGNALING_TYPE_CODE_RESOLVE_EXECUTION,
                    { exec_request_id: entry.execRequestId, decision: 'reject' },
                    deskId,
                );
            }
            ptyClients.current.get(rowIndex)?.dispose();
            ptyClients.current.delete(rowIndex);
            setEntries((prev) => {
                const next = { ...prev };
                delete next[rowIndex];
                return next;
            });
        },
        [deskId, entries, sendMessage],
    );

    /** Ask the host to stop a running command and reclaim its process tree. */
    const cancel = useCallback(
        (rowIndex: number) => {
            const entry = entries[rowIndex];
            if (!deskId || !entry?.executionGeneration) return;
            const pty = ptyClients.current.get(rowIndex);
            if (pty) {
                pty.cancel('cancelled');
                ptyClients.current.delete(rowIndex);
                setEntries((prev) => ({
                    ...prev,
                    [rowIndex]: { ...prev[rowIndex], cancelRequested: true },
                }));
                return;
            }
            const payload: ExecControlPayload = {
                execution_generation: entry.executionGeneration,
                action: 'cancel',
                requested_by: 'control-end',
            };
            controlReqToRow.current[
                sendMessage(SIGNALING_TYPE_CODE_CONTROL_EXECUTION, payload, deskId)
            ] = rowIndex;
            // The row is not moved to a finished phase: a stop that was asked for
            // is not a stop that happened, and only the host's own result says
            // whether — and how far — the command ran.
            setEntries((prev) => ({
                ...prev,
                [rowIndex]: { ...prev[rowIndex], cancelRequested: true },
            }));
        },
        [deskId, entries, sendMessage],
    );

    /** Ask the host what it currently believes about this dispatch. */
    const queryState = useCallback(
        (rowIndex: number) => {
            const entry = entries[rowIndex];
            if (!deskId || !entry?.executionGeneration) return;
            const payload: ExecControlPayload = {
                execution_generation: entry.executionGeneration,
                action: 'query_state',
            };
            controlReqToRow.current[
                sendMessage(SIGNALING_TYPE_CODE_CONTROL_EXECUTION, payload, deskId)
            ] = rowIndex;
        },
        [deskId, entries, sendMessage],
    );

    const dismiss = useCallback((rowIndex: number) => {
        ptyClients.current.get(rowIndex)?.dispose();
        ptyClients.current.delete(rowIndex);
        setEntries((prev) => {
            const next = { ...prev };
            delete next[rowIndex];
            return next;
        });
    }, []);

    const ptyClient = useCallback((rowIndex: number) => ptyClients.current.get(rowIndex) ?? null, []);

    useEffect(() => () => {
        for (const client of ptyClients.current.values()) client.dispose();
        ptyClients.current.clear();
    }, []);

    useEffect(() => {
        // Subscribe to the lossless signaling stream: every ExecPreview /
        // ExecResult is delivered in order, so two frames arriving in one
        // tick can no longer coalesce away.
        const handle = (message: SignalingMessage) => {
            // A refused request carries no payload: settle the row whose pending
            // request it answers instead of waiting for a frame that never comes.
            const failure = signalingFailure(message);
            if (failure && !message.signaling_data && message.request_id) {
                refuse(message.signaling_type, message.request_id, failure.message ?? 'Request refused');
                return;
            }
            if (message.signaling_type === SIGNALING_TYPE_CODE_EXECUTION_PREVIEW_GENERATED) {
                const preview = message.signaling_data as ExecPreview | null;
                const reqId = message.request_id;
                if (!preview || !reqId) return;
                let rowIndex = previewReqToRow.current[reqId];
                if (rowIndex === undefined) {
                    if (!acceptUnsolicitedPreviews || !preview.exec_request_id) return;
                    const existing = execIdToRow.current[preview.exec_request_id];
                    rowIndex = existing ?? nextServerRow.current--;
                } else {
                    delete previewReqToRow.current[reqId];
                }
                if (preview.exec_request_id) {
                    execIdToRow.current[preview.exec_request_id] = rowIndex;
                }
                setEntries((prev) => ({
                    ...prev,
                    [rowIndex]: {
                        ...prev[rowIndex],
                        phase: preview.executable ? 'awaiting' : 'error',
                        preview,
                        execRequestId: preview.exec_request_id,
                        executionGeneration: null,
                        runningMs: null,
                        cancelRequested: false,
                        browserConnectionId: message.to_connection_id ?? null,
                        carrierPhase: null,
                        carrierError: null,
                        output: null,
                        error: preview.executable
                            ? null
                            : preview.blocked_reason,
                    },
                }));
                return;
            }

            if (message.signaling_type === SIGNALING_TYPE_CODE_EXECUTION_PROGRESS_UPDATED) {
                const payload = message.signaling_data as ExecLifecyclePayload | null;
                if (!payload) return;
                const rowIndex = generationToRow.current[payload.execution_generation];
                if (rowIndex === undefined) return;
                setEntries((prev) => {
                    const entry = prev[rowIndex];
                    // A progress frame arriving after the result must not reopen a
                    // finished row; the terminal answer already settled it.
                    if (!entry || entry.phase === 'done' || entry.phase === 'error') {
                        return prev;
                    }
                    return {
                        ...prev,
                        [rowIndex]: {
                            ...entry,
                            phase: 'running',
                            runningMs:
                                payload.event === 'heartbeat'
                                    ? payload.running_ms
                                    : entry.runningMs,
                        },
                    };
                });
                return;
            }

            if (message.signaling_type === SIGNALING_TYPE_CODE_EXECUTION_STATE_REPORTED) {
                const payload = message.signaling_data as ExecStateReplyPayload | null;
                if (message.request_id) delete controlReqToRow.current[message.request_id];
                if (!payload) return;
                const rowIndex = generationToRow.current[payload.execution_generation];
                if (rowIndex === undefined) return;
                const recorded = terminalOutcomeFromStateReport(payload);
                if (recorded) {
                    ptyClients.current.get(rowIndex)?.dispose();
                    ptyClients.current.delete(rowIndex);
                    for (const [execId, row] of Object.entries(execIdToRow.current)) {
                        if (row === rowIndex) delete execIdToRow.current[execId];
                    }
                    settle(rowIndex, recorded);
                    return;
                }
                setEntries((prev) => {
                    const entry = prev[rowIndex];
                    if (!entry || entry.phase === 'done' || entry.phase === 'error') {
                        return prev;
                    }
                    // A settled state the result has not delivered means the host
                    // has no answer to give — it lost track of the command, or the
                    // spawn failed. Say so rather than waiting for a result that is
                    // never coming.
                    if (isSettled(payload.state) && payload.state !== 'terminal') {
                        ptyClients.current.get(rowIndex)?.dispose();
                        ptyClients.current.delete(rowIndex);
                        return {
                            ...prev,
                            [rowIndex]: {
                                ...entry,
                                phase: 'error',
                                error: payload.detail ?? payload.state,
                            },
                        };
                    }
                    return {
                        ...prev,
                        [rowIndex]: {
                            ...entry,
                            phase: payload.state === 'running' ? 'running' : entry.phase,
                            runningMs: payload.running_ms ?? entry.runningMs,
                        },
                    };
                });
                return;
            }

            if (message.signaling_type === SIGNALING_TYPE_CODE_EXECUTION_COMPLETED) {
                const payload = message.signaling_data as ExecResultPayload | null;
                if (!payload) return;
                const rowIndex = execIdToRow.current[payload.exec_request_id];
                if (rowIndex === undefined) return;
                delete execIdToRow.current[payload.exec_request_id];
                settle(rowIndex, payload.outcome);
            }
        };
        // Stop routing every frame of a row whose request was refused.
        const forgetRow = (rowIndex: number) => {
            ptyClients.current.get(rowIndex)?.dispose();
            ptyClients.current.delete(rowIndex);
            for (const map of [execIdToRow.current, generationToRow.current, controlReqToRow.current]) {
                for (const [key, row] of Object.entries(map)) {
                    if (row === rowIndex) delete map[key];
                }
            }
        };
        // End the wait of the pending request a refusal answers, matched by its
        // expected response type and request id. Unrelated refusals are ignored.
        const refuse = (signalingType: number, requestId: string, error: string) => {
            if (signalingType === SIGNALING_TYPE_CODE_EXECUTION_STATE_REPORTED) {
                const rowIndex = controlReqToRow.current[requestId];
                if (rowIndex === undefined) return;
                delete controlReqToRow.current[requestId];
                // A refused cancel or query does not say anything about the
                // command itself; only the stop request is withdrawn.
                setEntries((prev) => {
                    const entry = prev[rowIndex];
                    if (!entry) return prev;
                    return { ...prev, [rowIndex]: { ...entry, cancelRequested: false, error } };
                });
                return;
            }
            let rowIndex: number | undefined;
            if (signalingType === SIGNALING_TYPE_CODE_EXECUTION_PREVIEW_GENERATED) {
                rowIndex = previewReqToRow.current[requestId];
                delete previewReqToRow.current[requestId];
            } else if (signalingType === SIGNALING_TYPE_CODE_EXECUTION_COMPLETED) {
                rowIndex = generationToRow.current[requestId];
            }
            if (rowIndex === undefined) return;
            const row = rowIndex;
            forgetRow(row);
            setEntries((prev) => {
                const entry = prev[row];
                if (!entry || entry.phase === 'done') return prev;
                return { ...prev, [row]: { ...entry, phase: 'error', error } };
            });
        };
        // Settle a row from its outcome, delivered live or replayed from the
        // host's terminal state report; whichever arrives first wins.
        const settle = (rowIndex: number, outcome: ExecOutcome) => {
            const output = execOutputFromOutcome(outcome);
            ptyClients.current.get(rowIndex)?.dispose();
            ptyClients.current.delete(rowIndex);
            // The dispatch is over, so stop routing its lifecycle frames.
            for (const [generation, row] of Object.entries(generationToRow.current)) {
                if (row === rowIndex) delete generationToRow.current[generation];
            }
            setEntries((prev) => {
                const entry = prev[rowIndex];
                // A result supersedes an earlier "no answer" error, never another result.
                if (!entry || entry.phase === 'done') return prev;
                return {
                    ...prev,
                    [rowIndex]: {
                        ...entry,
                        phase: output ? 'done' : 'error',
                        output,
                        error:
                            output || outcome.status !== 'err'
                                ? null
                                : outcome.data.message,
                    },
                };
            });
        };
        return subscribe(handle);
    }, [acceptUnsolicitedPreviews, subscribe]);

    return { entries, requestPreview, approve, reject, cancel, queryState, dismiss, ptyClient };
}
