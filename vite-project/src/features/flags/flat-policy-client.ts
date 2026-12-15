import type * as Clients from '@/services/clients';

type PolicyName = 'AgentDataPolicy' | 'ApprovalRuntimeSettings' | 'ApprovalTraceSettings'
    | 'ModelMetricsSettings' | 'ScheduleBudgetPolicy' | 'SubagentPolicy' | 'GoalBudgetPolicy'
    | 'WebResearchPolicy' | 'WebSearch' | 'IssueConnections' | 'AgentSkillSettings'
    | 'RedactionRules' | 'ContextManagement';
export type PolicyClients = Pick<typeof Clients,
    `${'get' | 'update'}${PolicyName}` | 'listBundledSkills' | 'setBundledSkill'>;

export function unwrap<T>(result: { success?: boolean; data?: T | null; message?: string | null; code?: number }) {
    if (result.success === false || result.data == null) {
        throw Object.assign(new Error(result.message || 'Policy unavailable'), { code: result.code });
    }
    return result.data;
}
