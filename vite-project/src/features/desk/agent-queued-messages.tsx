import { useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { SecretText } from '@/components/secret-placeholder';
import type { SteerTarget } from '@/services/types';
import type { Promotion } from './agent-input-recovery';
import type { AiAgentQueuedMessage } from './use-ai-agent-chat';

const FOLDED_LINES = 4;
const FOLDED_CHARACTERS = 280;

/** Owner inputs waiting behind running work, in the order the server accepted them. */
type QueueActions = {
    onCancel: (requestId: string) => Promise<void>;
    onSteer?: (requestId: string, expected: SteerTarget) => Promise<void>;
    onCheck?: () => Promise<void>;
};
export function AgentQueuedMessages({ items, steerTarget, steerable, promotions, ...actions }: QueueActions & {
    items: AiAgentQueuedMessage[];
    steerTarget?: SteerTarget | null;
    steerable?: Set<string>;
    promotions?: Record<string, Promotion>;
}) {
    if (!items.length) return null;
    return <ol data-testid="agent-queued-messages" className="space-y-3">
        {items.map(item => <QueuedMessage key={item.id} item={item} {...actions}
            target={item.requestId && steerable?.has(item.requestId) ? steerTarget : null}
            promotion={item.requestId ? promotions?.[item.requestId] : undefined} />)}
    </ol>;
}

function QueuedMessage({ item, onCancel, onSteer, onCheck, target, promotion }: QueueActions & {
    item: AiAgentQueuedMessage; target?: SteerTarget | null; promotion?: Promotion;
}) {
    const { t } = useTranslation();
    const [expanded, setExpanded] = useState(false);
    const [cancelling, setCancelling] = useState(false);
    const locked = useRef<Promise<void> | null>(null);
    const pending = promotion?.state === 'sending' || promotion?.state === 'checking';
    // Once the chat tracks this operation it also owns dismissal during recovery.
    useLayoutEffect(() => {
        if (pending) locked.current = null;
    }, [pending]);
    const long = item.text.length > FOLDED_CHARACTERS || item.text.split('\n').length > FOLDED_LINES;
    const perform = (steer: boolean) => {
        if (locked.current || pending || !item.requestId) return;
        const action = steer ? target && onSteer?.(item.requestId, target) : onCancel(item.requestId);
        if (!action) return;
        locked.current = action;
        if (!steer) setCancelling(true);
        void action.finally(() => {
            if (locked.current !== action) return;
            locked.current = null;
            if (!steer) setCancelling(false);
        });
    };
    return <li data-agent-queued-message={item.id} className="ml-auto flex max-w-[90%] flex-col items-end gap-1">
        <div className="w-full rounded-lg bg-muted px-3 py-2 text-sm">
            <p className={`whitespace-pre-wrap ${long && !expanded ? 'line-clamp-4' : ''}`}><SecretText text={item.text} /></p>
            {long && <Button type="button" variant="link" size="sm" className="h-auto p-0 text-xs"
                aria-expanded={expanded} onClick={() => setExpanded(current => !current)}>
                {t(expanded ? 'pages.aiAgent.queuedMessage.collapse' : 'pages.aiAgent.queuedMessage.expand')}
            </Button>}
        </div>
        {item.state && <div className="flex flex-wrap items-center justify-end gap-2 text-xs text-muted-foreground">
            <span>{t(`pages.aiAgent.queuedMessage.${item.state}`)}</span>
            {promotion && <span role="status">{t(promotion.state === 'sending' ? 'pages.aiAgent.steering'
                : promotion.state === 'checking' ? 'pages.aiAgent.checkingSteer' : 'pages.aiAgent.steerFailed')}</span>}
            {promotion?.state === 'checking' && <Button type="button" variant="ghost" size="sm"
                disabled={!onCheck} onClick={() => void onCheck?.()}>{t('pages.aiAgent.checkInput')}</Button>}
            {item.state === 'queued' && item.requestId && target && onSteer && !pending && <Button type="button"
                variant="outline" size="sm" className="h-6 px-2 text-xs" disabled={cancelling} onClick={() => perform(true)}>
                {t('pages.aiAgent.steer')}
            </Button>}
            {item.state === 'queued' && item.requestId && <Button type="button" variant="ghost" size="sm"
                className="h-6 px-2 text-xs" disabled={cancelling || pending} onClick={() => perform(false)}>
                {t('pages.aiAgent.cancelQueuedRequest')}
            </Button>}
        </div>}
    </li>;
}
