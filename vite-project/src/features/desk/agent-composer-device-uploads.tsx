import { HardDriveUpload, LoaderCircle, RotateCcw, X } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Progress } from '@/components/ui/progress';
import { formatBytes } from '@/lib/utils';
import type { AgentDeviceUploadItem } from './use-agent-device-uploads';

function formatEta(seconds: number): string {
    if (!Number.isFinite(seconds) || seconds <= 0) return '';
    const rounded = Math.ceil(seconds);
    if (rounded < 60) return `${rounded}s`;
    const mins = Math.floor(rounded / 60);
    const secs = rounded % 60;
    return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
}

export function AgentComposerDeviceUploads({
    items,
    limitError,
    onCancel,
    onRetry,
    onRemove,
}: {
    items: readonly AgentDeviceUploadItem[];
    limitError?: string | null;
    onCancel: (localId: string) => void;
    onRetry: (localId: string) => void;
    onRemove: (localId: string) => void;
}) {
    const { t } = useTranslation();
    if (!items.length && !limitError) return null;

    return (
        <div className="space-y-1.5" data-testid="agent-composer-device-uploads">
            {limitError && <p role="alert" className="text-xs text-destructive">{limitError}</p>}
            {items.length > 0 && (
                <div className="flex flex-wrap gap-1.5">
                    {items.map(item => {
                        const displayName = item.resolvedFileName ?? item.fileName;
                        const active = item.status === 'queued'
                            || item.status === 'connecting'
                            || item.status === 'awaiting_approval'
                            || item.status === 'transferring'
                            || item.status === 'confirming';
                        const failed = item.status === 'error' || item.status === 'unconfirmed';
                        const cancelled = item.status === 'cancelled';
                        const eta = item.status === 'transferring' ? formatEta(item.remainingSeconds) : '';

                        return (
                            <div
                                key={item.localId}
                                className={`flex min-w-52 max-w-full flex-col gap-1 rounded-md border px-2 py-1.5 text-xs ${
                                    failed
                                        ? 'border-destructive/50 bg-destructive/5 text-destructive'
                                        : 'bg-muted/40 text-foreground'
                                }`}
                            >
                                <div className="flex items-center gap-1.5">
                                    {active
                                        ? <LoaderCircle className="h-3.5 w-3.5 shrink-0 animate-spin" aria-hidden="true" />
                                        : <HardDriveUpload className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />}
                                    <span className="max-w-44 truncate font-medium" title={displayName}>{displayName}</span>
                                    <span className="shrink-0 text-muted-foreground">{formatBytes(item.sizeBytes)}</span>
                                    {active && item.status !== 'confirming' && (
                                        <Button
                                            type="button"
                                            variant="ghost"
                                            size="sm"
                                            className="ml-auto h-5 px-1.5 text-[11px]"
                                            aria-label={`${t('pages.aiAgent.deviceUploads.cancel')} ${displayName}`}
                                            onClick={() => onCancel(item.localId)}
                                        >
                                            {t('pages.aiAgent.deviceUploads.cancel')}
                                        </Button>
                                    )}
                                    {(failed || cancelled) && (
                                        <Button
                                            type="button"
                                            variant="ghost"
                                            size="icon"
                                            className="ml-auto h-5 w-5 shrink-0"
                                            aria-label={`${t('pages.aiAgent.deviceUploads.retry')} ${displayName}`}
                                            title={t('pages.aiAgent.deviceUploads.retry')}
                                            onClick={() => onRetry(item.localId)}
                                        >
                                            <RotateCcw className="h-3 w-3" aria-hidden="true" />
                                        </Button>
                                    )}
                                    <Button
                                        type="button"
                                        variant="ghost"
                                        size="icon"
                                        className={`h-5 w-5 shrink-0 ${!active && !failed && !cancelled ? 'ml-auto' : ''}`}
                                        aria-label={`${t('pages.aiAgent.uploads.remove')} ${displayName}`}
                                        title={t('pages.aiAgent.uploads.remove')}
                                        onClick={() => onRemove(item.localId)}
                                    >
                                        <X className="h-3 w-3" aria-hidden="true" />
                                    </Button>
                                </div>
                                {item.status === 'transferring' && (
                                    <Progress value={item.progress} className="h-1" />
                                )}
                                <div className="flex flex-wrap items-center gap-x-2 text-[11px] text-muted-foreground">
                                    <span>{item.deviceName}</span>
                                    {item.status === 'awaiting_approval' && (
                                        <span>{t('pages.aiAgent.deviceUploads.awaitingApproval')}</span>
                                    )}
                                    {item.status === 'connecting' && (
                                        <span>{t('pages.aiAgent.deviceUploads.connecting')}</span>
                                    )}
                                    {item.status === 'confirming' && (
                                        <span>{t('pages.aiAgent.deviceUploads.confirming')}</span>
                                    )}
                                    {item.status === 'queued' && (
                                        <span>{t('pages.aiAgent.deviceUploads.queued')}</span>
                                    )}
                                    {item.status === 'transferring' && (
                                        <>
                                            <span>{item.progress}%</span>
                                            {item.speed > 0 && <span>{formatBytes(item.speed)}/s</span>}
                                            {eta && <span>{eta}</span>}
                                        </>
                                    )}
                                    {item.status === 'completed' && (
                                        <span>{t('pages.aiAgent.deviceUploads.completed')}</span>
                                    )}
                                    {cancelled && (
                                        <span>{t('pages.aiAgent.deviceUploads.cancelled')}</span>
                                    )}
                                    {item.error && (
                                        <span role="alert" className="max-w-56 truncate text-destructive" title={item.error}>
                                            {item.error}
                                        </span>
                                    )}
                                </div>
                            </div>
                        );
                    })}
                </div>
            )}
        </div>
    );
}
