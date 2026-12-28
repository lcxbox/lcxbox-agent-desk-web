import { useDeferredValue, useEffect, useRef, useState } from 'react';
import { LoaderCircle } from 'lucide-react';
import { Disclosure } from '@/components/ui/disclosure';
import { SecretText } from '@/components/secret-placeholder';
import { useTranslation } from 'react-i18next';

export function AgentReasoning({ text }: { text?: string | null }) {
    const { t } = useTranslation();
    if (!text?.trim()) return null;
    return <Disclosure className="mb-2 rounded-md border bg-muted/30 px-3 py-2 text-muted-foreground" title={<>{t('pages.aiAgent.reasoning')}</>} summaryClassName="cursor-pointer select-none text-sm">

        <div className="mt-2 max-h-80 overflow-y-auto whitespace-pre-wrap break-words text-sm"><SecretText text={text} /></div>
    </Disclosure>;
}

export function StreamingReasoningPreview({ text, streaming }: { text: string; streaming: boolean }) {
    const { t } = useTranslation();
    const deferred = useDeferredValue(text);
    const rendered = deferred || text;
    const [open, setOpen] = useState(streaming);
    const userInteractedRef = useRef(false);
    useEffect(() => {
        if (!userInteractedRef.current) setOpen(streaming);
    }, [streaming]);
    if (!rendered) return null;
    return (
        <Disclosure
            className="mb-2 rounded-md border bg-muted/30 px-3 py-2 text-muted-foreground"
            open={open}
            onOpenChange={(next) => {
                userInteractedRef.current = true;
                setOpen(next);
            }}
            title={streaming
                ? <span className="inline-flex items-center gap-1.5"><LoaderCircle className="h-3.5 w-3.5 animate-spin" aria-hidden="true" />{t('pages.aiAgent.reasoningStreaming')}</span>
                : <>{t('pages.aiAgent.reasoning')}</>}
            summaryClassName="cursor-pointer select-none text-sm"
        >
            <div className="mt-2 max-h-80 overflow-y-auto whitespace-pre-wrap break-words text-sm"><SecretText text={rendered} /></div>
        </Disclosure>
    );
}
