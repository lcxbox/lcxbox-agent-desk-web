import { getRedactionRules, updateRedactionRules } from '@/services/clients';
import { RedactionRulesEditor, type RedactionRulesApi } from './redaction-rules-editor';

const api: RedactionRulesApi = {
    async load() { const result = await getRedactionRules(); if (!result.success || !result.data) throw new Error('Credential rules unavailable'); return result.data; },
    async save(request) { const result = await updateRedactionRules(request); if (!result.success || !result.data?.rules) throw new Error('Credential rules save failed'); return result.data.rules; },
};

export function RedactionRulesSettings() { return <RedactionRulesEditor api={api} />; }
