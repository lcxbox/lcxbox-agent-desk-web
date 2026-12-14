import { useTranslation } from 'react-i18next';
import { ChevronDown, LoaderCircle, Send, X, Zap } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { DropdownMenu, DropdownMenuContent, DropdownMenuRadioGroup, DropdownMenuRadioItem, DropdownMenuTrigger } from '@/components/ui/dropdown-menu';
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
    const SendIcon = mode === 'steer' ? Zap : Send;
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
                <DropdownMenuRadioGroup value={mode}>
                    <DropdownMenuRadioItem value="queue" className="gap-2" onSelect={() => onModeChange?.('queue')}>
                        <Send className="size-4" aria-hidden="true" />{t('pages.aiAgent.queueSend')}
                    </DropdownMenuRadioItem>
                    <DropdownMenuRadioItem value="steer" className="gap-2" disabled={!canSteer} onSelect={() => onModeChange?.('steer')}>
                        <Zap className="size-4" aria-hidden="true" />{t('pages.aiAgent.steer')}
                    </DropdownMenuRadioItem>
                </DropdownMenuRadioGroup>
            </DropdownMenuContent>
        </DropdownMenu>}
        {(!turnRunning || allowQueue) && !stopping && <Button type="submit" className="agent-action agent-primary-action"
            title={sendLabel} aria-label={sendLabel} disabled={sendDisabled}>
            <SendIcon aria-hidden="true" className="h-4 w-4 shrink-0" />
            <span className="agent-action-label">{sendLabel}</span>
        </Button>}
    </>;
}
