import { useEffect, useMemo, useRef, useState, type ComponentProps } from 'react';
import { useTranslation } from 'react-i18next';
import { v4 } from 'uuid';
import { X } from 'lucide-react';
import { useToast } from '@/hooks/use-toast';
import { readAgentDraft, writeAgentDraft } from './agent-draft';
import { Button } from '@/components/ui/button';
import { SecretText } from '@/components/secret-placeholder';
import { AGENT_SECRET_ERROR_KEYS, deskErrorKey } from '@/lib/desk-error-i18n';
import { nextSecretKey, referencedSecretValues, rememberedSecretValues, rememberSecretValues, secretKeysIn, secretMarker,
    serializeSecretTexts, stripUnknownSecretMarkers, type SecretValues } from '@/lib/agent-secret-text';
import { respondToOwnerQuestion } from '@/services/clients';
import type { OwnerAnswer, OwnerQuestionAction, OwnerQuestionView } from '@/services/types';
import { insertAtSelection, SecretAwareTextarea, SecretInsertButton, useAgentSecretsAvailable } from './agent-secret-input';

type SubmissionKind = 'answer' | 'reply' | 'decline';

/** Text answers and the reply, in the order their secret markers are numbered. */
function draftTexts(answers: readonly (OwnerAnswer | null)[], reply: string): string[] {
    return [...answers.flatMap(answer => answer?.kind === 'text' ? [answer.value] : []), reply];
}

/** Restored drafts drop markers whose value did not survive a reload. */
function restoredAnswers(saved: unknown, count: number, values: SecretValues): (OwnerAnswer | null)[] | null {
    if (!Array.isArray(saved) || saved.length !== count) return null;
    return (saved as (OwnerAnswer | null)[]).map(answer => answer?.kind === 'text'
        ? { ...answer, value: stripUnknownSecretMarkers(answer.value, values) } : answer);
}

export function AgentOwnerQuestion({ session, wait, refresh }: {
    session: string;
    wait: OwnerQuestionView;
    refresh(): void;
}) {
    const { t } = useTranslation();
    const { toast } = useToast();
    const draftKey = JSON.stringify([session, wait.waitId]);
    const questions = wait.prompt.kind === 'questions' ? wait.prompt.questions : [];
    const attemptKey = draftKey + '/submission';
    // Inserted secret values live in memory only; drafts keep their markers.
    const [secretValues, setSecretValues] = useState(() => rememberedSecretValues(draftKey));
    const [answers, setAnswers] = useState<(OwnerAnswer | null)[]>(() => {
        try {
            const restored = restoredAnswers(JSON.parse(readAgentDraft(draftKey)), questions.length, secretValues);
            if (restored) return restored;
        } catch { /* A fresh question has no saved answers. */ }
        return questions.map(() => null);
    });
    const [reply, setReply] = useState(() => wait.prompt.kind === 'follow_up'
        ? stripUnknownSecretMarkers(readAgentDraft(draftKey), secretValues) : '');
    // A restored draft that lost secrets is different content: never retry it under the old identity.
    const [restoredChanged] = useState(() => readAgentDraft(draftKey) !== (wait.prompt.kind === 'follow_up' ? reply : JSON.stringify(answers))
        && readAgentDraft(draftKey) !== '');
    useEffect(() => { if (restoredChanged) writeAgentDraft(attemptKey, ''); }, [attemptKey, restoredChanged]);
    const secretsAvailable = useAgentSecretsAvailable();
    const secretKeys = useMemo(() => secretKeysIn(draftTexts(answers, reply), secretValues), [answers, reply, secretValues]);
    useEffect(() => rememberSecretValues(draftKey, referencedSecretValues(draftTexts(answers, reply), secretValues)),
        [draftKey, answers, reply, secretValues]);
    const [sending, setSending] = useState(false);
    const [closed, setClosed] = useState(false);
    const [failed, setFailed] = useState(false);
    // Only the submission identity is stored; any edit starts a new one.
    const attempt = useRef<{ kind: SubmissionKind; id: string } | null>(null);
    const [failure, setFailure] = useState<string | null>(null);
    const pending = useRef(false);
    const interactionPending = useRef(false);
    const interactionId = useRef('');
    const [interacting, setInteracting] = useState(false);
    const settled = useRef(false);
    const invalidateSubmission = () => {
        attempt.current = null;
        writeAgentDraft(attemptKey, '');
    };
    const finish = (status: string | null | undefined) => {
        if (settled.current) return;
        settled.current = true;
        if (status === 'timed_out') toast({ title: t('pages.aiAgent.ownerQuestionTimedOut') });
        writeAgentDraft(draftKey, '');
        writeAgentDraft(attemptKey, '');
        rememberSecretValues(draftKey, new Map());
        setClosed(true);
    };
    const interact = async () => {
        if (wait.deadlineUnixMs == null || interacting || interactionPending.current || pending.current || settled.current) return;
        interactionPending.current = true;
        interactionId.current ||= v4();
        setFailed(false);
        try {
            const result = await respondToOwnerQuestion({ session, waitId: wait.waitId,
                clientRequestId: interactionId.current, action: { kind: 'interact' } });
            if (!result.success) throw new Error();
            if (result.data === 'timed_out') finish(result.data);
            else if (result.data === 'interacting') setInteracting(true);
        } catch {
            if (!pending.current && !settled.current) setFailed(true);
        } finally {
            interactionPending.current = false;
            refresh();
        }
    };
    const setAnswer = (index: number, answer: OwnerAnswer) => {
        void interact();
        invalidateSubmission();
        const next = answers.map((item, i) => i === index ? answer : item);
        setAnswers(next);
        writeAgentDraft(draftKey, JSON.stringify(next));
    };
    const changeReply = (text: string) => {
        void interact();
        invalidateSubmission();
        setReply(text);
        writeAgentDraft(draftKey, text);
    };
    const insertSecret = (value: string, target: HTMLTextAreaElement | null, text: string, apply: (text: string) => void) => {
        const key = nextSecretKey(draftTexts(answers, reply), secretValues);
        const next = insertAtSelection(text, target, secretMarker(key));
        setSecretValues(current => new Map(current).set(key, value));
        apply(next.text);
        return next.caret;
    };
    const send = async (kind: SubmissionKind) => {
        if (pending.current) return;
        pending.current = true;
        setSending(true);
        setFailed(false);
        setFailure(null);
        const { texts, secretInputs } = serializeSecretTexts(draftTexts(answers, reply), secretValues);
        const secrets = secretInputs.length ? { secret_inputs: secretInputs } : {};
        let textIndex = 0;
        const action: OwnerQuestionAction = kind === 'decline' ? { kind }
            : kind === 'reply' ? { kind, text: texts.at(-1)!, ...secrets }
                : { kind, answers: answers.filter((a): a is OwnerAnswer => !!a)
                    .map(answer => answer.kind === 'text' ? { ...answer, value: texts[textIndex++] } : answer), ...secrets };
        if (!attempt.current) {
            try { attempt.current = JSON.parse(readAgentDraft(attemptKey)); } catch { /* First submission. */ }
        }
        if (attempt.current?.kind !== kind || typeof attempt.current.id !== 'string') attempt.current = { kind, id: v4() };
        writeAgentDraft(attemptKey, JSON.stringify(attempt.current));
        try {
            const result = await respondToOwnerQuestion({ session, waitId: wait.waitId,
                clientRequestId: attempt.current.id, action });
            if (!result.success) {
                const key = deskErrorKey(AGENT_SECRET_ERROR_KEYS, result.code);
                if (key) setFailure(t(key));
                throw new Error();
            }
            finish(result.data);
        } catch {
            setFailed(true);
        } finally {
            pending.current = false;
            setSending(false);
            refresh();
        }
    };
    if (closed) return null;
    return <section className="agent-owner-question min-w-0 max-w-full space-y-3 rounded-md border bg-card p-3 [overflow-wrap:anywhere]" aria-label={t('pages.aiAgent.ownerQuestions')}
        onClick={event => {
            if (!(event.target instanceof Element && event.target.closest('[data-owner-decision]'))) void interact();
        }}>
        {wait.prompt.kind === 'questions' ? <>
            <div className="flex items-center justify-between gap-2">
                <strong>{t('pages.aiAgent.ownerQuestions')}</strong>
                <Button type="button" data-owner-decision size="icon" variant="ghost" disabled={sending} aria-label={t('pages.aiAgent.memory.close')}
                    onClick={() => void send('decline')}><X /></Button>
            </div>
            {questions.map((q, i) => {
                const answer = answers[i];
                return <fieldset key={i} disabled={sending} className="min-w-0 space-y-2">
                    <legend className="max-w-full whitespace-pre-wrap text-sm font-medium"><SecretText text={q.question} /></legend>
                    <div className="flex flex-wrap gap-2">
                        {q.options?.map(option => <Button type="button" size="sm" key={option}
                            className="h-auto min-h-8 max-w-full whitespace-pre-wrap py-1.5 text-left"
                            aria-pressed={answer?.kind === 'choice' && answer.value === option}
                            variant={answer?.kind === 'choice' && answer.value === option ? 'default' : 'outline'}
                            onClick={() => setAnswer(i, { kind: 'choice', value: option })}>{option}</Button>)}
                        <Button type="button" size="sm" variant={answer?.kind === 'skipped' ? 'secondary' : 'ghost'}
                            aria-pressed={answer?.kind === 'skipped'} onClick={() => setAnswer(i, { kind: 'skipped' })}>
                            {t('pages.aiAgent.skipQuestion')}</Button>
                    </div>
                    <SecretField available={secretsAvailable} count={secretKeys.size} secretKeys={secretKeys}
                        aria-label={q.question} rows={1} value={answer?.kind === 'text' ? answer.value : ''}
                        onChange={e => setAnswer(i, { kind: 'text', value: e.target.value })}
                        onInsert={(value, element) => insertSecret(value, element, answer?.kind === 'text' ? answer.value : '',
                            text => setAnswer(i, { kind: 'text', value: text }))} />
                </fieldset>;
            })}
            <Button type="button" data-owner-decision size="sm" disabled={sending || answers.some(a => !a || (a.kind === 'text' && (!a.value.trim() || Array.from(a.value).length > 1024)))}
                onClick={() => void send('answer')}>{t('pages.aiAgent.send')}</Button>
        </> : <>
            <label className="block space-y-2"><span><SecretText text={wait.prompt.text} /></span>
                <SecretField available={secretsAvailable} count={secretKeys.size} secretKeys={secretKeys} disabled={sending}
                    value={reply} onChange={e => changeReply(e.target.value)}
                    onInsert={(value, element) => insertSecret(value, element, reply, changeReply)} /></label>
            <Button type="button" data-owner-decision size="sm" disabled={sending || !reply.trim() || Array.from(reply).length > 1024}
                onClick={() => void send('reply')}>{t('pages.aiAgent.subagents.sendReply')}</Button>
        </>}
        {!interacting && wait.deadlineUnixMs != null && <p className="text-xs text-muted-foreground">{t('pages.aiAgent.questionDeadline', { time: new Date(wait.deadlineUnixMs).toLocaleTimeString() })}</p>}
        {failed && <p role="alert" className="text-sm text-destructive">{failure ?? t('pages.aiAgent.directories.submitUnavailable')}</p>}
    </section>;
}

/** An answer field; with secrets available it gains the insert-secret button. */
function SecretField({ available, count, onInsert, ...props }: ComponentProps<typeof SecretAwareTextarea> & {
    available: boolean;
    count: number;
    onInsert: (value: string, element: HTMLTextAreaElement | null) => number;
}) {
    const field = useRef<HTMLTextAreaElement | null>(null);
    // The field keeps its place when the button appears, so focus and caret survive.
    return <div className="flex items-start gap-1">
        <div className="min-w-0 flex-1"><SecretAwareTextarea {...props} ref={field} /></div>
        {available && <SecretInsertButton className="h-9 w-9" target={field} count={count} disabled={props.disabled}
            onInsert={value => onInsert(value, field.current)} />}
    </div>;
}
