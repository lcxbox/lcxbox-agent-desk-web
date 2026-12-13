import { Check, Ellipsis, Keyboard, Loader2, MessageSquarePlus, MonitorSmartphone, WandSparkles, SquareTerminal } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { AiAgentIcon } from '@/components/ai-agent-icon';
import { Button } from '@/components/ui/button';
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from '@/components/ui/collapsible';
import { ModelSelector } from '../desk/model-selector';
import type { AgentTerminalObjectRef, useAiAgentTerminalContext } from './use-ai-agent-terminal-context';

type Props = {
    shell: string;
    aiAvailable: boolean;
    completionEnabled: boolean;
    showAgent: boolean;
    showKeys: boolean;
    onKeys: () => void;
    more: boolean;
    context: ReturnType<typeof useAiAgentTerminalContext>;
    output: AgentTerminalObjectRef | null;
    orgId?: number;
    onMore: (value: boolean) => void;
    onCompletion: () => void;
    onAgent: () => void;
    onModel: (id: number | null) => void;
    onSwitch: () => void;
};

export function TerminalToolbar({
    shell, aiAvailable, completionEnabled, showAgent, showKeys, onKeys, more, context, output,
    orgId, onMore, onCompletion, onAgent, onModel, onSwitch,
}: Props) {
    const { t } = useTranslation();
    const keysButton = (
        <Button variant="ghost" size="sm" aria-pressed={showKeys} onClick={onKeys}
            aria-label={t('pages.deskTerminal.keys.title')} title={t('pages.deskTerminal.keys.title')}
            className="h-11 min-w-11 px-2 aria-pressed:bg-primary/10">
            <Keyboard />
            {aiAvailable && <>{t('pages.deskTerminal.keys.title')}{showKeys && <Check />}</>}
        </Button>
    );
    const switchShell = (
        <Button variant="ghost" size="sm" className="h-11 w-full justify-start px-2" onClick={onSwitch}>
            <SquareTerminal />{t('pages.deskTerminal.switchShell')}
        </Button>
    );

    function attachButton(personal: boolean) {
        const target = personal ? 'selectable_devices' : 'fixed_device';
        const active = context.target === target;
        const Icon = active && context.pending ? Loader2 : active && context.added ? Check
            : personal ? MonitorSmartphone : MessageSquarePlus;
        return (
            <Button variant="ghost" size="sm" className="h-auto min-h-11 w-full justify-start whitespace-normal px-2 text-left"
                disabled={!output || context.pending}
                title={t(personal ? 'pages.deskTerminal.agent.addPersonalHint' : 'pages.deskTerminal.agent.addHint')}
                onClick={() => output && context.attach(output, target)}>
                <Icon className={active && context.pending ? 'animate-spin' : ''} />
                <span aria-live="polite">
                    {active && context.added
                        ? t(personal ? 'pages.deskTerminal.agent.addedPersonal' : 'pages.deskTerminal.agent.added')
                        : t(personal ? 'pages.deskTerminal.agent.addPersonal' : 'pages.deskTerminal.agent.add')}
                    {active && context.error && (
                        <span className="block text-destructive">{t('pages.deskTerminal.agent.addFailed')}</span>
                    )}
                </span>
            </Button>
        );
    }

    return (
        <div className="terminal-tools flex shrink-0 items-center gap-1 border-b bg-card px-2 py-0.5 text-card-foreground">
            <div className="mr-auto flex min-w-0 items-center gap-2 px-1">
                <SquareTerminal className="terminal-wide size-4 shrink-0 text-muted-foreground" />
                <span className="truncate font-mono text-sm font-semibold" title={shell}>{shell}</span>
            </div>
            {aiAvailable && <>
                <Button variant="ghost" size="sm" aria-pressed={completionEnabled}
                    className="h-11 gap-1.5 px-2 aria-pressed:bg-primary/10 aria-pressed:text-foreground"
                    onClick={onCompletion} title={t('pages.deskTerminal.completion.toggleHint')}>
                    <WandSparkles className="terminal-wide" />{t('pages.deskTerminal.completion.title')}
                    <span aria-hidden className="relative h-3.5 w-6 rounded-full bg-muted-foreground/50 transition-colors data-[on=true]:bg-primary"
                        data-on={completionEnabled}>
                        <span className="absolute left-0.5 top-0.5 size-2.5 rounded-full bg-background transition-transform data-[on=true]:translate-x-2.5"
                            data-on={completionEnabled} />
                    </span>
                </Button>
                <Button variant="ghost" size="sm" aria-expanded={showAgent}
                    aria-label={t('pages.deskTerminal.agent.title')} title={t('pages.deskTerminal.agent.title')}
                    className="h-11 min-w-11 px-2 aria-expanded:bg-accent" onClick={onAgent}>
                    <AiAgentIcon className="size-4 text-primary" />
                    <span className="terminal-wide">{t('pages.deskTerminal.agent.title')}</span>
                </Button>
                <Collapsible open={more} onOpenChange={onMore}>
                    <CollapsibleTrigger asChild>
                        <Button variant="ghost" size="icon" className="size-11 aria-expanded:bg-accent"
                            aria-label={t('pages.deskTerminal.more')} title={t('pages.deskTerminal.more')}>
                            <Ellipsis />
                        </Button>
                    </CollapsibleTrigger>
                    <CollapsibleContent forceMount
                        className="absolute right-1 top-12 z-20 max-h-[calc(100cqh-3.25rem)] w-80 max-w-[calc(100%-0.5rem)] overflow-y-auto overscroll-contain rounded-lg border bg-popover p-2 text-popover-foreground shadow-lg data-[state=closed]:hidden">
                        {keysButton}
                        {attachButton(false)}
                        {context.personalAvailable && attachButton(true)}
                        {completionEnabled && (
                            <div className="border-t p-2 empty:hidden">
                                <ModelSelector role="completion" orgId={orgId} onChange={onModel}
                                    label={t('pages.desk.modelSelector.completionLabel')} />
                            </div>
                        )}
                        <div className="terminal-compact w-full border-t">{switchShell}</div>
                    </CollapsibleContent>
                </Collapsible>
            </>}
            {!aiAvailable && keysButton}
            <div className={aiAvailable ? 'terminal-wide border-l pl-1' : ''}>{switchShell}</div>
        </div>
    );
}
