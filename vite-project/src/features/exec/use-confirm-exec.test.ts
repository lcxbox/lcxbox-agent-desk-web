import { describe, it, expect, vi, beforeEach } from 'vitest';
import { renderHook, act } from '@testing-library/react';
import { terminalOutcomeFromStateReport, useConfirmExec } from './use-confirm-exec';
import type {
    ExecLifecyclePayload,
    ExecPreview,
    ExecRequestInput,
    ExecResultPayload,
    ExecStateReplyPayload,
} from './use-confirm-exec';
import type { SignalingMessage } from '../desk/use-desk-signaling';
import {
    SIGNALING_TYPE_CODE_PREVIEW_EXECUTION,
    SIGNALING_TYPE_CODE_CONTROL_EXECUTION,
    SIGNALING_TYPE_CODE_EXECUTION_PROGRESS_UPDATED,
    SIGNALING_TYPE_CODE_EXECUTION_PREVIEW_GENERATED,
    SIGNALING_TYPE_CODE_EXECUTION_COMPLETED,
    SIGNALING_TYPE_CODE_EXECUTION_STATE_REPORTED,
    SIGNALING_TYPE_CODE_RESOLVE_EXECUTION,
} from '../desk/constants';
import { deskErrorCodeEnum } from '@/services/types';

let nextId = 0;
const sendMessage = vi.fn(() => `req-${++nextId}`);

beforeEach(() => {
    sendMessage.mockClear();
    nextId = 0;
});

const input: ExecRequestInput = {
    shell: 'powershell',
    command: 'Get-Service -Name Spooler',
    cwd: null,
    reason: 'Check the spooler',
    ioMode: { type: 'non_interactive' },
};

function previewFrame(requestId: string, preview: ExecPreview): SignalingMessage {
    return {
        request_id: requestId,
        signaling_type: SIGNALING_TYPE_CODE_EXECUTION_PREVIEW_GENERATED,
        signaling_data: preview,
    };
}

function lifecycleFrame(payload: ExecLifecyclePayload): SignalingMessage {
    return {
        request_id: payload.execution_generation,
        signaling_type: SIGNALING_TYPE_CODE_EXECUTION_PROGRESS_UPDATED,
        signaling_data: payload,
    };
}

function stateReplyFrame(payload: ExecStateReplyPayload): SignalingMessage {
    return {
        request_id: payload.execution_generation,
        signaling_type: SIGNALING_TYPE_CODE_EXECUTION_STATE_REPORTED,
        signaling_data: payload,
    };
}

function resultFrame(payload: ExecResultPayload): SignalingMessage {
    return {
        request_id: 'r-res',
        signaling_type: SIGNALING_TYPE_CODE_EXECUTION_COMPLETED,
        signaling_data: payload,
    };
}

function refusal(signalingType: number, requestId: string): SignalingMessage {
    return {
        request_id: requestId,
        signaling_type: signalingType,
        signaling_data: null,
        response_state: {
            error_code: deskErrorCodeEnum.PERMISSION_ERROR,
            message: 'not permitted by policy',
        },
    };
}

function executablePreview(): ExecPreview {
    return {
        exec_request_id: 'exec-1',
        shell: 'powershell',
        command: input.command,
        cwd: null,
        approval_timeout_ms: 30_000,
        timeout_ms: 30000,
        risk: 'low',
        io_mode: { type: 'non_interactive' },
        requires_live_carrier: false,
        execution_basis: 'template',
        requires_confirmation: true,
        executable: true,
        blocked_reason: null,
    };
}

function render(acceptUnsolicitedPreviews = false) {
    // Controllable signaling subscription: `feed` synchronously delivers a
    // message to the hook's registered handler, mirroring the real lossless
    // fan-out. Call sites already wrap `feed` in `act(...)`.
    const handlers = new Set<(m: SignalingMessage) => void>();
    const subscribe = (h: (m: SignalingMessage) => void) => {
        handlers.add(h);
        return () => {
            handlers.delete(h);
        };
    };
    const props = {
        deskId: 'desk-1',
        subscribe,
        sendMessage,
        acceptUnsolicitedPreviews,
    };
    const hook = renderHook((p: typeof props) => useConfirmExec(p), { initialProps: props });
    const feed = (msg: SignalingMessage) => {
        handlers.forEach((h) => h(msg));
    };
    return { hook, feed };
}

describe('useConfirmExec', () => {
    it('adopts a server-originated AI Agent preview only when enabled', () => {
        const disabled = render();
        act(() => disabled.feed(previewFrame('agent-preview', executablePreview())));
        expect(disabled.hook.result.current.entries).toEqual({});

        const enabled = render(true);
        act(() => enabled.feed({
            ...previewFrame('agent-preview', executablePreview()),
            to_connection_id: 'browser-connection-1',
        }));
        expect(enabled.hook.result.current.entries[-1].phase).toBe('awaiting');
        expect(enabled.hook.result.current.entries[-1].execRequestId).toBe('exec-1');
        expect(enabled.hook.result.current.entries[-1].browserConnectionId)
            .toBe('browser-connection-1');
    });

    it('sends ConfirmExec and tracks an executable preview', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_PREVIEW_EXECUTION,
            expect.anything(),
            'desk-1',
        );
        expect(hook.result.current.entries[0].phase).toBe('previewing');

        act(() => feed(previewFrame('req-1', executablePreview())));
        expect(hook.result.current.entries[0].phase).toBe('awaiting');
        expect(hook.result.current.entries[0].execRequestId).toBe('exec-1');
    });

    it('forwards the suggestion cwd in the ConfirmExec payload', () => {
        const { hook } = render();
        act(() =>
            hook.result.current.requestPreview(0, { ...input, cwd: '/var/log' }),
        );
        const payload = sendMessage.mock.calls[0][1] as {
            operation: { input: { params: { cwd: string | null } } };
        };
        expect(payload.operation.input.params.cwd).toBe('/var/log');
    });

    it('always sends an owner-typed ConfirmExec as unrestricted', () => {
        const { hook } = render();
        act(() => hook.result.current.requestPreview(0, input));
        const payload = sendMessage.mock.calls[0][1] as {
            operation: { input: { params: { sandbox_mode: string } } };
        };
        expect(payload.operation.input.params.sandbox_mode).toBe('unrestricted');
    });

    it('never carries an organization in the ConfirmExec payload', () => {
        const { hook } = render();
        act(() => hook.result.current.requestPreview(0, input));
        const payload = sendMessage.mock.calls[0][1] as Record<string, unknown>;
        expect(Object.keys(payload).sort()).toEqual(['operation', 'reason']);
    });

    it('ends the preview wait on a refusal for its pending request', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        // A refusal for another request leaves the row waiting.
        act(() => feed(refusal(SIGNALING_TYPE_CODE_EXECUTION_PREVIEW_GENERATED, 'req-other')));
        expect(hook.result.current.entries[0].phase).toBe('previewing');
        // A refusal of a different response type with the same id does too.
        act(() => feed(refusal(SIGNALING_TYPE_CODE_EXECUTION_COMPLETED, 'req-1')));
        expect(hook.result.current.entries[0].phase).toBe('previewing');

        act(() => feed(refusal(SIGNALING_TYPE_CODE_EXECUTION_PREVIEW_GENERATED, 'req-1')));
        expect(hook.result.current.entries[0].phase).toBe('error');
        expect(hook.result.current.entries[0].error).toBe('not permitted by policy');
    });

    it('ends the dispatch wait on a refusal of the approval', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        act(() => feed(previewFrame('req-1', executablePreview())));
        act(() => hook.result.current.approve(0));
        const generation = hook.result.current.entries[0].executionGeneration as string;
        expect(hook.result.current.entries[0].phase).toBe('dispatching');

        act(() => feed(refusal(SIGNALING_TYPE_CODE_EXECUTION_COMPLETED, generation)));
        expect(hook.result.current.entries[0].phase).toBe('error');
        expect(hook.result.current.entries[0].error).toBe('not permitted by policy');
        // The row no longer routes a late result for its execution.
        act(() => feed(resultFrame({
            exec_request_id: 'exec-1',
            outcome: { status: 'err', data: { kind: 'internal', message: 'late', retryable: false, safe_for_model: true } },
        })));
        expect(hook.result.current.entries[0].error).toBe('not permitted by policy');
    });

    it('withdraws a stop request when the control frame is refused', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        act(() => feed(previewFrame('req-1', executablePreview())));
        act(() => hook.result.current.approve(0));
        act(() => hook.result.current.cancel(0));
        expect(hook.result.current.entries[0].cancelRequested).toBe(true);
        const controlRequest = sendMessage.mock.results.at(-1)?.value as string;

        act(() => feed(refusal(SIGNALING_TYPE_CODE_EXECUTION_STATE_REPORTED, controlRequest)));
        expect(hook.result.current.entries[0].cancelRequested).toBe(false);
        expect(hook.result.current.entries[0].error).toBe('not permitted by policy');
        expect(hook.result.current.entries[0].phase).toBe('dispatching');
    });

    it('marks a non-executable (blocked) preview as an error with the reason', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        const preview: ExecPreview = {
            exec_request_id: null,
            shell: 'powershell',
            command: input.command,
            cwd: null,
            approval_timeout_ms: 30_000,
            timeout_ms: 30000,
            risk: 'blocked',
            io_mode: { type: 'non_interactive' },
            requires_live_carrier: false,
            execution_basis: 'template',
            requires_confirmation: false,
            executable: false,
            blocked_reason: 'Blocked: matches a prohibited pattern (download-and-execute)',
        };
        act(() => feed(previewFrame('req-1', preview)));
        expect(hook.result.current.entries[0].phase).toBe('error');
        expect(hook.result.current.entries[0].error).toContain('download-and-execute');
    });

    it('surfaces the blocked reason when a preview is non-executable by mode', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        const preview: ExecPreview = {
            exec_request_id: null,
            shell: 'powershell',
            command: input.command,
            cwd: null,
            approval_timeout_ms: 30_000,
            timeout_ms: 0,
            risk: 'low',
            io_mode: { type: 'non_interactive' },
            requires_live_carrier: false,
            execution_basis: 'template',
            requires_confirmation: false,
            executable: false,
            blocked_reason: 'AI command execution is disabled on this device',
        };
        act(() => feed(previewFrame('req-1', preview)));
        expect(hook.result.current.entries[0].phase).toBe('error');
        expect(hook.result.current.entries[0].error).toContain('disabled on this device');
    });

    it('approves and backfills the result by exec_request_id', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        act(() => feed(previewFrame('req-1', executablePreview())));

        act(() => hook.result.current.approve(0));
        expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_RESOLVE_EXECUTION,
            { exec_request_id: 'exec-1', decision: 'approve' },
            'desk-1',
        );
        // Approving is a request, not a report: only the host can say the command
        // started, so the row waits in `dispatching` until it does.
        expect(hook.result.current.entries[0].phase).toBe('dispatching');

        act(() =>
            feed(
                resultFrame({
                    exec_request_id: 'exec-1',
                    outcome: {
                        status: 'ok',
                        data: {
                            kind: 'exec',
                            params: {
                                exit_code: 0,
                                streams: {
                                    type: 'split',
                                    stdout: 'Running',
                                    stderr: '',
                                    stdout_truncated: false,
                                    stderr_truncated: false,
                                },
                                duration_ms: 12,
                                redactions: [],
                            },
                        },
                    },
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('done');
        expect(hook.result.current.entries[0].output?.exit_code).toBe(0);
        const streams = hook.result.current.entries[0].output?.streams;
        expect(streams?.type === 'split' ? streams.stdout : null).toBe('Running');
    });

    it('reject sends a reject decision and clears the entry', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        act(() => feed(previewFrame('req-1', executablePreview())));
        act(() => hook.result.current.reject(0));
        expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_RESOLVE_EXECUTION,
            { exec_request_id: 'exec-1', decision: 'reject' },
            'desk-1',
        );
        expect(hook.result.current.entries[0]).toBeUndefined();
    });

    it('surfaces an execution error result', () => {
        const { hook, feed } = render();
        act(() => hook.result.current.requestPreview(0, input));
        act(() => feed(previewFrame('req-1', executablePreview())));
        act(() => hook.result.current.approve(0));
        act(() =>
            feed(
                resultFrame({
                    exec_request_id: 'exec-1',
                    outcome: {
                        status: 'err',
                        data: {
                            kind: 'timeout',
                            message: 'command timed out',
                            retryable: false,
                            safe_for_model: true,
                        },
                    },
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('error');
        expect(hook.result.current.entries[0].error).toBe('command timed out');
    });
    /** Approve and return the generation the approving frame was sent under. */
    function approved(hook: ReturnType<typeof render>['hook'], feed: ReturnType<typeof render>['feed']) {
        act(() => hook.result.current.requestPreview(0, input));
        act(() => feed(previewFrame('req-1', executablePreview())));
        act(() => hook.result.current.approve(0));
        const generation = hook.result.current.entries[0].executionGeneration;
        expect(generation).toBeTruthy();
        return generation as string;
    }

    it('only reports a command as running once the host says it started', () => {
        const { hook, feed } = render();
        const generation = approved(hook, feed);
        expect(hook.result.current.entries[0].phase).toBe('dispatching');

        act(() =>
            feed(
                lifecycleFrame({
                    execution_generation: generation,
                    event: 'accepted',
                    containment_identity: 'pgid:4242',
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('running');
    });

    it('shows how long the host says a command has been running', () => {
        const { hook, feed } = render();
        const generation = approved(hook, feed);
        act(() =>
            feed(
                lifecycleFrame({
                    execution_generation: generation,
                    event: 'heartbeat',
                    running_ms: 4200,
                }),
            ),
        );
        expect(hook.result.current.entries[0].runningMs).toBe(4200);
    });

    it('ignores a lifecycle frame for a dispatch it is not tracking', () => {
        const { hook, feed } = render();
        approved(hook, feed);
        act(() =>
            feed(
                lifecycleFrame({
                    execution_generation: 'someone-elses-generation',
                    event: 'accepted',
                    containment_identity: null,
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('dispatching');
    });

    it('does not reopen a finished row when a late progress frame arrives', () => {
        const { hook, feed } = render();
        const generation = approved(hook, feed);
        act(() =>
            feed(
                resultFrame({
                    exec_request_id: 'exec-1',
                    outcome: {
                        status: 'ok',
                        data: {
                            kind: 'exec',
                            params: {
                                exit_code: 0,
                                streams: {
                                    type: 'split',
                                    stdout: 'ok',
                                    stderr: '',
                                    stdout_truncated: false,
                                    stderr_truncated: false,
                                },
                                duration_ms: 1,
                                redactions: [],
                            },
                        },
                    },
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('done');

        act(() =>
            feed(
                lifecycleFrame({
                    execution_generation: generation,
                    event: 'heartbeat',
                    running_ms: 9999,
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('done');
    });

    it('asks the host to stop a command without claiming it stopped', () => {
        const { hook, feed } = render();
        const generation = approved(hook, feed);
        act(() =>
            feed(
                lifecycleFrame({
                    execution_generation: generation,
                    event: 'accepted',
                    containment_identity: null,
                }),
            ),
        );

        act(() => hook.result.current.cancel(0));
        expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_CONTROL_EXECUTION,
            {
                execution_generation: generation,
                action: 'cancel',
                requested_by: 'control-end',
            },
            'desk-1',
        );
        // Asking is not the same as it having happened: the row stays running and
        // only records that a stop was requested.
        expect(hook.result.current.entries[0].phase).toBe('running');
        expect(hook.result.current.entries[0].cancelRequested).toBe(true);
    });

    it('reports a host that lost track of a command instead of waiting for ever', () => {
        const { hook, feed } = render();
        const generation = approved(hook, feed);
        act(() =>
            feed(
                stateReplyFrame({
                    execution_generation: generation,
                    state: 'indeterminate',
                    containment_identity: null,
                    running_ms: null,
                    detail: 'the host lost track of this execution',
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('error');
        expect(hook.result.current.entries[0].error).toContain('lost track');
    });

    it('keeps waiting when a state query says the command is still running', () => {
        const { hook, feed } = render();
        const generation = approved(hook, feed);
        act(() => hook.result.current.queryState(0));
        expect(sendMessage).toHaveBeenCalledWith(
            SIGNALING_TYPE_CODE_CONTROL_EXECUTION,
            { execution_generation: generation, action: 'query_state' },
            'desk-1',
        );

        act(() =>
            feed(
                stateReplyFrame({
                    execution_generation: generation,
                    state: 'running',
                    containment_identity: 'pgid:1',
                    running_ms: 1500,
                    detail: null,
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('running');
        expect(hook.result.current.entries[0].runningMs).toBe(1500);
    });

    it('settles from the recorded outcome of a terminal state report', () => {
        const { hook, feed } = render();
        const generation = approved(hook, feed);
        const recorded = {
            status: 'ok',
            data: {
                kind: 'exec',
                params: {
                    exit_code: 0,
                    streams: { type: 'pty_combined', terminal: 'done\r\n', truncated: false },
                    duration_ms: 5,
                    redactions: [],
                },
            },
        };
        act(() =>
            feed(
                stateReplyFrame({
                    execution_generation: generation,
                    state: 'terminal',
                    containment_identity: null,
                    running_ms: null,
                    detail: null,
                    result_json: JSON.stringify(recorded),
                }),
            ),
        );
        expect(hook.result.current.entries[0].phase).toBe('done');
        const streams = hook.result.current.entries[0].output?.streams;
        expect(streams?.type === 'pty_combined' ? streams.terminal : null).toBe('done\r\n');
        // The late live result of the same execution does not reopen the row.
        act(() => feed(resultFrame({ exec_request_id: 'exec-1', outcome: { status: 'err', data: { kind: 'internal', message: 'late', retryable: false, safe_for_model: true } as never } })));
        expect(hook.result.current.entries[0].phase).toBe('done');
    });

    it('keeps waiting on a terminal report without a recorded result', () => {
        expect(terminalOutcomeFromStateReport({
            execution_generation: 'g',
            state: 'terminal',
            containment_identity: null,
            running_ms: null,
            detail: null,
        })).toBeNull();
        expect(terminalOutcomeFromStateReport({
            execution_generation: 'g',
            state: 'terminal',
            containment_identity: null,
            running_ms: null,
            detail: null,
            result_json: '{not json',
        })).toBeNull();
    });
});
