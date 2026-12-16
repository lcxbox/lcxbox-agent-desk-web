import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { BookmarkPlus, CheckCircle2, Loader2, Trash2 } from 'lucide-react';
import type { ApiKeyInput } from '@/services/types';
import { useConfirm } from '@/components/confirm-dialog';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import {
    Dialog,
    DialogContent,
    DialogFooter,
    DialogHeader,
    DialogTitle,
} from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { SelectItem } from '@/components/ui/select';
import { SelectField } from '@/components/ui/select-field';
import { Switch } from '@/components/ui/switch';

export const ACTIVE_GATEWAY_TARGET = '__active__';

export interface GatewayProfileSummary {
    id: string;
    name: string;
    wire_protocol: string;
    model: string;
    base_url: string;
    api_key_set: boolean;
}

export interface CreateProfileSubmission {
    name: string;
    api_key: ApiKeyInput;
    activate: boolean;
}

export function normalizeBaseUrlForCompare(raw: string | null | undefined): string | null {
    if (!raw) return null;
    const trimmed = raw.trim();
    if (!trimmed) return null;
    try {
        const parsed = new URL(trimmed);
        if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
        if (parsed.username || parsed.password || parsed.search || parsed.hash) return null;
        if ((parsed.protocol === 'http:' && parsed.port === '80') || (parsed.protocol === 'https:' && parsed.port === '443')) {
            parsed.port = '';
        }
        parsed.pathname = parsed.pathname.replace(/\/+$/, '') || '';
        return `${parsed.protocol}//${parsed.host.toLowerCase()}${parsed.pathname}`;
    } catch {
        return null;
    }
}

export function endpointMatches(
    aProto: string | null | undefined,
    aUrl: string | null | undefined,
    bProto: string | null | undefined,
    bUrl: string | null | undefined,
): boolean {
    if (!aProto || !bProto || aProto !== bProto) return false;
    const normA = normalizeBaseUrlForCompare(aUrl);
    const normB = normalizeBaseUrlForCompare(bUrl);
    return normA !== null && normA === normB;
}

export function GatewayProfileBar({
    profiles,
    activeProfileId,
    selectedTarget,
    dirty,
    busy,
    draftProtocol,
    draftBaseUrl,
    draftApiKey,
    activeEndpoint,
    canCreate,
    onSelectTarget,
    onCreateProfile,
    onActivateProfile,
    onDeleteProfile,
}: {
    profiles: GatewayProfileSummary[];
    activeProfileId: string | null | undefined;
    selectedTarget: string;
    dirty: boolean;
    busy: boolean;
    draftProtocol: string | null | undefined;
    draftBaseUrl: string | null | undefined;
    draftApiKey?: string;
    activeEndpoint: {
        wire_protocol: string | null | undefined;
        base_url: string | null | undefined;
        api_key_set: boolean;
    };
    canCreate: boolean;
    onSelectTarget: (target: string) => void;
    onCreateProfile: (submission: CreateProfileSubmission) => Promise<void>;
    onActivateProfile: (profileId: string) => Promise<void>;
    onDeleteProfile: (profileId: string) => Promise<void>;
}) {
    const { t } = useTranslation();
    const { confirm, dialog: confirmDialog } = useConfirm();
    const [createOpen, setCreateOpen] = useState(false);
    const [profileName, setProfileName] = useState('');
    const [apiKeyMode, setApiKeyMode] = useState<'set' | 'empty' | 'copy_from_active' | 'copy_from_profile'>('set');
    const [apiKeyValue, setApiKeyValue] = useState('');
    const [sourceProfileId, setSourceProfileId] = useState('');
    const [activateOnCreate, setActivateOnCreate] = useState(false);

    const selectedProfile = profiles.find(p => p.id === selectedTarget) ?? null;
    const canCopyActive = useMemo(
        () => activeEndpoint.api_key_set && endpointMatches(activeEndpoint.wire_protocol, activeEndpoint.base_url, draftProtocol, draftBaseUrl),
        [activeEndpoint, draftProtocol, draftBaseUrl],
    );
    const copyableProfiles = useMemo(
        () => profiles.filter(p => p.api_key_set && endpointMatches(p.wire_protocol, p.base_url, draftProtocol, draftBaseUrl)),
        [profiles, draftProtocol, draftBaseUrl],
    );

    const openCreateDialog = () => {
        setProfileName('');
        const typedKey = draftApiKey?.trim() ?? '';
        if (typedKey) {
            setApiKeyMode('set');
            setApiKeyValue(typedKey);
            setActivateOnCreate(true);
        } else if (selectedProfile?.api_key_set && endpointMatches(selectedProfile.wire_protocol, selectedProfile.base_url, draftProtocol, draftBaseUrl)) {
            setApiKeyMode('copy_from_profile');
            setSourceProfileId(selectedProfile.id);
            setApiKeyValue('');
            setActivateOnCreate(false);
        } else if (canCopyActive) {
            setApiKeyMode('copy_from_active');
            setApiKeyValue('');
            setActivateOnCreate(false);
        } else {
            setApiKeyMode('set');
            setApiKeyValue('');
            setActivateOnCreate(false);
        }
        if (copyableProfiles.length && !sourceProfileId) {
            setSourceProfileId(copyableProfiles[0].id);
        }
        setCreateOpen(true);
    };

    const handleTargetChange = async (next: string) => {
        if (next === selectedTarget) return;
        if (dirty) {
            const ok = await confirm({
                title: t('pages.gatewayProfiles.discardChangesTitle'),
                description: t('pages.gatewayProfiles.discardChangesDescription'),
            });
            if (!ok) return;
        }
        onSelectTarget(next);
    };

    const handleDelete = async () => {
        if (!selectedProfile) return;
        const ok = await confirm({
            title: t('pages.gatewayProfiles.deleteConfirmTitle', { name: selectedProfile.name }),
            description: t('pages.gatewayProfiles.deleteConfirmDescription'),
        });
        if (!ok) return;
        await onDeleteProfile(selectedProfile.id);
    };

    const submitCreate = async () => {
        const trimmedName = profileName.trim();
        if (!trimmedName) return;
        let api_key: ApiKeyInput;
        if (apiKeyMode === 'set') {
            if (!apiKeyValue.trim()) return;
            api_key = { mode: 'set', value: apiKeyValue };
        } else if (apiKeyMode === 'empty') {
            api_key = { mode: 'empty' };
        } else if (apiKeyMode === 'copy_from_active') {
            api_key = { mode: 'copy_from_active' };
        } else {
            if (!sourceProfileId) return;
            api_key = { mode: 'copy_from_profile', profile_id: sourceProfileId };
        }
        await onCreateProfile({
            name: trimmedName,
            api_key,
            activate: apiKeyMode !== 'empty' && activateOnCreate,
        });
        setCreateOpen(false);
    };

    const canSubmitCreate = !!profileName.trim() && (
        (apiKeyMode === 'set' && !!apiKeyValue.trim())
        || apiKeyMode === 'empty'
        || (apiKeyMode === 'copy_from_active' && canCopyActive)
        || (apiKeyMode === 'copy_from_profile' && copyableProfiles.some(p => p.id === sourceProfileId))
    );

    return (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border bg-card p-3">
            {confirmDialog}
            <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2">
                <Label className="text-sm font-medium">{t('pages.gatewayProfiles.selectLabel')}</Label>
                <div className="w-64 max-w-full">
                    <SelectField
                        value={selectedTarget}
                        onValueChange={value => void handleTargetChange(value)}
                        disabled={busy}
                        aria-label={t('pages.gatewayProfiles.selectLabel')}
                    >
                        <SelectItem value={ACTIVE_GATEWAY_TARGET}>
                            {t('pages.gatewayProfiles.activeSlot')}
                            {activeProfileId ? '' : ''}
                        </SelectItem>
                        {profiles.map(profile => (
                            <SelectItem key={profile.id} value={profile.id}>
                                {profile.name} ({profile.model})
                            </SelectItem>
                        ))}
                    </SelectField>
                </div>
                {selectedProfile && selectedProfile.id === activeProfileId && (
                    <Badge variant="default">{t('pages.gatewayProfiles.activeBadge')}</Badge>
                )}
                {selectedProfile && !selectedProfile.api_key_set && (
                    <Badge variant="secondary">{t('pages.gatewayProfiles.missingKeyBadge')}</Badge>
                )}
                {selectedTarget === ACTIVE_GATEWAY_TARGET && !activeEndpoint.api_key_set && (
                    <Badge variant="secondary">{t('pages.gatewayProfiles.missingKeyBadge')}</Badge>
                )}
            </div>
            <div className="flex flex-wrap items-center gap-2">
                {selectedProfile && selectedProfile.id !== activeProfileId && (
                    <Button
                        type="button"
                        variant="default"
                        size="sm"
                        disabled={busy || !selectedProfile.api_key_set || dirty}
                        onClick={() => void onActivateProfile(selectedProfile.id)}
                    >
                        {busy ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <CheckCircle2 className="mr-1.5 h-3.5 w-3.5" />}
                        {t('pages.gatewayProfiles.activateButton')}
                    </Button>
                )}
                <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={busy || !canCreate}
                    onClick={openCreateDialog}
                >
                    <BookmarkPlus className="mr-1.5 h-3.5 w-3.5" />
                    {t('pages.gatewayProfiles.newButton')}
                </Button>
                {selectedProfile && (
                    <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={busy}
                        onClick={() => void handleDelete()}
                    >
                        <Trash2 className="mr-1.5 h-3.5 w-3.5" />
                        {t('pages.gatewayProfiles.deleteButton')}
                    </Button>
                )}
            </div>

            <Dialog open={createOpen} onOpenChange={setCreateOpen}>
                <DialogContent>
                    <DialogHeader>
                        <DialogTitle>{t('pages.gatewayProfiles.dialogTitle')}</DialogTitle>
                    </DialogHeader>
                    <div className="space-y-4 py-2">
                        <div className="space-y-1.5">
                            <Label htmlFor="gateway-profile-name">{t('pages.gatewayProfiles.nameLabel')}</Label>
                            <Input
                                id="gateway-profile-name"
                                value={profileName}
                                placeholder={t('pages.gatewayProfiles.namePlaceholder')}
                                onChange={e => setProfileName(e.target.value)}
                            />
                        </div>
                        <div className="space-y-1.5">
                            <Label>{t('pages.gatewayProfiles.apiKeyModeLabel')}</Label>
                            <SelectField
                                value={apiKeyMode}
                                onValueChange={next => setApiKeyMode(next as typeof apiKeyMode)}
                                aria-label={t('pages.gatewayProfiles.apiKeyModeLabel')}
                            >
                                <SelectItem value="set">{t('pages.gatewayProfiles.apiKeyMode.set')}</SelectItem>
                                <SelectItem value="empty">{t('pages.gatewayProfiles.apiKeyMode.empty')}</SelectItem>
                                {canCopyActive && (
                                    <SelectItem value="copy_from_active">{t('pages.gatewayProfiles.apiKeyMode.copy_from_active')}</SelectItem>
                                )}
                                {copyableProfiles.length > 0 && (
                                    <SelectItem value="copy_from_profile">{t('pages.gatewayProfiles.apiKeyMode.copy_from_profile')}</SelectItem>
                                )}
                            </SelectField>
                        </div>
                        {apiKeyMode === 'set' && (
                            <div className="space-y-1.5">
                                <Label htmlFor="gateway-profile-key">{t('pages.gatewayProfiles.apiKeyValueLabel')}</Label>
                                <Input
                                    id="gateway-profile-key"
                                    type="password"
                                    value={apiKeyValue}
                                    onChange={e => setApiKeyValue(e.target.value)}
                                    autoComplete="off"
                                />
                            </div>
                        )}
                        {apiKeyMode === 'copy_from_profile' && (
                            <div className="space-y-1.5">
                                <Label>{t('pages.gatewayProfiles.sourceProfileLabel')}</Label>
                                <SelectField
                                    value={sourceProfileId}
                                    onValueChange={setSourceProfileId}
                                    aria-label={t('pages.gatewayProfiles.sourceProfileLabel')}
                                >
                                    {copyableProfiles.map(profile => (
                                        <SelectItem key={profile.id} value={profile.id}>
                                            {profile.name}
                                        </SelectItem>
                                    ))}
                                </SelectField>
                            </div>
                        )}
                        {apiKeyMode !== 'empty' && (
                            <div className="flex items-center justify-between gap-2">
                                <Label htmlFor="gateway-profile-activate">{t('pages.gatewayProfiles.activateOnCreate')}</Label>
                                <Switch
                                    id="gateway-profile-activate"
                                    checked={activateOnCreate}
                                    onCheckedChange={setActivateOnCreate}
                                />
                            </div>
                        )}
                    </div>
                    <DialogFooter>
                        <Button type="button" variant="outline" onClick={() => setCreateOpen(false)}>
                            {t('common.cancel')}
                        </Button>
                        <Button type="button" disabled={!canSubmitCreate || busy} onClick={() => void submitCreate()}>
                            {t('pages.system.settings.save')}
                        </Button>
                    </DialogFooter>
                </DialogContent>
            </Dialog>
        </div>
    );
}
