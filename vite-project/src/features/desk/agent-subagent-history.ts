import { mergeAgentMessages } from './agent-message-history';
import type { PersistedSnapshot } from './use-ai-agent-chat';

type Message = PersistedSnapshot['messages'][number];
export type SubagentHistory = {
    messages: Message[];
    nextBefore: string | null;
    hasMore: boolean;
};

/** Latest polling updates content without resetting an older or exhausted cursor. */
export function refreshSubagentHistory(prior: SubagentHistory | null, snapshot: PersistedSnapshot): SubagentHistory {
    return {
        messages: mergeAgentMessages(prior?.messages ?? [], snapshot.messages),
        nextBefore: prior ? prior.nextBefore : snapshot.messagePage?.nextBeforeMessageId ?? null,
        hasMore: prior ? prior.hasMore : snapshot.messagePage?.hasMore ?? false,
    };
}

/** An older history page supplies presentation only, never fresh permissions or native authority. */
export function prependSubagentHistory(prior: SubagentHistory, page: PersistedSnapshot): SubagentHistory {
    return {
        messages: mergeAgentMessages(page.messages, prior.messages),
        nextBefore: page.messagePage?.nextBeforeMessageId ?? null,
        hasMore: page.messagePage?.hasMore ?? false,
    };
}
