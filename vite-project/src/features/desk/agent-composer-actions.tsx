import { useTranslation } from 'react-i18next';
import { ChevronDown, LoaderCircle, Send, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu';
import type { AgentInputMode } from './agent-input-steering';

export function AgentComposerActions({ mode, canSteer, onModeChange, turnRunning, canStop, stopping, sendDisabled, allowQueue = false, onStop }: {
    mode?: AgentInputMode;
    canSteer?: boolean;
    onModeChange?: (mode: AgentInputMode) => void;
    turnRunning: boolean;
    canStop: boolean;
    stopping: boolean;
    sendDisabled: boolean;
    allowQueue?: boolean;
    onStop: () => void;
}) {
    const { t } = useTranslation();
    const stopLabel = t(stopping ? 'pages.aiAgent.stopping' : 'pages.aiAgent.stop');
    const sendLabel = t(mode === 'steer' ? 'pages.aiAgent.steer' : mode === 'queue' ? 'pages.aiAgent.queueSend' : 'pages.aiAgent.send');
    return <>
        {(turnRunning || canStop || stopping) && <Button type="button" className="agent-action agent-primary-action"
            aria-label={stopLabel} onClick={onStop} disabled={!canStop || stopping}>
            {turnRunning || stopping ? <LoaderCircle aria-hidden="true" className="h-4 w-4 shrink-0 animate-spin motion-reduce:animate-none" />
                : <X aria-hidden="true" className="h-4 w-4 shrink-0" />}
            <span className="agent-action-label">{stopLabel}</span>
        </Button>}
        {mode && !stopping && <DropdownMenu>
            <DropdownMenuTrigger asChild>
                <Button type="button" size="icon" variant="outline" aria-label={t('pages.aiAgent.inputMode')}>
                    <ChevronDown className="size-4" aria-hidden="true" />
                </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end">
                <DropdownMenuItem onSelect={() => onModeChange?.('queue')}>{t('pages.aiAgent.queueSend')}</DropdownMenuItem>
                <DropdownMenuItem disabled={!canSteer} onSelect={() => onModeChange?.('steer')}>{t('pages.aiAgent.steer')}</DropdownMenuItem>
            </DropdownMenuContent>
        </DropdownMenu>}
        {(!turnRunning || allowQueue) && !stopping && <Button type="submit" className={mode ? 'agent-action gap-1' : 'agent-action agent-primary-action'}
            aria-label={sendLabel} disabled={sendDisabled}>
            <Send aria-hidden="true" className="h-4 w-4 shrink-0" />
            <span className={mode ? undefined : 'agent-action-label'}>{sendLabel}</span>
        </Button>}
    </>;
}
