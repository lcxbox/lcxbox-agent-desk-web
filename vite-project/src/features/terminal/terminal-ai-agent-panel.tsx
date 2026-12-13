import { AgentComposerInput } from '../desk/agent-composer-input';
import { type PointerEvent as ReactPointerEvent, useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import {
    X,
    Loader2,
    AlertCircle,
    Wrench,
    ClipboardCopy,
    CornerDownLeft,
    Ban,
    Play,
    Keyboard,
    ArrowDown,
} from 'lucide-react';
import { Button } from '@/components/ui/button';
import { AiAgentIcon } from '@/components/ai-agent-icon';
import { Badge } from '@/components/ui/badge';
import { AiGeneratedMark } from '@/components/ai-generated-mark';
import { MarkdownContent } from '@/components/markdown-content';
import { agentErrorMessage, contentRetractionMessage } from '@/lib/agent-error-i18n';
import type {
    CommandSuggestion,
    AgentState,
    RiskLevel,
    TerminalAiAgentMode,
} from './use-terminal-ai-agent';
import { ExecLifecycle } from '../exec/exec-lifecycle';
import type { ExecEntry, ExecRequestInput } from '../exec/use-confirm-exec';
import type { ExecPtyClient } from '../exec/exec-pty-client';
import { ModelSelector } from '../desk/model-selector';
import { useFollowLatest } from '@/hooks/use-follow-latest';

/** Confirmed-execution controls shared by AI surfaces via
 *  `useConfirmExec`. Omitted when the agent is rendered suggest-only. */
export type AgentExecControls = {
    entries: Record<number, ExecEntry>;
    requestPreview: (rowIndex: number, input: ExecRequestInput) => void;
    approve: (rowIndex: number) => void | Promise<void>;
    reject: (rowIndex: number) => void;
    cancel: (rowIndex: number) => void;
    dismiss: (rowIndex: number) => void;
    ptyClient: (rowIndex: number) => ExecPtyClient | null;
};

/** Per-turn stride for the exec entry index, so suggestions from different turns
 *  in the multi-turn log never collide on a shared `useConfirmExec` row key
 *  (`turnIndex * stride + rowIndex`). A turn never proposes anywhere near this
 *  many commands. */
const AI_AGENT_INDEX_STRIDE = 100;
const AI_AGENT_MIN_WIDTH = 280;
const AI_AGENT_MAX_WIDTH = 720;

/** Map a suggested-command risk level to a badge colour (mirrors other AI
 *  panel so the two AI surfaces read consistently). */
function riskClass(risk: RiskLevel): string {
    switch (risk) {
        case 'low':
            return 'bg-green-500/20 text-green-300 border-green-500/40';
        case 'medium':
            return 'bg-yellow-500/20 text-yellow-300 border-yellow-500/40';
        case 'high':
            return 'bg-orange-500/20 text-orange-300 border-orange-500/40';
        default:
            return 'bg-red-500/20 text-red-300 border-red-500/40';
    }
}

type SuggestionRowProps = {
    index: number;
    suggestion: CommandSuggestion;
    onFill: (command: string) => void;
    /** Confirmed-execution controls; omitted in suggest-only contexts. */
    exec?: AgentExecControls;
};

/**
 * One proposed command. Actions are gated on the server-computed `decision`,
 * never a model-self-reported field (suggest-only invariant):
 * - `blocked`: shown as a hard-denied warning with no actions and no injection.
 * - `not_executable` / `confirm_required`: Fill (type it into the shell without a
 *   trailing Enter — the operator presses Enter themselves) and Copy.
 * - `confirm_required` additionally offers Run, which the operator chooses to
 *   promote the suggestion into the host's sealed confirm-exec chain (the host
 *   re-classifies the command server-side and an explicit preview/approval is
 *   still required). Run only appears when `exec` controls are wired and the
 *   device's execution ceiling allows it; otherwise the host returns a
 *   non-executable preview with guidance.
 */
function SuggestionRow({ index, suggestion, onFill, exec }: SuggestionRowProps) {
    const { t } = useTranslation();
    const [copied, setCopied] = useState(false);
    const blocked = suggestion.decision === 'blocked';
    const canRun = !!exec && suggestion.decision === 'confirm_required';
    const entry = exec?.entries[index];
    // A non-executable preview that is not a hard block is typically the device
    // execution ceiling being too low; guide the operator to raise it.
    const modeBlocked =
        entry?.phase === 'error' &&
        !!entry.preview &&
        !entry.preview.executable &&
        !entry.preview.blocked_reason;

    const copy = async () => {
        try {
            await navigator.clipboard.writeText(suggestion.command);
            setCopied(true);
            window.setTimeout(() => setCopied(false), 1500);
        } catch {
            // Clipboard may be unavailable (insecure context); ignore silently.
        }
    };

    return (
        <div className="rounded-md border border-border/60 bg-background/40 p-2 text-sm">
            <div className="flex items-start justify-between gap-2">
                <code className="break-all font-mono text-xs text-foreground">
                    {suggestion.command}
                </code>
                <Badge variant="outline" className={riskClass(suggestion.risk)}>
                    {t(`pages.deskTerminal.agent.risk.${suggestion.risk}`, suggestion.risk)}
                </Badge>
            </div>
            {suggestion.note && (
                <p className="mt-1 text-xs text-muted-foreground">{suggestion.note}</p>
            )}
            {blocked ? (
                <div className="mt-2 flex items-center gap-1 text-xs text-red-400">
                    <Ban className="h-3.5 w-3.5" />
                    {t(
                        'pages.deskTerminal.agent.blockedHint',
                    )}
                </div>
            ) : (
                <>
                    <div className="mt-2 flex flex-wrap gap-2">
                        <Button
                            size="sm"
                            variant="secondary"
                            onClick={() => onFill(suggestion.command)}
                        >
                            <CornerDownLeft className="mr-1 h-3.5 w-3.5" />
                            {t('pages.deskTerminal.agent.fill')}
                        </Button>
                        <Button size="sm" variant="ghost" onClick={copy}>
                            <ClipboardCopy className="mr-1 h-3.5 w-3.5" />
                            {copied
                                ? t('pages.deskTerminal.agent.copied')
                                : t('pages.deskTerminal.agent.copy')}
                        </Button>
                        {canRun && !entry && (
                            <Button
                                size="sm"
                                variant="secondary"
                                onClick={() =>
                                    exec!.requestPreview(index, {
                                        shell: suggestion.shell,
                                        command: suggestion.command,
                                        cwd: suggestion.cwd ?? null,
                                        reason: suggestion.note,
                                        ioMode: { type: 'non_interactive' },
                                    })
                                }
                            >
                                <Play className="mr-1 h-3.5 w-3.5" />
                                {t('pages.deskTerminal.agent.run')}
                            </Button>
                        )}
                        {canRun && !entry && (
                            <Button
                                size="sm"
                                variant="secondary"
                                onClick={() =>
                                    exec!.requestPreview(index, {
                                        shell: suggestion.shell,
                                        command: suggestion.command,
                                        cwd: suggestion.cwd ?? null,
                                        reason: suggestion.note,
                                        ioMode: {
                                            type: 'pty',
                                            initial_rows: 24,
                                            initial_cols: 80,
                                        },
                                    })
                                }
                            >
                                <Keyboard className="mr-1 h-3.5 w-3.5" />
                                {t('pages.deskTerminal.agent.runInteractive')}
                            </Button>
                        )}
                    </div>
                    {exec && entry && (
                        <ExecLifecycle
                            entry={entry}
                            onApprove={() => exec.approve(index)}
                            onReject={() => exec.reject(index)}
                            onCancel={() => exec.cancel(index)}
                            onDismiss={() => exec.dismiss(index)}
                            ptyClient={exec.ptyClient(index)}
                        />
                    )}
                    {modeBlocked && (
                        <p className="mt-1 text-[10px] text-muted-foreground">
                            {t('pages.deskTerminal.agent.execGuide')}
                        </p>
                    )}
                </>
            )}
        </div>
    );
}

export type TerminalAiAgentPanelProps = {
    compact?: boolean;
    state: AgentState;
    /** `modelId` is the manager-selected agent model, or null when the selector is
     *  hidden (open-source signal) — then no `model_id` is sent. */
    onAsk: (mode: TerminalAiAgentMode, question: string, modelId: number | null) => void;
    onReset: () => void;
    onClose: () => void;
    /** Inject the command into the shell input without a trailing Enter. */
    onFill: (command: string) => void;
    /** Confirmed-execution controls; omitted in suggest-only contexts. */
    exec?: AgentExecControls;
    /** Manager-only active-organization id, threaded to the model selector so the
     *  agent catalog and preference are org-scoped. Undefined for the personal
     *  view / open-source control end. */
    orgId?: number;
};

/**
 * The in-Terminal AI Agent side panel. Two scenarios share one surface:
 * `how_to` (describe an intent → command suggestions) and `explain_error`
 * (explain the latest error → a fix). Streaming progress and the final
 * suggestions render inline; every action is suggest-only.
 */
export function TerminalAiAgentPanel({
    compact = false,
    state,
    onAsk,
    onReset,
    onClose,
    onFill,
    exec,
    orgId,
}: TerminalAiAgentPanelProps) {
    const { t } = useTranslation();
    const [mode, setMode] = useState<TerminalAiAgentMode>('how_to');
    const [question, setQuestion] = useState('');
    // The manager-selected agent model, or null when the selector is hidden.
    const [modelId, setModelId] = useState<number | null>(null);
    const closeButton = useRef<HTMLButtonElement>(null);
    useLayoutEffect(() => {
        if (compact) closeButton.current?.focus({ preventScroll: true });
    }, [compact]);
    const [panelWidth, setPanelWidth] = useState(320);
    const panel = useRef<HTMLDivElement>(null);
    const resizeStartRef = useRef<{ x: number; width: number } | null>(null);

    const running = state.phase === 'running';
    const streamedText =
        state.committedText + (running ? state.partialText : '');

    // Follow streaming output only while the reader remains at the bottom. If
    // they scroll up to inspect an earlier turn, preserve that position and
    // offer an explicit jump back to the latest content.
    const {
        scrollRef,
        onScroll,
        showJumpToLatest,
        jumpToLatest,
    } = useFollowLatest();

    const onResizePointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
        resizeStartRef.current = { x: event.clientX, width: panelWidth };
        event.currentTarget.setPointerCapture(event.pointerId);
        event.preventDefault();
    };

    const onResizePointerMove = (event: ReactPointerEvent<HTMLDivElement>) => {
        const start = resizeStartRef.current;
        if (!start) return;
        const containerLimit = Math.max(
            AI_AGENT_MIN_WIDTH,
            Math.floor((panel.current?.parentElement?.clientWidth || window.innerWidth) * 0.55),
        );
        setPanelWidth(
            Math.min(
                AI_AGENT_MAX_WIDTH,
                containerLimit,
                Math.max(AI_AGENT_MIN_WIDTH, start.width + start.x - event.clientX),
            ),
        );
    };

    const onResizePointerUp = (event: ReactPointerEvent<HTMLDivElement>) => {
        resizeStartRef.current = null;
        if (event.currentTarget.hasPointerCapture(event.pointerId)) {
            event.currentTarget.releasePointerCapture(event.pointerId);
        }
    };

    const submit = () => {
        if (running) return;
        if (mode === 'how_to' && !question.trim()) return;
        onAsk(mode, question.trim(), modelId);
        setQuestion('');
    };

    return (
        <div ref={panel}
            className={compact
                ? 'absolute inset-0 z-30 flex flex-col overflow-hidden bg-card text-card-foreground'
                : 'relative flex h-full max-w-[55%] shrink-0 flex-col overflow-hidden border-l border-border bg-card text-card-foreground'}
            style={compact ? undefined : { width: panelWidth }}
        >
            {!compact && <div
                role="separator"
                aria-orientation="vertical"
                aria-label={t('pages.deskTerminal.agent.resizePanel')}
                className="absolute inset-y-0 left-0 z-20 w-1 cursor-col-resize touch-none bg-transparent transition-colors hover:bg-primary/40"
                onPointerDown={onResizePointerDown}
                onPointerMove={onResizePointerMove}
                onPointerUp={onResizePointerUp}
                onPointerCancel={onResizePointerUp}
            />}
            <div className="flex shrink-0 items-center justify-between border-b border-border pl-3 pr-1">
                <div className="flex items-center gap-2 font-medium">
                    <AiAgentIcon className="h-4 w-4 text-violet-500" />
                    {t('pages.deskTerminal.agent.title')}
                </div>
                <Button ref={closeButton} variant="ghost" size="icon" className="size-11 shrink-0"
                    aria-label={t('pages.deskTerminal.agent.close')} onClick={onClose}>
                    <X className="h-4 w-4" />
                </Button>
            </div>

            <div className="relative min-h-0 flex-1">
                <div
                    ref={scrollRef}
                    onScroll={onScroll}
                    data-testid="terminal-ai-agent-scroll-area"
                    className="h-full space-y-4 overflow-y-auto p-3"
                >
                {/* AI interaction disclosure: informs the user, from the first interaction
                    and for every session, that they are interacting with an AI agent.
                    Standing element at the top of the log (never a one-time, dismissible
                    banner) so it is always present and clearly distinguishable. Distinct from
                    the aiDisclaimer accuracy caveat in the footer. */}
                <p
                    role="note"
                    className="rounded-md border border-border bg-muted/50 px-2 py-1 text-xs font-medium text-foreground"
                >
                    {t('pages.deskTerminal.agent.aiIdentityNotice')}
                </p>
                {state.turns.map((turn, turnIndex) => {
                    const isLast = turnIndex === state.turns.length - 1;
                    return (
                        <div key={turnIndex} className="space-y-2">
                            <div className="flex justify-end">
                                <div className="max-w-[90%] whitespace-pre-wrap break-words rounded-md bg-primary/10 px-2 py-1 text-sm text-foreground">
                                    {turn.question ||
                                        t('pages.deskTerminal.agent.explainErrorTurn')}
                                </div>
                            </div>

                            {turn.answer ? (
                                <div className="space-y-3">
                                    {/* AI-generated marking (Art.50(2)) for the
                                        agent answer. Driven by the answer being
                                        present, not by provenance (fail-closed). */}
                                    <AiGeneratedMark provenance={turn.provenance} />
                                    {turn.answer.explanation_md && (
                                        <MarkdownContent className="text-sm text-foreground">
                                            {turn.answer.explanation_md}
                                        </MarkdownContent>
                                    )}
                                    {turn.answer.suggestions.map((s, rowIndex) => (
                                        <SuggestionRow
                                            key={rowIndex}
                                            index={turnIndex * AI_AGENT_INDEX_STRIDE + rowIndex}
                                            suggestion={s}
                                            onFill={onFill}
                                            exec={exec}
                                        />
                                    ))}
                                    {turn.answer.suggestions.length === 0 && (
                                        <p className="text-xs text-muted-foreground">
                                            {t('pages.deskTerminal.agent.noSuggestions')}
                                        </p>
                                    )}
                                </div>
                            ) : (
                                isLast && (
                                    <div className="space-y-2">
                                        {state.tools.length > 0 && (
                                            <div className="space-y-1">
                                                {state.tools.map((tool, i) => (
                                                    <div
                                                        key={i}
                                                        className="flex items-center gap-1 text-xs text-muted-foreground"
                                                    >
                                                        <Wrench className="h-3.5 w-3.5" />
                                                        {t(
                                                            'pages.deskTerminal.agent.toolRan',
                                                            { name: tool.name },
                                                        )}
                                                    </div>
                                                ))}
                                            </div>
                                        )}

                                        {(running || state.phase === 'error') && streamedText && (
                                            <div className="space-y-2">
                                                {/* AI-generated marking (Art.50(2)) for the
                                                    streaming answer, shown as soon as text is
                                                    exposed — not only once the answer settles —
                                                    so first exposure is always marked. Driven by
                                                    the AI text being present (fail-closed); the
                                                    model is not yet known mid-stream. */}
                                                <AiGeneratedMark />
                                                <MarkdownContent className="text-sm text-muted-foreground">
                                                    {streamedText}
                                                </MarkdownContent>
                                            </div>
                                        )}

                                        {running &&
                                            !streamedText &&
                                            state.tools.length === 0 && (
                                                <div className="flex items-center gap-1 text-xs text-muted-foreground">
                                                    <Loader2 className="h-3.5 w-3.5 animate-spin" />
                                                    {t('pages.deskTerminal.agent.thinking')}
                                                </div>
                                            )}

                                        {state.phase === 'error' && (
                                            <div className="flex items-start gap-2 rounded-md border border-red-500/40 bg-red-500/10 p-2 text-sm text-red-300">
                                                <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
                                                <span>
                                                    {state.retractionReason
                                                        ? contentRetractionMessage(t, state.retractionReason)
                                                        : agentErrorMessage(
                                                              t,
                                                              state.errorCode,
                                                              state.error,
                                                              t('pages.deskTerminal.agent.error'),
                                                          )}
                                                </span>
                                            </div>
                                        )}
                                    </div>
                                )
                            )}
                        </div>
                    );
                })}
                </div>
                {showJumpToLatest && (
                    <Button
                        type="button"
                        variant="secondary"
                        size="icon"
                        className="absolute right-3 bottom-3 h-9 w-9 rounded-full shadow-lg"
                        onClick={jumpToLatest}
                        aria-label={t('pages.deskTerminal.agent.scrollToLatest')}
                        title={t('pages.deskTerminal.agent.scrollToLatest')}
                    >
                        <ArrowDown className="h-4 w-4" />
                    </Button>
                )}
            </div>

            <div className="max-h-[clamp(4rem,calc(100%-6.5rem),65%)] shrink-0 overflow-y-auto overscroll-contain border-t border-border p-3">
                {/* Standing reminder that AI output is fallible and should be verified. */}
                <p className="mb-2 text-xs text-muted-foreground">
                    {t('pages.deskTerminal.agent.aiDisclaimer')}
                </p>
                <div className="mb-2 flex flex-wrap gap-1">
                    <Button
                        size="sm"
                        variant={mode === 'how_to' ? 'default' : 'outline'}
                        onClick={() => setMode('how_to')}
                    >
                        {t('pages.deskTerminal.agent.modeHowTo')}
                    </Button>
                    <Button
                        size="sm"
                        variant={mode === 'explain_error' ? 'default' : 'outline'}
                        onClick={() => setMode('explain_error')}
                    >
                        {t('pages.deskTerminal.agent.modeExplain')}
                    </Button>
                </div>
                {mode === 'how_to' ? (
                    <AgentComposerInput sendDisabled={running || !question.trim()} onSend={submit}
                        className="min-h-16 w-full resize-none rounded-md border border-input bg-background px-2 py-1 text-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                        placeholder={t(
                            'pages.deskTerminal.agent.askPlaceholder',
                        )}
                        value={question}
                        onChange={(e) => setQuestion(e.target.value)}
                    />
                ) : (
                    <p className="text-xs text-muted-foreground">
                        {t(
                            'pages.deskTerminal.agent.explainHint',
                        )}
                    </p>
                )}
                {/* Manager-only agent-model picker; renders nothing against an
                    open-source signal server, leaving the flow unchanged. */}
                <div className="mt-2">
                    <ModelSelector
                        role="agent"
                        orgId={orgId}
                        onChange={setModelId}
                        className="border-input bg-background text-foreground"
                    />
                </div>
                <div className="mt-2 flex flex-wrap gap-2">
                    <Button size="sm" onClick={submit} disabled={running}>
                        {running && <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" />}
                        {t('pages.deskTerminal.agent.ask')}
                    </Button>
                    {(state.phase === 'done' || state.phase === 'error' || running) && (
                        <Button size="sm" variant="ghost" onClick={onReset}>
                            {t('pages.deskTerminal.agent.reset')}
                        </Button>
                    )}
                </div>
            </div>
        </div>
    );
}
