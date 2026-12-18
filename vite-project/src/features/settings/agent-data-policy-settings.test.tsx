import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { deskErrorCodeEnum, type AgentDataPolicy, type PolicyView } from '@/services/types';
import { AgentDataPolicyEditor, createAgentDataPolicyApi } from './agent-data-policy-settings';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then((m) => m.reactI18nextMock()));

function samplePolicy(overrides: Partial<AgentDataPolicy> = {}): AgentDataPolicy {
    return {
        revision: 4,
        history_retention_days: 90,
        old_memory_revision_days: 30,
        max_memory_revisions_per_fact: 10,
        max_history_records: 10000,
        max_history_body_bytes: 50 * 1024 * 1024,
        max_memory_records: 1000,
        max_memory_body_bytes: 2 * 1024 * 1024,
        max_term_records: 2_000_000,
        max_metadata_bytes: 128 * 1024 * 1024,
        max_retrieval_document_visits: 10_000,
        conversation_title_max_chars: 40,
        memory_idle_ttl_days: 180,
        limits: {
            memory: {
                summary_bytes: 160,
                draft_bytes: 2048,
                source_refs: 8,
                current_summaries: 48,
                current_summary_bytes: 12288,
                read_batch: 8,
                user_instructions_bytes: 8192,
            },
            conversation: {
                question_bytes: 16384,
                page_bytes: 262144,
                citations: 64,
                citation_bytes: 8192,
                citation_page_answers: 100,
            },
            retrieval: {
                snippet_bytes: 512,
                query_groups: 4,
                query_chars: 256,
                relevance_hits: 10,
                time_hits: 50,
                read_messages: 20,
                search_window_days: 90,
                search_conversations: 8,
                query_candidates: 40,
                relevance_roots: 20,
                fragments_per_root: 3,
                history_keyword_scan_ms: 3000,
                memory_keyword_scan_ms: 3000,
                history_time_scan_ms: 3000,
                current_memory_selection_ms: 3000,
                owner_scan_documents: 128,
                owner_scan_ms: 3000,
                episode: {
                    relevance_calls: 4,
                    time_pages: 10,
                    read_calls: 12,
                    read_bytes: 131072,
                    response_bytes: 32768,
                    query_devices: 10000,
                    query_cursors: 32,
                    query_state_bytes: 1048576,
                    query_seen_sources: 500,
                    query_delivered_calls: 32,
                    query_ttl_ms: 1800000,
                    unused_projection_ttl_ms: 1800000,
                },
            },
            processing: {
                status_coverage: 50,
                native_status_rows: 25,
                native_status_items: 24,
                native_status_model_items: 3,
                native_status_source_refs: 4,
                output_gc_interval_ms: 300000,
                output_gc_actor_batch_size: 32,
                output_gc_batch_size: 64,
                native_retention_page_size: 64,
                history_capture_batch_size: 64,
                history_scan_page_size: 128,
                current_memory_page_size: 64,
            },
        },
        ...overrides,
    };
}

function sampleView(overrides: Partial<AgentDataPolicy> = {}): PolicyView {
    return { policy: samplePolicy(overrides), issues: [] };
}

describe('AgentDataPolicyEditor', () => {
    it('loads policy, edits idle TTL = 0, lossless byte limits, and advanced fields while keeping revision synced', async () => {
        const initial = sampleView();
        initial.issues = [
            {
                level: 'warning',
                code: 'relevance_page_limited',
                fields: ['limits.retrieval.relevance_hits'],
                message: 'Sample advisory warning',
            },
        ];
        const saved = sampleView({
            revision: 5,
            memory_idle_ttl_days: 0,
            max_memory_body_bytes: 2_123_456,
            limits: {
                ...initial.policy.limits!,
                retrieval: {
                    ...initial.policy.limits!.retrieval!,
                    relevance_hits: 15,
                },
            },
        });

        const getPolicy = vi.fn().mockResolvedValue({ success: true, code: 0, data: initial });
        const postPolicy = vi.fn().mockResolvedValue({ success: true, code: 0, data: saved });
        const api = createAgentDataPolicyApi(getPolicy, postPolicy);

        render(<AgentDataPolicyEditor api={api} />);

        expect(await screen.findByText('Revision 4')).toBeVisible();
        expect(screen.getByText('Sample advisory warning')).toBeVisible();
        expect(screen.getByText('Equals 2 MB (2097152 B)')).toBeVisible();

        const idleInput = screen.getByLabelText('Inactive memory eviction (days)');
        const bytesInput = screen.getByLabelText('Max memory body storage (bytes)');
        fireEvent.change(idleInput, { target: { value: '0' } });
        fireEvent.change(bytesInput, { target: { value: '2123456' } });

        fireEvent.click(screen.getByRole('button', { name: /Advanced limits/i }));
        const relevanceInput = screen.getByLabelText('limits.retrieval.relevance_hits');
        fireEvent.change(relevanceInput, { target: { value: '15' } });

        fireEvent.click(screen.getByRole('button', { name: 'Save policy' }));

        await waitFor(() => expect(screen.getByText('Policy saved.')).toBeVisible());
        expect(postPolicy).toHaveBeenCalledTimes(1);
        const sent = postPolicy.mock.calls[0][0];
        expect(sent.expected_revision).toBe(4);
        expect(sent.policy.revision).toBe(4);
        expect(sent.policy.memory_idle_ttl_days).toBe(0);
        expect(sent.policy.max_memory_body_bytes).toBe(2_123_456);
        expect(sent.policy.limits.retrieval.relevance_hits).toBe(15);
        expect(sent.policy.limits.processing.output_gc_interval_ms).toBe(300000);
        expect(screen.getByText('Revision 5')).toBeVisible();
    });

    it('surfaces INVALID_PARAMS field errors and handles REVISION_CONFLICT without losing draft until reload', async () => {
        const getPolicy = vi.fn()
            .mockResolvedValueOnce({ success: true, code: 0, data: sampleView() })
            .mockResolvedValueOnce({ success: true, code: 0, data: sampleView({ revision: 7, memory_idle_ttl_days: 90 }) });
        const postPolicy = vi.fn()
            .mockRejectedValueOnce(
                Object.assign(new Error('invalid'), {
                    code: deskErrorCodeEnum.INVALID_PARAMS,
                    data: {
                        issues: [
                            {
                                level: 'error',
                                code: 'value_out_of_range',
                                fields: ['memory_idle_ttl_days'],
                                message: 'memory_idle_ttl_days must be <= 3650',
                            },
                        ],
                    },
                }),
            )
            .mockRejectedValueOnce(
                Object.assign(new Error('conflict'), {
                    code: deskErrorCodeEnum.REVISION_CONFLICT,
                    data: { current_revision: 7 },
                }),
            );
        const api = createAgentDataPolicyApi(getPolicy, postPolicy);

        render(<AgentDataPolicyEditor api={api} />);

        const idleInput = await screen.findByLabelText('Inactive memory eviction (days)');
        fireEvent.change(idleInput, { target: { value: '9999' } });
        fireEvent.click(screen.getByRole('button', { name: 'Save policy' }));

        expect(await screen.findByText('memory_idle_ttl_days must be <= 3650')).toBeVisible();
        expect(idleInput).toHaveAttribute('aria-invalid', 'true');

        fireEvent.change(idleInput, { target: { value: '120' } });
        fireEvent.click(screen.getByRole('button', { name: 'Save policy' }));

        expect(await screen.findByText(/current revision 7/)).toBeVisible();
        expect(idleInput).toHaveValue('120');

        fireEvent.click(screen.getAllByRole('button', { name: 'Reload' })[0]);
        await waitFor(() => expect(screen.getByText('Revision 7')).toBeVisible());
        expect(screen.getByLabelText('Inactive memory eviction (days)')).toHaveValue('90');
    });
});
