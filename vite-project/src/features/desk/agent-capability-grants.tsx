import { useTranslation } from 'react-i18next';
import { LoaderCircle, ShieldCheck, X } from 'lucide-react';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import type { CapabilityGrantDto } from '@/services/types';
import {
    distinctOperationScopes, isReusableWebHost, permissionOperationLabel, permissionResourceLabel, permissionToolLabel,
} from './agent-permission-labels';
import { BindingFingerprintNote, splitBindingFingerprints } from './agent-permission-fingerprints';

/**
 * The conversation's capability grants. A component of its own, so the list
 * is built only while the details sheet shows it, not on every page render.
 */
export function AgentCapabilityGrants({ grants, canRevoke, revoking, onRevoke }: {
    grants: CapabilityGrantDto[];
    canRevoke: boolean;
    revoking: string | null;
    onRevoke: (grantId: string) => Promise<boolean>;
}) {
    const { t } = useTranslation();
    if (grants.length === 0) return null;
    return (
        <div data-testid="ai-agent-capability-grants" className="space-y-3 rounded-md border border-emerald-500/40 p-3">
            <div>
                <p className="flex items-center gap-2 text-sm font-medium">
                    <ShieldCheck className="h-4 w-4" />
                    {t('pages.aiAgent.grantTitle')}
                </p>
                <p className="text-xs text-muted-foreground">
                    {t('pages.aiAgent.grantDescription')}
                </p>
            </div>
            {grants.map((grant) => {
                const expired = grant.expiresAtUnixMs <= Date.now();
                const state = grant.revokedAtUnixMs != null
                    ? 'revoked'
                    : expired
                        ? 'expired'
                        : grant.remainingUses === 0
                            ? 'exhausted'
                            : 'active';
                const grantScopes = splitBindingFingerprints(grant.resourceScope);
                return (
                    <div key={grant.grantId} className="space-y-2 rounded-md bg-muted/50 p-3">
                        <div className="flex flex-wrap items-start justify-between gap-2">
                            <div>
                                <p className="break-all text-sm font-medium">
                                    {permissionToolLabel(t, grant.toolName)}
                                </p>
                                <p className="break-all text-xs text-muted-foreground">
                                    {grant.providerId} · {grant.capabilityId} · {grant.riskTier}
                                </p>
                            </div>
                            <Badge variant={state === 'active' ? 'default' : 'outline'}>
                                {t(`pages.aiAgent.grantState.${state}`)}
                            </Badge>
                        </div>
                        <div className="space-y-1 text-xs text-muted-foreground">
                            <p>{isReusableWebHost(grant)
                                ? t('pages.aiAgent.webHostReusableUntilExpiry')
                                : t('pages.aiAgent.grantRemainingUses', { count: grant.remainingUses })}</p>
                            <p>{t('pages.aiAgent.grantExpiresAt', {
                                time: new Date(grant.expiresAtUnixMs).toLocaleString(),
                            })}</p>
                            {[...grantScopes.shown, ...distinctOperationScopes(t, grant)].length > 0 && (
                                <p className="break-all">
                                    {[...grantScopes.shown.map((scope) => permissionResourceLabel(t, scope)), ...distinctOperationScopes(t, grant).map((scope) => permissionOperationLabel(t, scope, grant.toolName))].join(' · ')}
                                </p>
                            )}
                            <BindingFingerprintNote fingerprints={grantScopes.fingerprints} grant />
                            {grant.revokedReason && <p className="break-all">{grant.revokedReason}</p>}
                        </div>
                        {canRevoke && state === 'active' && (
                            <Button
                                type="button"
                                size="sm"
                                variant="outline"
                                disabled={revoking !== null}
                                onClick={() => void onRevoke(grant.grantId)}
                            >
                                {revoking === grant.grantId
                                    ? <LoaderCircle className="mr-2 h-4 w-4 animate-spin" />
                                    : <X className="mr-2 h-4 w-4" />}
                                {t('pages.aiAgent.grantRevoke')}
                            </Button>
                        )}
                    </div>
                );
            })}
        </div>
    );
}
