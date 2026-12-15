import * as clients from '@/services/clients';
import type { Resolver } from './flat-types';
import { automation, createPolicySource, numeric } from './flat-policy-common';
import { unwrap } from './flat-policy-client';

export { policyLabel } from './flat-policy-common';

const common = createPolicySource(clients, false);

export const policySource: Resolver = (entry, ctx) => {
    if (entry.key.startsWith('automation_policy.')) {
        return { id: 'automation', async load(signal) {
            const current = unwrap(await clients.getAutomationPolicy({ signal }));
            return automation(current, next => clients.updateAutomationPolicy({
                expectedRevision: current.revision, ...next,
            }).then(unwrap));
        } };
    }
    if (entry.key === 'terminal_completion.max_output_tokens') {
        return { id: 'completion', async load(signal) {
            const { revision, maxOutputTokens } = unwrap(await clients.getTerminalCompletion({ signal }));
            return { [entry.key]: numeric(maxOutputTokens, 1, 0xffff_ffff,
                next => clients.updateTerminalCompletion({ expectedRevision: revision, maxOutputTokens: next }).then(unwrap)) };
        } };
    }
    if (entry.key.startsWith('usage_retention.')) {
        return { id: 'usage', async load(signal) {
            const current = unwrap(await clients.getUsageRetention({ signal }));
            return {
                'usage_retention.turn_days': numeric(current.turn_days, 1, 10000,
                    next => clients.updateUsageRetention({ ...current, turn_days: next }).then(unwrap)),
                'usage_retention.agent_session_days': {
                    ...numeric(current.agent_session_days, 1, 10000,
                        next => clients.updateUsageRetention({ ...current, agent_session_days: next }).then(unwrap)),
                    confirm: next => Number(next) < current.agent_session_days
                        ? ctx.t('pages.usageRetention.agentSessionShrinkWarning') : undefined,
                },
            };
        } };
    }
    return common(entry, ctx);
};
