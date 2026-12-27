import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { GrantRequestItemDto, PermissionRequestDto } from '@/services/types';
import { AgentPermissionRequest } from './agent-permission-request';
vi.mock('react-i18next', () => ({ useTranslation: () => ({
    t: (key: string, options?: { target?: string }) => options?.target ? `${key}: ${options.target}` : key,
}) }));
const item = (overrides: Partial<GrantRequestItemDto> = {}): GrantRequestItemDto => ({
    itemId: 'read', providerId: 'desktop.session', toolName: 'desktop_inspect_session',
    reason: 'Inspect selected device', expectedEffect: 'read_device', resourceScope: ['target:a', 'target:b'],
    operationScope: ['observe'], exportDestinations: [], suggestedMaxUses: 2,
    ...overrides,
});
const request = (items = [item()]): PermissionRequestDto => ({
    schemaVersion: 1, requestId: 'permission-1', inputRevision: 1,
    createdAt: '2026-09-06T00:00:00Z', state: 'pending', items,
});
const submit = () => screen.getByRole('button', { name: 'pages.aiAgent.permissionSubmitSelection' });
describe('shared permission review', () => {
    it('displays the bounded table preview and the exact input in the disclosure', () => {
        const inputJson = '{"table":{"columns":["code"],"rows":[["001"],["002"]]}}';
        render(<AgentPermissionRequest request={request([item({
            toolName: 'spreadsheet_create_file', expectedEffect: 'write_artifact', suggestedMaxUses: 1,
            tableConfirmation: { fileName: 'summary.xlsx', rows: 2, columns: 1, sample: [['code'], ['001']], inputJson },
        })])} canDecide onDecide={vi.fn()} />);
        expect(screen.getByText('summary.xlsx')).toBeInTheDocument();
        expect(screen.getByRole('cell', { name: '001' })).toBeInTheDocument();
        expect(screen.queryByRole('cell', { name: '002' })).toBeNull();
        fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.artifact.input' }));
        expect(screen.getByText(inputJson)).toBeInTheDocument();
    });

    it('renders previewId and formulaCell without fabricating zero rows or columns', () => {
        const inputJson = '{"preview_id":"prev-1","file_name":"formula.xlsx"}';
        render(<AgentPermissionRequest request={request([item({
            toolName: 'spreadsheet_create_file', expectedEffect: 'write_artifact', suggestedMaxUses: 1,
            tableConfirmation: {
                fileName: 'formula.xlsx',
                previewId: 'prev-1',
                formulaCell: { targetCell: 'Merged!C2', formula: '=SUM(Merged!A2:B2)', locale: 'en-US-a1' },
                rows: null,
                columns: null,
                sample: [],
                inputJson,
            },
        })])} canDecide onDecide={vi.fn()} />);
        expect(screen.getByText('formula.xlsx')).toBeInTheDocument();
        expect(screen.getByText('preview_id: prev-1')).toBeInTheDocument();
        expect(screen.getByText('Merged!C2: =SUM(Merged!A2:B2)')).toBeInTheDocument();
        expect(screen.queryByText(/pages\.aiAgent\.artifact\.rows/)).toBeNull();
    });

    it('shows the work directory and consequences and blocks a missing review', () => {
        const value = item({ toolName: 'directory_create', expectedEffect: 'write_artifact', suggestedMaxUses: 1 });
        const { rerender } = render(<AgentPermissionRequest request={request([value])} canDecide onDecide={vi.fn()} />);
        expect(screen.getByRole('checkbox', { name: 'pages.aiAgent.permissionItemToggle' })).toBeDisabled();
        rerender(<AgentPermissionRequest request={request([{ ...value,
            workDirectoryConfirmation: { path: '/data/new', purpose: 'analysis' },
        }])} canDecide onDecide={vi.fn()} />);
        expect(screen.getByText('/data/new')).toBeInTheDocument();
        expect(screen.getByText('analysis')).toBeInTheDocument();
        expect(screen.getByText('pages.aiAgent.artifact.workAccess')).toBeInTheDocument();
        expect(screen.getByText('pages.aiAgent.artifact.workCommands')).toBeInTheDocument();
    });

    it('shows the host-selected device for a screen read approval', () => {
        render(<AgentPermissionRequest request={request([item({
            toolName: 'desktop_capture_screen', expectedEffect: 'capture_screen', selectedReadDeviceRef: 'mac-a',
        })])} canDecide onDecide={vi.fn()} />);
        expect(screen.getByText(/permissionReadTarget: mac-a/)).toBeInTheDocument();
    });
    it('shows host expiry reuse and omits the counted-use control for web reads', () => {
        const onDecide = vi.fn().mockResolvedValue(true);
        const value = request([item({ toolName: 'web_fetch_page', providerId: 'web.fetch',
            expectedEffect: 'read_external', resourceScope: ['external_web_host:example.com'],
            operationScope: ['fetch_public_web'], suggestedMaxUses: 1 })]);
        render(<AgentPermissionRequest request={value} canDecide onDecide={onDecide} />);
        expect(screen.getByText('pages.aiAgent.webHostReusableUntilExpiry')).toBeInTheDocument();
        expect(screen.queryByText('pages.aiAgent.permissionMaxUses')).not.toBeInTheDocument();
        expect(screen.queryAllByRole('spinbutton')).toHaveLength(0);
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0]).toMatchObject({ resource_scope: ['external_web_host:example.com'] });
    });
    it('shows a pending state only once in the review card', () => {
        render(<AgentPermissionRequest request={request()} canDecide onDecide={vi.fn()} />);
        expect(screen.getAllByText('pages.aiAgent.permissionState.pending')).toHaveLength(1);
        expect(screen.queryByText('rev 1')).not.toBeInTheDocument();
    });
    it('shows the independent reviewer source and a concrete item denial', () => {
        const value = {
            ...request(), state: 'denied',
            decision: {
                source: 'ai_approval', decidedAt: '2026-09-23T00:00:00Z',
                items: [{ itemId: 'read', approved: false, source: 'ai_approval', outcome: 'denied', reasonCode: 'scope_too_broad',
                    reason: 'The request includes unrelated files.' }],
            },
        } as PermissionRequestDto;
        render(<AgentPermissionRequest request={value} canDecide={false} onDecide={vi.fn()} />);
        fireEvent.click(screen.getByRole('button', { name: /desktop_inspect_session/ }));
        expect(screen.getByText('pages.aiAgent.permissionDecisionSource.ai_approval')).toBeInTheDocument();
        expect(screen.getByText(/pages.aiAgent.permissionItemOutcome.(denied|fault)/)).toBeInTheDocument();
        expect(screen.getByText(/The request includes unrelated files/)).toBeInTheDocument();
    });
    it('shows a runtime approval-model fault and leaves the action unapproved', () => {
        const onDecide = vi.fn();
        const value = {
            ...request(), state: 'denied',
            decision: {
                source: 'system', decidedAt: '2026-10-09T00:00:00Z',
                items: [{ itemId: 'read', approved: false, source: 'system', outcome: 'fault', reasonCode: 'approval_timeout',
                    reason: 'Approval AI is unavailable; the requested actions were not executed' }],
            },
        } as PermissionRequestDto;
        render(<AgentPermissionRequest request={value} canDecide={false} onDecide={onDecide} />);
        fireEvent.click(screen.getByRole('button', { name: /desktop_inspect_session/ }));
        expect(screen.getByText('pages.aiAgent.permissionDecisionSource.system')).toBeInTheDocument();
        expect(screen.getByText(/pages.aiAgent.permissionSystemReason.approval_timeout/)).toBeInTheDocument();
        expect(screen.getByText(/pages.aiAgent.permissionItemOutcome.(denied|fault)/)).toBeInTheDocument();
        expect(screen.queryByRole('button', { name: 'pages.aiAgent.permissionSubmitSelection' })).not.toBeInTheDocument();
        expect(onDecide).not.toHaveBeenCalled();
    });
    it('shows approvals and system faults independently in a mixed result', () => {
        const value = { ...request([item({ itemId: 'approved' }), item({ itemId: 'blocked' })]),
            state: 'partially_approved', decision: { source: 'mixed_review', decidedAt: '2026-10-13T00:00:00Z',
                items: [{ itemId: 'approved', approved: true, source: 'ai_approval', outcome: 'approved' },
                    { itemId: 'blocked', approved: false, source: 'system', outcome: 'fault', reasonCode: 'approval_provider', reason: 'The provider failed' }],
            },
        } as PermissionRequestDto;
        render(<AgentPermissionRequest request={value} canDecide={false} onDecide={vi.fn()} />);
        for (const button of screen.getAllByRole('button', { name: /desktop_inspect_session/ })) fireEvent.click(button);
        expect(screen.getByText('pages.aiAgent.permissionDecisionSource.mixed_review')).toBeInTheDocument();
        expect(screen.getByText(/permissionItemOutcome.approved/)).toBeInTheDocument();
        expect(screen.getByText(/permissionItemOutcome.fault/)).toBeInTheDocument();
        expect(screen.getByText(/permissionSystemReason.approval_provider/)).toBeInTheDocument();
    });
    it.each([
        ['desktop_run_ui_actions', 'ui:scroll'],
        ['desktop_send_background_input', 'background_input:scroll'],
    ])('preserves the %s scroll authority when approving', (toolName, operation) => {
        const onDecide = vi.fn().mockResolvedValue(true);
        const value = request([item({ itemId: 'app', toolName, expectedEffect: 'mutate_application',
            resourceScope: ['ui_application:sha256:opaque'], operationScope: [operation],
            applicationScope: { application: { token: 'app', snapshot_id: 'apps', object_kind: 'application' }, application_name: 'Test app', actions: ['scroll'] },
        })]);
        render(<AgentPermissionRequest request={value} canDecide onDecide={onDecide} />);
        expect(screen.queryByText('pages.aiAgent.localUiCheck')).toBeNull();
        expect(screen.getByRole('checkbox', { name: operation })).toBeChecked();
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0]).toMatchObject({ decision: 'approve', operation_scope: [operation] });
    });
    it.each(['set_value', 'set_range_value', 'set_expanded'] as const)('shows the observed application and allows narrowing approval to %s', (action) => {
        const onDecide = vi.fn().mockResolvedValue(true);
        const value = request([item({ itemId: 'app', toolName: 'desktop_run_ui_actions', expectedEffect: 'mutate_application',
            resourceScope: ['ui_application:sha256:opaque'], operationScope: ['ui:invoke', `ui:${action}`], suggestedMaxUses: 8,
            applicationScope: { application: { token: 'app', snapshot_id: 'apps', object_kind: 'application' }, application_name: 'Calendar', actions: ['invoke', action] },
        })]);
        render(<AgentPermissionRequest request={value} canDecide onDecide={onDecide} />);
        expect(screen.getByTestId('application-ui-scope')).toBeInTheDocument();
        expect(screen.getByText('pages.aiAgent.localUiCheck')).toBeInTheDocument();
        expect(screen.getByRole('checkbox', { name: 'Calendar' })).toBeChecked();
        fireEvent.click(screen.getByRole('checkbox', { name: 'ui:invoke' }));
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0]).toMatchObject({ decision: 'approve', resource_scope: ['ui_application:sha256:opaque'], operation_scope: [`ui:${action}`], max_uses: 8 });
    });
    it('shows background input scope and narrows actions independently of semantic UI', () => {
        const onDecide = vi.fn().mockResolvedValue(true);
        const value = request([item({ itemId: 'app', toolName: 'desktop_send_background_input', expectedEffect: 'mutate_application',
            resourceScope: ['ui_application:sha256:opaque'], operationScope: ['background_input:click', 'background_input:type_text'], suggestedMaxUses: 8,
            applicationScope: { application: { token: 'app', snapshot_id: 'apps', object_kind: 'application' }, application_name: 'Calendar', actions: ['click', 'type_text'] },
        })]);
        render(<AgentPermissionRequest request={value} canDecide onDecide={onDecide} />);
        expect(screen.getByTestId('application-ui-scope')).toBeInTheDocument();
        expect(screen.queryByText('pages.aiAgent.localUiCheck')).toBeNull();
        expect(screen.getByRole('checkbox', { name: 'Calendar' })).toBeChecked();
        fireEvent.click(screen.getByRole('checkbox', { name: 'background_input:click' }));
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0]).toMatchObject({ decision: 'approve', resource_scope: ['ui_application:sha256:opaque'], operation_scope: ['background_input:type_text'], max_uses: 8 });
    });
    it('rejects native UI approval without an application scope', () => {
        const onDecide = vi.fn().mockResolvedValue(true);
        render(<AgentPermissionRequest request={request([item({ toolName: 'desktop_run_ui_actions', expectedEffect: 'mutate_application' })])} canDecide onDecide={onDecide} />);
        expect(screen.getByText('pages.aiAgent.applicationUiScopeMissing')).toBeInTheDocument();
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0].decision).toBe('deny');
    });
    it('submits narrowed scope and explicit denial for missing action reviews', () => {
        const onDecide = vi.fn().mockResolvedValue(true);
        const value = request([item(), item({ itemId: 'command', toolName: 'command_run' }),
            item({ itemId: 'file', toolName: 'file_delete_text' }), item({ itemId: 'output', toolName: 'desktop_send_output_input', expectedEffect: 'input_fallback' })]);
        render(<AgentPermissionRequest request={value} canDecide onDecide={onDecide} />);
        fireEvent.click(screen.getByRole('checkbox', { name: 'target:b' }));
        fireEvent.click(submit());
        expect(onDecide).toHaveBeenCalledWith(value, [
            { itemId: 'read', decision: 'approve', resource_scope: ['target:a'], operation_scope: ['observe'], export_destinations: [], max_uses: 2 },
            { itemId: 'command', decision: 'deny' }, { itemId: 'file', decision: 'deny' }, { itemId: 'output', decision: 'deny' },
        ]);
    });
    it('discloses and selects action reads while allowing explicit read denial', () => {
        const onDecide = vi.fn().mockResolvedValue(true);
        const value = request([
            item({ itemId: 'action', toolName: 'desktop_run_ui_actions', expectedEffect: 'mutate_application', suggestedMaxUses: 1, applicationScope: { application: { token: 'app', snapshot_id: 'apps', object_kind: 'application' }, application_name: 'Calendar', actions: ['invoke'] } }),
            item({ itemId: 'included-desktop_inspect_session', toolName: 'desktop_inspect_session', suggestedMaxUses: 16 }),
            item({ itemId: 'included-desktop_inspect_ui', toolName: 'desktop_inspect_ui', suggestedMaxUses: 16 }),
        ]);
        render(<AgentPermissionRequest request={value} canDecide onDecide={onDecide} />);
        expect(screen.getByText('pages.aiAgent.permissionIncludedDesktopReads')).toBeInTheDocument();
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1].map((entry: { decision: string }) => entry.decision)).toEqual(['approve', 'approve', 'approve']);
        const toggles = screen.getAllByRole('checkbox', { name: 'pages.aiAgent.permissionItemToggle' });
        fireEvent.click(toggles[2]);
        fireEvent.click(submit());
        expect(onDecide.mock.calls[1][1][2]).toEqual({ itemId: 'included-desktop_inspect_ui', decision: 'deny' });
    });
    it('shows bounded browser action confirmation without exposing form values', () => {
        const onDecide = vi.fn().mockResolvedValue(true);
        const value = request([item({
            itemId: 'upload',
            toolName: 'browser_upload_file',
            providerId: 'browser.control',
            expectedEffect: 'export_data',
            browserActionConfirmation: {
                origin: 'https://mail.example.com',
                action: 'upload_file',
                targetUrl: 'https://mail.example.com/compose',
                elements: [{ role: 'file_input', accessibleName: 'Attach files' }],
                omittedElementCount: 2,
                fileName: 'report.pdf',
                fileSizeBytes: 2048,
            },
        })]);
        render(<AgentPermissionRequest request={value} canDecide onDecide={onDecide} />);
        const card = screen.getByTestId('browser-action-confirmation');
        expect(card).toHaveTextContent('https://mail.example.com');
        expect(card).toHaveTextContent('https://mail.example.com/compose');
        expect(card).toHaveTextContent('file_input · Attach files');
        expect(card).toHaveTextContent('report.pdf · 2.0 KiB');
        expect(card).toHaveTextContent('pages.aiAgent.browserActionConfirmation.omittedElements');
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0]).toMatchObject({ itemId: 'upload', decision: 'approve', max_uses: 2 });
    });
    it.each(['disabled', 'busy', 'waitingForTurn'] as const)('blocks both approval and denial when %s', flag => {
        const onDecide = vi.fn().mockResolvedValue(true);
        render(<AgentPermissionRequest request={request()} canDecide {...{ [flag]: true }} onDecide={onDecide} />);
        expect(submit()).toBeDisabled();
        const deny = screen.getByRole('button', { name: 'pages.aiAgent.permissionDeny' });
        expect(deny).toBeDisabled();
        fireEvent.click(submit()); fireEvent.click(deny);
        expect(onDecide).not.toHaveBeenCalled();
        if (flag === 'waitingForTurn') expect(screen.getByRole('status')).toHaveTextContent('pages.aiAgent.permissionWaitingForTurn');
    });
    it('allows reading completed reviews while decisions are disabled', () => {
        render(<AgentPermissionRequest request={{ ...request(), state: 'approved' }} canDecide disabled onDecide={vi.fn()} />);
        fireEvent.click(screen.getByRole('button'));
        expect(screen.getByText('Inspect selected device')).toBeInTheDocument();
        expect(screen.queryByRole('button', { name: 'pages.aiAgent.permissionSubmitSelection' })).not.toBeInTheDocument();
    });
    it('does not offer decision controls on a viewing-only surface', () => {
        render(<AgentPermissionRequest request={request()} canDecide={false} onDecide={vi.fn()} />);
        expect(screen.getByText('Inspect selected device')).toBeInTheDocument();
        expect(screen.queryByRole('button')).not.toBeInTheDocument();
    });
    describe('interactive command', () => {
        const pty = () => request([item({
            itemId: 'command', toolName: 'command_run', providerId: 'command.exec',
            expectedEffect: 'run_command', resourceScope: ['command_input:sha256:x'],
            operationScope: ['command_run'], suggestedMaxUses: 1,
            commandConfirmation: {
                command: 'sudo docker ps', shell: 'bash', cwd: null, targetDeviceId: 'd',
                targetSessionId: 'host:1', timeoutMs: 1000, maxStdoutBytes: 1, maxStderrBytes: 1,
                executionBasis: 'template', oneShot: true,
                sandbox: { mode: 'unrestricted', attention: 'neutral', writableRoots: [], implicitWritable: [], identity: null },
                interactive: { execRequestId: 'exec_pty_1', targetConnectionId: 'host', elevated: true },
            },
        })]);
        it('replaces the ordinary approval with open-terminal approval', () => {
            render(<AgentPermissionRequest request={pty()} canDecide
                interactive={{ runId: 'run', browserConnectionId: 'browser' }} onDecide={vi.fn()} />);
            expect(screen.queryByRole('button', { name: 'pages.aiAgent.permissionSubmitSelection' })).not.toBeInTheDocument();
            expect(screen.getByRole('button', { name: 'pages.aiAgent.interactiveCommand.openAndApprove' })).toBeEnabled();
            expect(screen.getByText('pages.aiAgent.interactiveCommand.elevated')).toBeInTheDocument();
        });
        it('cannot open a terminal before the client connection is known', () => {
            render(<AgentPermissionRequest request={pty()} canDecide
                interactive={{ runId: 'run', browserConnectionId: null }} onDecide={vi.fn()} />);
            expect(screen.getByRole('button', { name: 'pages.aiAgent.interactiveCommand.openAndApprove' })).toBeDisabled();
        });
        it('denies without a carrier', () => {
            const onDecide = vi.fn().mockResolvedValue(true);
            render(<AgentPermissionRequest request={pty()} canDecide
                interactive={{ runId: 'run', browserConnectionId: 'browser' }} onDecide={onDecide} />);
            fireEvent.click(screen.getByRole('button', { name: 'pages.aiAgent.permissionDeny' }));
            expect(onDecide).toHaveBeenCalledWith(expect.anything(), [{ itemId: 'command', decision: 'deny' }]);
        });
        it('is never approvable where no terminal can be opened', () => {
            render(<AgentPermissionRequest request={pty()} canDecide onDecide={vi.fn()} />);
            expect(screen.queryByRole('button', { name: 'pages.aiAgent.interactiveCommand.openAndApprove' })).not.toBeInTheDocument();
            expect(screen.queryByRole('button', { name: 'pages.aiAgent.permissionSubmitSelection' })).not.toBeInTheDocument();
            expect(screen.getByText('pages.aiAgent.interactiveCommand.unsupportedHere')).toBeInTheDocument();
        });
    });
    describe('binding fingerprints', () => {
        const input = `command_input:sha256:${'a'.repeat(64)}`;
        const plan = `command_plan:sha256:${'b'.repeat(64)}`;
        const command = () => request([item({
            itemId: 'command', toolName: 'command_run', providerId: 'command.exec',
            expectedEffect: 'run_command', resourceScope: ['target:current_device', input, plan],
            operationScope: ['command_run'], suggestedMaxUses: 1,
            commandConfirmation: {
                command: 'Get-Process', shell: 'powershell', cwd: null, targetDeviceId: 'd',
                targetSessionId: 'host:1', timeoutMs: 1000, maxStdoutBytes: 1, maxStderrBytes: 1,
                executionBasis: 'template', oneShot: true,
                sandbox: { mode: 'unrestricted', attention: 'neutral', writableRoots: [], implicitWritable: [], identity: null },
            },
        })]);
        it('keeps fingerprints out of the visible scope and explains the binding in one sentence', () => {
            render(<AgentPermissionRequest request={command()} canDecide onDecide={vi.fn()} />);
            expect(screen.getByText('pages.aiAgent.permissionFingerprintNote')).toBeVisible();
            for (const fingerprint of [input, plan]) {
                expect(screen.queryByRole('checkbox', { name: fingerprint })).toBeNull();
                // Only the collapsed technical details carry the raw value.
                const shown = screen.getAllByText(new RegExp(fingerprint));
                expect(shown).toHaveLength(1);
                expect(shown[0]).not.toBeVisible();
            }
            expect(screen.getByText('pages.aiAgent.workspace.technicalDetails')).toBeVisible();
            expect(screen.getByRole('checkbox', { name: 'target:current_device' })).toBeChecked();
            // The single operation only names the tool: shown once, as the tool.
            expect(screen.getByText('target:current_device', { selector: 'p' })).toBeInTheDocument();
            expect(screen.queryByText(/command_run · command_run/)).toBeNull();
            expect(screen.queryByText('pages.aiAgent.permissionOperationScope')).toBeNull();
        });
        it('submits the hidden fingerprints with the approval, even after narrowing the visible scope', () => {
            const onDecide = vi.fn().mockResolvedValue(true);
            const { unmount } = render(<AgentPermissionRequest request={command()} canDecide onDecide={onDecide} />);
            fireEvent.click(submit());
            expect(onDecide.mock.calls[0][1][0]).toMatchObject({ decision: 'approve', resource_scope: ['target:current_device', input, plan], operation_scope: ['command_run'] });
            unmount();
            onDecide.mockClear();
            render(<AgentPermissionRequest request={command()} canDecide onDecide={onDecide} />);
            fireEvent.click(screen.getByRole('checkbox', { name: 'target:current_device' }));
            fireEvent.click(submit());
            expect(onDecide.mock.calls[0][1][0].resource_scope).toEqual([input, plan]);
        });
        it('shows the command before the scope', () => {
            render(<AgentPermissionRequest request={command()} canDecide onDecide={vi.fn()} />);
            const box = screen.getByTestId('command-confirmation');
            for (const later of [
                screen.getByText('target:current_device', { selector: 'p' }),
                screen.getByText('pages.aiAgent.permissionResourceScope'),
                screen.getByText('pages.aiAgent.permissionFingerprintNote'),
            ]) expect(box.compareDocumentPosition(later) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
        });
        it('shows no note when nothing was hidden', () => {
            render(<AgentPermissionRequest request={request()} canDecide onDecide={vi.fn()} />);
            expect(screen.queryByText('pages.aiAgent.permissionFingerprintNote')).toBeNull();
            expect(screen.queryByText('pages.aiAgent.workspace.technicalDetails')).toBeNull();
        });
    });
    it('shows a command restore review and denies the restore when the review is missing', async () => {
        const restore = { itemId: 'restore', providerId: 'file.text', toolName: 'file_restore_changes', expectedEffect: 'write_artifact' as const,
            resourceScope: [], operationScope: [] };
        const file = {path:'a.txt', rootLabel:'grant-1', authorizationSource:'directory_grant' as const, action:'rewrite_previous', overwrite:true, readCallId:'read', expectedSha256:'a'.repeat(64)};
        const review = {sourceResultCallId:'call-exec', fileCount:1, files:[file], oneShot:true};
        const incomplete = render(<AgentPermissionRequest request={request([item({...restore, restoreChangesConfirmation:{...review,files:[{...file,readCallId:null}]}})])} canDecide onDecide={vi.fn()} />);
        expect(screen.getByRole('checkbox')).toBeDisabled();
        incomplete.unmount();
        const { unmount } = render(<AgentPermissionRequest request={request([item({ ...restore, restoreChangesConfirmation: review })])} canDecide onDecide={vi.fn()} />);
        expect(screen.getByTestId('command-restore-confirmation')).toBeInTheDocument();
        expect(screen.getByRole('checkbox')).toBeEnabled();
        expect(screen.queryByText('pages.aiAgent.commandRestore.missing')).not.toBeInTheDocument();
        unmount();
        const onDecide = vi.fn().mockResolvedValue(true);
        render(<AgentPermissionRequest request={request([item(restore)])} canDecide onDecide={onDecide} />);
        expect(screen.getByText('pages.aiAgent.commandRestore.missing')).toBeInTheDocument();
        expect(screen.getByRole('checkbox')).toBeDisabled();
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0].decision).toBe('deny');
    });
    it('shows a skill bundle materialize summary and denies approval when summary is missing', () => {
        const materializeItem = {
            itemId: 'mat', providerId: 'file.artifact', toolName: 'skill_materialize_bundle',
            expectedEffect: 'write_artifact' as const, resourceScope: ['object:file_dir'], operationScope: ['write_artifact'],
            suggestedMaxUses: 1,
        };
        const confirmation = {
            skillName: 'brand-kit', skillVersion: 2, targetDirectoryLabel: 'Work', includeAssets: true,
            fileCount: 3, assetCount: 1, totalBytes: 4096, bundleSha256: 'a'.repeat(64), samplePaths: ['SKILL.md'],
        };
        const { unmount } = render(<AgentPermissionRequest request={request([item({ ...materializeItem, skillMaterializeConfirmation: confirmation })])} canDecide onDecide={vi.fn()} />);
        expect(screen.getByTestId('skill-materialize-confirmation')).toBeInTheDocument();
        expect(screen.getByRole('checkbox', { name: 'pages.aiAgent.permissionItemToggle' })).toBeEnabled();
        unmount();
        const onDecide = vi.fn().mockResolvedValue(true);
        render(<AgentPermissionRequest request={request([item(materializeItem)])} canDecide onDecide={onDecide} />);
        expect(screen.getByText('pages.aiAgent.skillMaterializeSummaryMissing')).toBeInTheDocument();
        expect(screen.getByRole('checkbox', { name: 'pages.aiAgent.permissionItemToggle' })).toBeDisabled();
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0].decision).toBe('deny');
    });
    it('requires a valid launch confirmation and enforces one-shot approval for app_launch', () => {
        const launchItem = {
            itemId: 'launch', providerId: 'app.launch', toolName: 'app_launch',
            expectedEffect: 'launch_app' as const, resourceScope: ['application_input:sha256:' + 'a'.repeat(64)],
            operationScope: ['app_launch'], suggestedMaxUses: 1,
        };
        const launchConfirmation = {
            target: { kind: 'executable' as const, value: 'C:\\Tools\\app.exe' },
            resolvedTarget: 'C:\\Tools\\app.exe',
            args: ['--flag'],
            cwd: null,
            runAsAdmin: false,
            targetDeviceId: 'device-1',
            targetSessionId: 'native:1',
            oneShot: true,
        };
        const onDecide = vi.fn().mockResolvedValue(true);
        const { unmount } = render(<AgentPermissionRequest request={request([item(launchItem)])} canDecide onDecide={onDecide} />);
        expect(screen.getByText('pages.aiAgent.launchSummaryMissing')).toBeInTheDocument();
        expect(screen.getByRole('checkbox', { name: 'pages.aiAgent.permissionItemToggle' })).toBeDisabled();
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0].decision).toBe('deny');
        unmount();
        onDecide.mockClear();
        render(<AgentPermissionRequest request={request([item({ ...launchItem, launchConfirmation })])} canDecide onDecide={onDecide} />);
        expect(screen.getByRole('checkbox', { name: 'pages.aiAgent.permissionItemToggle' })).toBeEnabled();
        expect(screen.getByRole('spinbutton')).toBeDisabled();
        expect(screen.getByRole('spinbutton')).toHaveValue(1);
        fireEvent.click(submit());
        expect(onDecide.mock.calls[0][1][0]).toMatchObject({ decision: 'approve', max_uses: 1 });
    });
});
