export interface FieldSpec {
    path: string;
    labelKey?: string;
    hintKey?: string;
    min: number;
    max: number;
    isBytes?: boolean;
}

export const MEMORY_FIELDS: readonly FieldSpec[] = [
    {
        path: 'memory_idle_ttl_days',
        labelKey: 'pages.aiAgentDataPolicy.fields.memoryIdleTtlDays',
        hintKey: 'pages.aiAgentDataPolicy.fields.memoryIdleTtlDaysHint',
        min: 0,
        max: 3650,
    },
    {
        path: 'old_memory_revision_days',
        labelKey: 'pages.aiAgentDataPolicy.fields.oldMemoryRevisionDays',
        min: 1,
        max: 365,
    },
    {
        path: 'max_memory_records',
        labelKey: 'pages.aiAgentDataPolicy.fields.maxMemoryRecords',
        min: 1,
        max: Number.MAX_SAFE_INTEGER,
    },
    {
        path: 'max_memory_body_bytes',
        labelKey: 'pages.aiAgentDataPolicy.fields.maxMemoryBodyBytes',
        min: 1,
        max: Number.MAX_SAFE_INTEGER,
        isBytes: true,
    },
    {
        path: 'max_memory_revisions_per_fact',
        labelKey: 'pages.aiAgentDataPolicy.fields.maxMemoryRevisionsPerFact',
        min: 1,
        max: 100,
    },
    {
        path: 'limits.memory.summary_bytes',
        labelKey: 'pages.aiAgentDataPolicy.fields.memorySummaryBytes',
        min: 1,
        max: 512,
        isBytes: true,
    },
    {
        path: 'limits.memory.current_summaries',
        labelKey: 'pages.aiAgentDataPolicy.fields.currentSummariesLimit',
        min: 1,
        max: 0xffff_ffff,
    },
    {
        path: 'limits.memory.current_summary_bytes',
        labelKey: 'pages.aiAgentDataPolicy.fields.currentSummaryBytes',
        min: 1,
        max: 0xffff_ffff,
        isBytes: true,
    },
    {
        path: 'limits.memory.read_batch',
        labelKey: 'pages.aiAgentDataPolicy.fields.memoryReadBatch',
        min: 1,
        max: 0xffff_ffff,
    },
];

export const HISTORY_FIELDS: readonly FieldSpec[] = [
    {
        path: 'history_retention_days',
        labelKey: 'pages.aiAgentDataPolicy.fields.historyRetentionDays',
        min: 1,
        max: 3650,
    },
    {
        path: 'max_history_records',
        labelKey: 'pages.aiAgentDataPolicy.fields.maxHistoryRecords',
        min: 1,
        max: Number.MAX_SAFE_INTEGER,
    },
    {
        path: 'max_history_body_bytes',
        labelKey: 'pages.aiAgentDataPolicy.fields.maxHistoryBodyBytes',
        min: 1,
        max: Number.MAX_SAFE_INTEGER,
        isBytes: true,
    },
    {
        path: 'conversation_title_max_chars',
        labelKey: 'pages.aiAgentDataPolicy.fields.conversationTitleMaxChars',
        min: 1,
        max: 0xffff_ffff,
    },
];

export const ADVANCED_FIELDS: readonly FieldSpec[] = [
    {
        path: 'max_term_records',
        labelKey: 'pages.aiAgentDataPolicy.fields.maxTermRecords',
        min: 1,
        max: Number.MAX_SAFE_INTEGER,
    },
    {
        path: 'max_metadata_bytes',
        labelKey: 'pages.aiAgentDataPolicy.fields.maxMetadataBytes',
        min: 8192,
        max: Number.MAX_SAFE_INTEGER,
        isBytes: true,
    },
    {
        path: 'max_retrieval_document_visits',
        labelKey: 'pages.aiAgentDataPolicy.fields.maxRetrievalDocumentVisits',
        min: 40,
        max: 100_000,
    },
    { path: 'limits.memory.draft_bytes', min: 1, max: 0xffff_ffff, isBytes: true },
    { path: 'limits.memory.source_refs', min: 1, max: 0xffff_ffff },
    { path: 'limits.memory.user_instructions_bytes', min: 1, max: 0xffff_ffff, isBytes: true },
    { path: 'limits.conversation.question_bytes', min: 1, max: 0xffff_ffff, isBytes: true },
    { path: 'limits.conversation.page_bytes', min: 1, max: 0xffff_ffff, isBytes: true },
    { path: 'limits.conversation.citations', min: 1, max: 0xffff_ffff },
    { path: 'limits.conversation.citation_bytes', min: 1, max: 0xffff_ffff, isBytes: true },
    { path: 'limits.conversation.citation_page_answers', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.snippet_bytes', min: 1, max: 0xffff_ffff, isBytes: true },
    { path: 'limits.retrieval.query_groups', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.query_chars', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.relevance_hits', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.time_hits', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.read_messages', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.search_window_days', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.max_search_conversations', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.query_candidates', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.relevance_roots', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.fragments_per_root', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.owner_scan_documents', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.history_keyword_scan_ms', min: 1, max: Number.MAX_SAFE_INTEGER },
    { path: 'limits.retrieval.memory_keyword_scan_ms', min: 1, max: Number.MAX_SAFE_INTEGER },
    { path: 'limits.retrieval.history_time_scan_ms', min: 1, max: Number.MAX_SAFE_INTEGER },
    { path: 'limits.retrieval.current_memory_selection_ms', min: 1, max: Number.MAX_SAFE_INTEGER },
    { path: 'limits.retrieval.owner_scan_ms', min: 1, max: Number.MAX_SAFE_INTEGER },
    { path: 'limits.retrieval.episode.relevance_calls', min: 0, max: 0xffff },
    { path: 'limits.retrieval.episode.time_pages', min: 0, max: 0xffff },
    { path: 'limits.retrieval.episode.read_calls', min: 0, max: 0xffff },
    { path: 'limits.retrieval.episode.read_bytes', min: 0, max: Number.MAX_SAFE_INTEGER, isBytes: true },
    { path: 'limits.retrieval.episode.response_bytes', min: 4, max: 0xffff_ffff, isBytes: true },
    { path: 'limits.retrieval.episode.query_devices', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.episode.query_cursors', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.episode.query_state_bytes', min: 1, max: 0xffff_ffff, isBytes: true },
    { path: 'limits.retrieval.episode.query_seen_sources', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.episode.query_delivered_calls', min: 1, max: 0xffff_ffff },
    { path: 'limits.retrieval.episode.query_ttl_ms', min: 1, max: Number.MAX_SAFE_INTEGER },
    { path: 'limits.retrieval.episode.unused_projection_ttl_ms', min: 1, max: Number.MAX_SAFE_INTEGER },
    { path: 'limits.processing.status_coverage', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.native_status_rows', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.native_status_items', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.native_status_model_items', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.native_status_source_refs', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.output_gc_interval_ms', min: 1, max: Number.MAX_SAFE_INTEGER },
    { path: 'limits.processing.output_gc_actor_batch_size', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.output_gc_batch_size', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.native_retention_page_size', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.history_capture_batch_size', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.history_scan_page_size', min: 1, max: 0xffff_ffff },
    { path: 'limits.processing.current_memory_page_size', min: 1, max: 0xffff_ffff },
];

export const ALL_FIELDS: readonly FieldSpec[] = [...MEMORY_FIELDS, ...HISTORY_FIELDS, ...ADVANCED_FIELDS];

const FIELD_DEFAULTS: Readonly<Record<string, number>> = {
    conversation_title_max_chars: 40,
    memory_idle_ttl_days: 180,
};

export function readPath(obj: unknown, path: string): number | undefined {
    let cursor: unknown = obj;
    for (const part of path.split('.')) {
        if (!cursor || typeof cursor !== 'object') return FIELD_DEFAULTS[path];
        cursor = (cursor as Record<string, unknown>)[part];
    }
    return typeof cursor === 'number' ? cursor : FIELD_DEFAULTS[path];
}

export function writePath(obj: Record<string, unknown>, path: string, value: number): Record<string, unknown> {
    const parts = path.split('.');
    if (parts.length === 1) {
        return { ...obj, [parts[0]]: value };
    }
    const [head, ...rest] = parts;
    const child = obj[head];
    const nextChild = writePath(
        child && typeof child === 'object' ? (child as Record<string, unknown>) : {},
        rest.join('.'),
        value,
    );
    return { ...obj, [head]: nextChild };
}
