import type { TFunction } from 'i18next';
import type { IssueConnectionUpdate, RedactionRuleDto, SearchProvider } from '@/services/types';
import type { Column, FlatSource, Item } from './flat-types';
import { type PolicyClients, unwrap } from './flat-policy-client';

function webSearch(api: PolicyClients, t: TFunction): FlatSource {
    return { id: 'search', async load(signal) {
        const { revision, provider, providers, has_api_key } = unwrap(await api.getWebSearch({ signal }));
        const requiresKey = providers.find(p => p.provider === provider)?.requires_api_key;
        return {
            'web_search.provider': {
                kind: 'select', value: provider,
                choices: providers.map(p => ({ label: p.display_name, value: p.provider })),
                confirm: next => has_api_key && next !== provider ? t('flags.searchChange') : undefined,
                save: next => api.updateWebSearch({ expected_revision: revision, provider: next as SearchProvider }).then(unwrap),
            },
            'web_search.api_key': {
                kind: 'password', value: null, configured: has_api_key, disabled: !requiresKey,
                draftScope: provider + ':' + revision,
                hint: t(requiresKey ? 'pages.webSearch.keyPrivate' : 'pages.webSearch.noKey'),
                defaultLabel: has_api_key ? t('pages.webSearch.clearKey') : undefined,
                validate: next => next === null || String(next).trim() ? undefined : t('pages.webSearch.replaceKey'),
                save: next => api.updateWebSearch({ expected_revision: revision, provider, api_key: String(next ?? '') }).then(unwrap),
            },
        };
    } };
}

function redaction(api: PolicyClients, t: TFunction): FlatSource {
    return { id: 'redaction', async load(signal) {
        const { rules, revision } = unwrap(await api.getRedactionRules({ signal }));
        return { 'redaction.rules': {
            kind: 'list', value: rules, newItem: { kind: '', matchType: 'pattern', value: '' },
            columns: [
                { name: 'kind', kind: 'text', label: t('pages.redactionRules.kind'), required: true },
                { name: 'matchType', kind: 'select', label: t('pages.redactionRules.matchType'), choices: [
                    { label: t('pages.redactionRules.matchField'), value: 'field' },
                    { label: t('pages.redactionRules.matchPattern'), value: 'pattern' },
                ] },
                { name: 'value', kind: 'text', label: t('pages.redactionRules.value'), required: true },
            ],
            validate: next => {
                const rows = next as Item[];
                if (rows.length > 64) return t('pages.redactionRules.reason.too_many_rules');
                if (rows.some(row => String(row.kind).length > 32)) return t('pages.redactionRules.reason.invalid_kind');
                if (rows.some(row => row.matchType === 'pattern' && String(row.value).length > 512)) {
                    return t('pages.redactionRules.reason.pattern_too_long');
                }
            },
            save: next => api.updateRedactionRules({ expectedRevision: revision, rules: next as RedactionRuleDto[] }).then(unwrap),
        } };
    } };
}

function issueColumns(t: TFunction, manager: boolean): Column[] {
    const columns: Column[] = [
        { name: 'enabled', kind: 'select', label: t('pages.issueConnections.enabled') },
        { name: 'platform', kind: 'select', label: t('pages.issueConnections.platform'), choices: [
            { value: 'gitea', label: 'Gitea' }, { value: 'github', label: 'GitHub' },
        ] },
        { name: 'name', kind: 'text', label: t('pages.issueConnections.name'), required: true },
        { name: 'instance_url', kind: 'text', label: t('pages.issueConnections.instance_url'), required: true },
        { name: 'mcp_url', kind: 'text', label: t('pages.issueConnections.mcp_url'), required: true },
    ];
    if (manager) columns.push({ name: 'actors', kind: 'text', label: t('flags.issueAccountIds') });
    return [...columns,
        { name: 'stored', kind: 'text', label: t('flags.issueStoredCredentials'), readOnly: true },
        { name: 'token', kind: 'password', label: t('pages.issueConnections.token'), placeholder: t('pages.issueConnections.keepToken') },
        { name: 'clearToken', kind: 'select', label: t('pages.issueConnections.clearToken') },
        { name: 'ca', kind: 'textarea', label: t('pages.issueConnections.customCa'), placeholder: t('pages.issueConnections.keepCa') },
        { name: 'clearCa', kind: 'select', label: t('pages.issueConnections.clearCa') },
    ];
}

function issueUpdate(row: Item): IssueConnectionUpdate {
    return {
        connection_ref: String(row.connection_ref || crypto.randomUUID()),
        name: String(row.name), platform: row.platform as IssueConnectionUpdate['platform'], enabled: Boolean(row.enabled),
        instance_url: String(row.instance_url), mcp_url: String(row.mcp_url),
        allowed_actor_ids: String(row.actors).split(/[,，\s]+/).filter(Boolean),
        token: row.clearToken ? '' : String(row.token) || null,
        extra_ca_pem: row.clearCa ? '' : String(row.ca) || null,
    };
}

function issues(api: PolicyClients, t: TFunction, manager: boolean): FlatSource {
    return { id: 'issues', async load(signal) {
        const { revision, connections } = unwrap(await api.getIssueConnections({ signal }));
        const credentials = { token: '', ca: '', clearToken: false, clearCa: false };
        return { 'issue_connections.connections': {
            kind: 'list', columns: issueColumns(t, manager), draftScope: String(revision),
            value: connections.map(({ name, platform, enabled, instance_url, mcp_url, connection_ref, allowed_actor_ids, has_token, has_custom_ca }) => ({
                ...credentials, name, platform, enabled, instance_url, mcp_url, connection_ref, actors: allowed_actor_ids.join(', '),
                stored: [has_token && t('pages.issueConnections.token'), has_custom_ca && t('pages.issueConnections.customCa')]
                    .filter(Boolean).join(' · ') || t('flags.none'),
            })),
            newItem: { ...credentials, name: '', platform: 'gitea', enabled: false, instance_url: '', mcp_url: '',
                connection_ref: '', actors: manager ? '' : '1', stored: t('flags.none') },
            confirm: next => (next as Item[]).some(row => row.clearCa || row.clearToken) ? t('flags.issueClear') : undefined,
            validate: next => (next as Item[]).some(row => (row.clearCa && row.ca) || (row.clearToken && row.token))
                ? t('pages.issueConnections.invalid') : undefined,
            save: next => api.updateIssueConnections({
                expected_revision: revision, connections: (next as Item[]).map(issueUpdate),
            }).then(unwrap),
        } };
    } };
}

export function policyLists(api: PolicyClients, key: string, t: TFunction, manager: boolean): FlatSource | undefined {
    switch (key) {
        case 'issue_connections.connections': return issues(api, t, manager);
        case 'redaction.rules': return redaction(api, t);
        case 'web_search.provider':
        case 'web_search.api_key': return webSearch(api, t);
        case 'agent_skill_settings.enable_remote_skill_fetch': return { id: 'skill-settings', async load(signal) {
            const { enableRemoteSkillFetch } = unwrap(await api.getAgentSkillSettings({ signal }));
            return { [key]: { kind: 'select', value: enableRemoteSkillFetch,
                save: v => api.updateAgentSkillSettings({ enableRemoteSkillFetch: Boolean(v) }).then(unwrap) } };
        } };
        case 'agent_bundled_skills.disabled': return { id: 'bundled-skills', async load(signal) {
            const { revision, skills } = unwrap(await api.listBundledSkills({ signal }));
            return { [key]: { kind: 'select', value: null,
                objects: skills.map(({ name, enabled }) => ({ id: name, label: name, field: {
                    kind: 'select', value: enabled,
                    save: v => api.setBundledSkill(name, { expectedRevision: revision, enabled: Boolean(v) }).then(unwrap),
                } })),
            } };
        } };
    }
}
