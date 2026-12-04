import { useCallback, useEffect, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { LoaderCircle } from 'lucide-react';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent } from '@/components/ui/card';
import type { BackgroundServiceDto } from '@/services/types';
import { listBackgroundServices, stopBackgroundService } from './agent-data-api';
import { AgentRunDuration } from './agent-run-duration';
import { devicePath } from './device-target-paths';

const prefix = 'pages.aiAgent.historySearch.';
const REFRESH_MS = 10_000;

/** Where a service's conversation opens: its workbench, or its main conversation. */
export function backgroundServicePath(service: BackgroundServiceDto): string | undefined {
    if (service.workbenchId) return `/ai-agent/workbench?${new URLSearchParams({ workbench: service.workbenchId })}`;
    if (!service.navigationConversationId) return undefined;
    const path = service.navigationDeviceId ? devicePath(service.navigationDeviceId, 'agent') : '/ai-agent/conversation';
    return `${path}?${new URLSearchParams({ conversation: service.navigationConversationId })}`;
}

/** The owner's running background services across conversations; renders nothing without any. */
export function AgentBackgroundServices() {
    const { t } = useTranslation();
    const [services, setServices] = useState<BackgroundServiceDto[]>([]);
    const [loadFailed, setLoadFailed] = useState(false);
    const [stopping, setStopping] = useState<string | null>(null);
    const [stopFailed, setStopFailed] = useState(false);
    const epoch = useRef(0);
    const load = useCallback(async () => {
        const stamp = ++epoch.current;
        try {
            const next = await listBackgroundServices();
            if (stamp === epoch.current) { setServices(next); setLoadFailed(false); }
        } catch { if (stamp === epoch.current) setLoadFailed(true); }
    }, []);
    useEffect(() => {
        void load();
        const timer = window.setInterval(() => void load(), REFRESH_MS);
        return () => { window.clearInterval(timer); epoch.current++; };
    }, [load]);
    const stop = async (service: BackgroundServiceDto) => {
        if (stopping) return;
        setStopping(service.executionGeneration); setStopFailed(false);
        try {
            await stopBackgroundService(service);
            // The stop is recorded; the service stays listed as stopping until its device confirms.
            epoch.current++;
            setServices(previous => previous.map(item =>
                item.executionGeneration === service.executionGeneration ? { ...item, stopRequested: true } : item));
            await load();
        } catch { setStopFailed(true); }
        finally { setStopping(null); }
    };
    if (services.length === 0 && !loadFailed) return null;
    return <div className="space-y-3">
        <h2 className="text-lg font-medium">{t(`${prefix}backgroundServices`)}</h2>
        {loadFailed && <p role="alert" className="text-destructive">{t(`${prefix}backgroundServicesFailed`)}</p>}
        {stopFailed && <p role="alert" className="text-destructive">{t(`${prefix}stopServiceFailed`)}</p>}
        {services.map(service => {
            const path = backgroundServicePath(service);
            return <Card key={service.executionGeneration}><CardContent className="space-y-2 pt-4">
                <p className="break-all font-mono text-sm">{service.command}</p>
                <p className="text-xs text-muted-foreground">{service.deviceName ?? service.deviceId}
                    {' · '}<AgentRunDuration since={service.dispatchedAt} /></p>
                <div className="flex gap-2">
                    {path && <Button variant="link" className="px-0" asChild><Link to={path}>{t(`${prefix}openConversation`)}</Link></Button>}
                    {service.stopRequested
                        ? <Badge variant="outline" className="self-center">{t('pages.aiAgent.backgroundState.cancel_requested')}</Badge>
                        : <Button variant="outline" size="sm" disabled={stopping !== null} onClick={() => void stop(service)}>
                            {stopping === service.executionGeneration && <LoaderCircle className="mr-1 h-4 w-4 animate-spin" aria-hidden="true" />}
                            {t(`${prefix}stopService`)}
                        </Button>}
                </div>
            </CardContent></Card>;
        })}
    </div>;
}
