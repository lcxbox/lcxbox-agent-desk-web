import { LoaderCircle, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';

export function AgentDeliveryCheck({ retrying, onCancel }: { retrying: boolean; onCancel: () => void }) {
    const { t } = useTranslation();
    const cancel = t('pages.aiAgent.cancelInputCheck');
    return <div className="flex items-center gap-2 text-sm text-muted-foreground">
        <LoaderCircle aria-hidden="true" className="size-4 shrink-0 animate-spin" />
        <span role="status" className="flex-1">
            {t(retrying ? 'pages.aiAgent.retryingInputCheck' : 'pages.aiAgent.checkingInput')}
        </span>
        <Button type="button" variant="ghost" size="icon" className="shrink-0"
            aria-label={cancel} title={cancel} onClick={onCancel}>
            <X aria-hidden="true" className="size-4" />
        </Button>
    </div>;
}
