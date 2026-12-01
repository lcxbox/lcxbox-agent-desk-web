import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogTitle } from '@/components/ui/dialog';
import { useConfirm } from '@/components/confirm-dialog';
import { AGENT_SECRET_ERROR_KEYS, deskErrorKeyOr } from '@/lib/desk-error-i18n';
import { useDeleteAiAgentSecret } from '@/services/hooks/aiAgentSessionController/useDeleteAiAgentSecret';
import { useListAiAgentSecrets } from '@/services/hooks/aiAgentSessionController/useListAiAgentSecrets';

/** The secrets entered in one conversation: kinds and times only, never values. */
export function AgentSecrets({ sessionId, open, onOpenChange }: {
    sessionId?: string | null;
    open: boolean;
    onOpenChange: (open: boolean) => void;
}) {
    const { t } = useTranslation();
    return <Dialog open={open} onOpenChange={onOpenChange}>
        <DialogContent aria-describedby={undefined} className="flex max-h-[85vh] max-w-xl flex-col overflow-hidden">
            <DialogTitle>{t('pages.aiAgent.secrets.title')}</DialogTitle>
            {open && sessionId && <SecretList key={sessionId} sessionId={sessionId} />}
        </DialogContent>
    </Dialog>;
}

function SecretList({ sessionId }: { sessionId: string }) {
    const { t } = useTranslation();
    const { confirm, dialog } = useConfirm();
    const [failure, setFailure] = useState<string | null>(null);
    const list = useListAiAgentSecrets({ session_id: sessionId }, { query: { staleTime: 0, gcTime: 0 } });
    const remove = useDeleteAiAgentSecret();
    const secrets = list.data?.success ? list.data.data ?? [] : null;
    const kindLabel = (kind: string) => kind === 'password' ? t('pages.aiAgent.secrets.kindPassword') : kind;
    const deleteSecret = async (secretRef: string) => {
        setFailure(null);
        if (!await confirm({ title: t('pages.aiAgent.secrets.deleteConfirm') })) return;
        try {
            const result = await remove.mutateAsync({ data: { session_id: sessionId, secret_ref: secretRef } });
            if (!result.success) setFailure(t(deskErrorKeyOr(AGENT_SECRET_ERROR_KEYS, result.code, 'pages.aiAgent.secrets.failed')));
        } catch {
            setFailure(t('pages.aiAgent.secrets.failed'));
        } finally {
            void list.refetch();
        }
    };
    return <div className="flex min-h-0 flex-col gap-3 overflow-y-auto agent-scrollbar">
        {dialog}
        {(failure || list.isError || (list.data && !list.data.success)) && <p role="alert" className="text-sm text-destructive">
            {failure ?? t('pages.aiAgent.secrets.failed')}</p>}
        {list.isPending && <p role="status">{t('pages.aiAgent.secrets.loading')}</p>}
        {secrets && !secrets.length && <p className="text-sm text-muted-foreground">{t('pages.aiAgent.secrets.empty')}</p>}
        {secrets && secrets.length > 0 && <ul className="space-y-2">
            {secrets.map(secret => <li key={secret.secretRef} className="flex flex-wrap items-center gap-2 rounded border p-2 text-sm">
                <div className="min-w-0 flex-1 break-all">
                    <p>{kindLabel(secret.kind)}</p>
                    <p className="text-xs text-muted-foreground">{new Date(secret.createdAt).toLocaleString()} · {secret.secretRef}</p>
                </div>
                <Button size="sm" variant="ghost" disabled={remove.isPending}
                    onClick={() => void deleteSecret(secret.secretRef)}>{t('pages.aiAgent.secrets.delete')}</Button>
            </li>)}
        </ul>}
    </div>;
}
