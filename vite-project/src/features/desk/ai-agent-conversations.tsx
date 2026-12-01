import { devicePath } from './device-target-paths';
import { Link } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { ArrowRight, RefreshCw } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Card, CardContent } from '@/components/ui/card';
import { Skeleton } from '@/components/ui/skeleton';
import { useListConnections } from '@/services/hooks/connectionController/useListConnections';
import { useQueryServerInfo } from '@/services/hooks/systemController/useQueryServerInfo';
import { clearSessionGrant } from './session-grant';
import { hasAiAgentBrowserEntry } from './ai-agent-features';
import { isAiAgentEnabled } from './ai-agent-switch';
import { AiAgentHubLayout } from './ai-agent-hub-layout';

import { PageTitle } from '@/features/layout/shell-header';
export type AgentDeviceChoice = {
    connectionId: string;
    deviceId: string;
    name: string | null | undefined;
    description: string | null | undefined;
};

export function AiAgentConversationChoices({
    devices,
    loading,
    error,
    refreshing,
    onRefresh,
    personalEnabled,
}: {
    devices: AgentDeviceChoice[];
    loading: boolean;
    error: boolean;
    refreshing: boolean;
    onRefresh: () => void;
    personalEnabled?: boolean;
}) {
    const { t } = useTranslation();

    return <AiAgentHubLayout>
        <div className="flex flex-wrap items-start justify-between gap-3">
            <div className="space-y-1">
                <PageTitle className="text-xl font-semibold">{t('pages.aiAgent.overview.conversationsTitle')}</PageTitle>
                <p className="text-sm text-muted-foreground">{t('pages.aiAgent.overview.conversationsDescription')}</p>
            </div>
            <div className="flex flex-wrap gap-2">
                {personalEnabled && <Button asChild size="sm">
                    <Link to="/ai-agent/conversation">{t('pages.aiAgent.conversations.personal')}</Link>
                </Button>}
                <Button variant="outline" size="sm" onClick={onRefresh} disabled={refreshing}>
                    <RefreshCw className={`mr-2 h-4 w-4 ${refreshing ? 'animate-spin' : ''}`} aria-hidden="true" />
                    {t('pages.aiAgent.conversations.refresh')}
                </Button>
            </div>
        </div>
        {loading ? <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-3">
            {[0, 1, 2].map(index => <Skeleton key={index} className="h-32 rounded-xl" />)}
        </div> : error ? <p role="alert" className="rounded-lg border p-6 text-sm text-destructive">
            {t('pages.aiAgent.conversations.loadFailed')}
        </p> : devices.length === 0 ? <p className="rounded-lg border p-6 text-sm text-muted-foreground">
            {t('pages.aiAgent.conversations.empty')}
        </p> : <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-3">
            {devices.map(device => <Card key={device.connectionId} className="flex flex-col justify-between gap-4 p-4">
                <CardContent className="space-y-1 p-0">
                    <h2 className="truncate font-medium" title={device.name || undefined}>
                        {device.name || t('pages.deskList.unnamedConnection')}
                    </h2>
                    {device.description && <p className="truncate text-xs text-muted-foreground" title={device.description}>
                        {device.description}
                    </p>}
                </CardContent>
                <Button asChild size="sm" className="w-full">
                    <Link to={devicePath(device.deviceId, 'agent')}
                        onClick={() => clearSessionGrant(device.connectionId)}>
                        {t('pages.aiAgent.conversations.open')}
                        <ArrowRight className="ml-2 h-4 w-4" aria-hidden="true" />
                    </Link>
                </Button>
            </Card>)}
        </div>}
    </AiAgentHubLayout>;
}

export default function AiAgentConversations() {
    const connections = useListConnections();
    const serverInfo = useQueryServerInfo();
    const enabled = hasAiAgentBrowserEntry(serverInfo.data?.data?.ai_agent);
    const devices = enabled ? (connections.data?.data ?? [])
        .filter(connection => !!connection.device_id && isAiAgentEnabled(connection.ai_agent_settings))
        .map(connection => ({
            connectionId: connection.connection_id,
            deviceId: connection.device_id!,
            name: connection.peer.display_name,
            description: connection.peer.operation_system,
        })) : [];

    return <AiAgentConversationChoices
        personalEnabled={enabled}
        devices={devices}
        loading={connections.isLoading || serverInfo.isLoading}
        error={connections.isError || serverInfo.isError}
        refreshing={connections.isFetching || serverInfo.isFetching}
        onRefresh={() => { void connections.refetch(); void serverInfo.refetch(); }}
    />;
}
