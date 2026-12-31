import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { SelectItem } from '@/components/ui/select';
import { SelectField } from '@/components/ui/select-field';
import { Switch } from '@/components/ui/switch';
import { useSettingsDraft, useSettingsSaved } from '../flags/settings-drafts';

const MIN_TIMEOUT_MS = 1_000;
const MAX_TIMEOUT_MS = 120_000;
const DEFAULT_PROTOCOL: SpeechWireProtocol = 'deepseek_speech_v1';

export type SpeechWireProtocol = 'deepseek_speech_v1' | 'openai_compatible_v1';
export type SpeechAudioFormat = 'pcm' | 'wav' | 'mp3' | 'opus';
export type SpeechBillingUnit = 'seconds' | 'chars' | 'tokens';

export interface SpeechGatewayPublicView {
    enabled: boolean;
    asr_enabled: boolean;
    tts_enabled: boolean;
    asr_available: boolean;
    tts_available: boolean;
    unavailable_reason?: string | null;
    speech_wire_protocol?: string | null;
    base_url?: string | null;
    api_key_set: boolean;
    voice?: string | null;
    asr_model?: string | null;
    tts_model?: string | null;
    audio_format?: string | null;
    billing_unit?: string | null;
    request_timeout_ms: number;
    connection_revision: string;
    configuration_revision: string;
}

export interface SpeechGatewayUpdatePayload {
    expected_connection_revision: string;
    expected_configuration_revision: string;
    enabled?: boolean | null;
    asr_enabled?: boolean | null;
    tts_enabled?: boolean | null;
    speech_wire_protocol?: string | null;
    base_url?: string | null;
    api_key?: string | null;
    voice?: string | null;
    asr_model?: string | null;
    tts_model?: string | null;
    audio_format?: string | null;
    billing_unit?: string | null;
    request_timeout_ms?: number | null;
}

export interface SpeechGatewaySettingsApi {
    load(): Promise<SpeechGatewayPublicView>;
    save(update: SpeechGatewayUpdatePayload): Promise<SpeechGatewayPublicView>;
}

type KeyMode = 'keep' | 'replace' | 'clear';

export function SpeechGatewayForm({ api }: { api: SpeechGatewaySettingsApi }) {
    const settingsSaved = useSettingsSaved();
    const { t } = useTranslation();
    const [config, setConfig] = useState<SpeechGatewayPublicView | null>(null);
    const [enabled, setEnabled] = useState(false);
    const [asrEnabled, setAsrEnabled] = useState(false);
    const [ttsEnabled, setTtsEnabled] = useState(false);
    const [protocol, setProtocol] = useState<string>(DEFAULT_PROTOCOL);
    const [baseUrl, setBaseUrl] = useState('');
    const [voice, setVoice] = useState('');
    const [asrModel, setAsrModel] = useState('');
    const [ttsModel, setTtsModel] = useState('');
    const [audioFormat, setAudioFormat] = useState<string>('pcm');
    const [billingUnit, setBillingUnit] = useState<string>('chars');
    const [timeoutMs, setTimeoutMs] = useState('30000');
    const [keyMode, setKeyMode] = useState<KeyMode>('keep');
    const [apiKey, setApiKey] = useState('');
    const [busy, setBusy] = useState(false);
    const [status, setStatus] = useState('');

    const epoch = useRef(0);
    const pending = useRef(false);

    const trimmedTimeout = timeoutMs.trim();
    const parsedTimeout = /^\d+$/.test(trimmedTimeout) ? Number(trimmedTimeout) : Number.NaN;
    const timeoutInvalid = !Number.isInteger(parsedTimeout) || parsedTimeout < MIN_TIMEOUT_MS || parsedTimeout > MAX_TIMEOUT_MS;
    const keyInvalid = keyMode === 'replace' && !apiKey.trim();

    const isOpenAiCompat = protocol === 'openai_compatible_v1';
    const dirty = Boolean(
        config && (
            enabled !== config.enabled
            || asrEnabled !== config.asr_enabled
            || ttsEnabled !== config.tts_enabled
            || protocol !== (config.speech_wire_protocol ?? DEFAULT_PROTOCOL)
            || baseUrl !== (config.base_url ?? '')
            || voice !== (config.voice ?? '')
            || asrModel !== (config.asr_model ?? '')
            || ttsModel !== (config.tts_model ?? '')
            || audioFormat !== (config.audio_format ?? 'pcm')
            || billingUnit !== (config.billing_unit ?? 'chars')
            || timeoutMs !== String(config.request_timeout_ms)
            || keyMode !== 'keep'
        ),
    );
    useSettingsDraft(dirty);

    const apply = (value: SpeechGatewayPublicView) => {
        setConfig(value);
        setEnabled(value.enabled);
        setAsrEnabled(value.asr_enabled);
        setTtsEnabled(value.tts_enabled);
        setProtocol(value.speech_wire_protocol ?? DEFAULT_PROTOCOL);
        setBaseUrl(value.base_url ?? '');
        setVoice(value.voice ?? '');
        setAsrModel(value.asr_model ?? '');
        setTtsModel(value.tts_model ?? '');
        setAudioFormat(value.audio_format ?? 'pcm');
        setBillingUnit(value.billing_unit ?? 'chars');
        setTimeoutMs(String(value.request_timeout_ms));
        setKeyMode('keep');
        setApiKey('');
    };

    const load = useCallback(async () => {
        const version = ++epoch.current;
        pending.current = true;
        setBusy(true);
        setStatus('');
        setConfig(null);
        setApiKey('');
        try {
            const value = await api.load();
            if (version === epoch.current) apply(value);
        } catch {
            if (version === epoch.current) setStatus('loadFailed');
        } finally {
            if (version === epoch.current) {
                pending.current = false;
                setBusy(false);
            }
        }
    }, [api]);

    useEffect(() => {
        void load();
        return () => {
            ++epoch.current;
            pending.current = false;
        };
    }, [load]);

    const save = async () => {
        if (!config || pending.current || timeoutInvalid || keyInvalid) return;
        pending.current = true;
        setBusy(true);
        setStatus('');
        const version = epoch.current;
        const payload: SpeechGatewayUpdatePayload = {
            expected_connection_revision: config.connection_revision,
            expected_configuration_revision: config.configuration_revision,
            enabled,
            asr_enabled: asrEnabled,
            tts_enabled: ttsEnabled,
            speech_wire_protocol: protocol,
            base_url: baseUrl.trim(),
            voice: voice.trim(),
            request_timeout_ms: parsedTimeout,
            api_key: keyMode === 'clear' ? '' : keyMode === 'replace' ? apiKey.trim() : null,
            ...(isOpenAiCompat
                ? {
                    asr_model: asrModel.trim() || null,
                    tts_model: ttsModel.trim() || null,
                    audio_format: audioFormat || null,
                    billing_unit: billingUnit || null,
                }
                : {}),
        };
        try {
            const updated = await api.save(payload);
            if (version === epoch.current) {
                apply(updated);
                setStatus('saved');
                settingsSaved?.();
            }
        } catch {
            if (version === epoch.current) {
                setStatus('saveFailed');
                // An uncertain save must be reloaded before another mutation.
                setConfig(null);
                setApiKey('');
            }
        } finally {
            if (version === epoch.current) {
                pending.current = false;
                setBusy(false);
            }
        }
    };

    return (
        <div className="p-4 max-w-3xl space-y-4">
            <Card>
                <CardHeader>
                    <CardTitle>{t('pages.speechGateway.title')}</CardTitle>
                    <CardDescription>{t('pages.speechGateway.description')}</CardDescription>
                </CardHeader>
                <CardContent className="space-y-4">
                    <Button variant="outline" disabled={busy} onClick={() => void load()}>
                        {t('pages.speechGateway.reload')}
                    </Button>
                    {config && (
                        <>
                            <div className="grid gap-3 sm:grid-cols-3">
                                <label className="flex items-center justify-between gap-2 rounded-md border p-3 text-sm">
                                    <span>{t('pages.speechGateway.enabled')}</span>
                                    <Switch checked={enabled} disabled={busy} onCheckedChange={setEnabled} />
                                </label>
                                <label className="flex items-center justify-between gap-2 rounded-md border p-3 text-sm">
                                    <span>{t('pages.speechGateway.asrEnabled')}</span>
                                    <Switch checked={asrEnabled} disabled={busy} onCheckedChange={setAsrEnabled} />
                                </label>
                                <label className="flex items-center justify-between gap-2 rounded-md border p-3 text-sm">
                                    <span>{t('pages.speechGateway.ttsEnabled')}</span>
                                    <Switch checked={ttsEnabled} disabled={busy} onCheckedChange={setTtsEnabled} />
                                </label>
                            </div>

                            <label className="block space-y-2 text-sm">
                                <span>{t('pages.speechGateway.protocol')}</span>
                                <SelectField value={protocol} disabled={busy} onValueChange={setProtocol}>
                                    <SelectItem value="deepseek_speech_v1">deepseek_speech_v1</SelectItem>
                                    <SelectItem value="openai_compatible_v1">openai_compatible_v1</SelectItem>
                                </SelectField>
                            </label>

                            {isOpenAiCompat && (
                                <div className="grid gap-4 rounded-md border p-3 sm:grid-cols-2">
                                    <label className="block space-y-2 text-sm">
                                        <span>{t('pages.speechGateway.asrModel')}</span>
                                        <Input
                                            value={asrModel}
                                            disabled={busy}
                                            maxLength={128}
                                            placeholder="whisper-1"
                                            onChange={(event) => setAsrModel(event.target.value)}
                                        />
                                    </label>
                                    <label className="block space-y-2 text-sm">
                                        <span>{t('pages.speechGateway.ttsModel')}</span>
                                        <Input
                                            value={ttsModel}
                                            disabled={busy}
                                            maxLength={128}
                                            placeholder="gpt-4o-mini-tts"
                                            onChange={(event) => setTtsModel(event.target.value)}
                                        />
                                    </label>
                                    <label className="block space-y-2 text-sm">
                                        <span>{t('pages.speechGateway.audioFormat')}</span>
                                        <SelectField value={audioFormat} disabled={busy} onValueChange={setAudioFormat}>
                                            <SelectItem value="pcm">pcm</SelectItem>
                                            <SelectItem value="wav">wav</SelectItem>
                                            <SelectItem value="mp3">mp3</SelectItem>
                                            <SelectItem value="opus">opus</SelectItem>
                                        </SelectField>
                                    </label>
                                    <label className="block space-y-2 text-sm">
                                        <span>{t('pages.speechGateway.billingUnit')}</span>
                                        <SelectField value={billingUnit} disabled={busy} onValueChange={setBillingUnit}>
                                            <SelectItem value="seconds">{t('pages.speechGateway.billingUnit.seconds')}</SelectItem>
                                            <SelectItem value="chars">{t('pages.speechGateway.billingUnit.chars')}</SelectItem>
                                            <SelectItem value="tokens">{t('pages.speechGateway.billingUnit.tokens')}</SelectItem>
                                        </SelectField>
                                    </label>
                                </div>
                            )}

                            <label className="block space-y-2 text-sm">
                                <span>{t('pages.speechGateway.baseUrl')}</span>
                                <Input
                                    value={baseUrl}
                                    disabled={busy}
                                    placeholder="https://speech.example.com"
                                    onChange={(event) => setBaseUrl(event.target.value)}
                                />
                            </label>

                            <div className="grid gap-4 sm:grid-cols-2">
                                <label className="block space-y-2 text-sm">
                                    <span>{t('pages.speechGateway.voice')}</span>
                                    <Input
                                        value={voice}
                                        disabled={busy}
                                        maxLength={128}
                                        onChange={(event) => setVoice(event.target.value)}
                                    />
                                </label>
                                <label className="block space-y-2 text-sm">
                                    <span>{t('pages.speechGateway.timeoutMs')}</span>
                                    <Input
                                        type="number"
                                        min={MIN_TIMEOUT_MS}
                                        max={MAX_TIMEOUT_MS}
                                        value={timeoutMs}
                                        disabled={busy}
                                        onChange={(event) => setTimeoutMs(event.target.value)}
                                    />
                                </label>
                            </div>

                            <label className="block space-y-2 text-sm">
                                <span>{t('pages.speechGateway.keyAction')}</span>
                                <SelectField
                                    value={keyMode}
                                    disabled={busy}
                                    onValueChange={(next) => {
                                        setKeyMode(next as KeyMode);
                                        setApiKey('');
                                    }}
                                >
                                    <SelectItem value="keep">{t('pages.speechGateway.keepKey')}</SelectItem>
                                    <SelectItem value="replace">{t('pages.speechGateway.replaceKey')}</SelectItem>
                                    <SelectItem value="clear">{t('pages.speechGateway.clearKey')}</SelectItem>
                                </SelectField>
                            </label>

                            {keyMode === 'replace' && (
                                <label className="block space-y-2 text-sm">
                                    <span>{t('pages.speechGateway.apiKey')}</span>
                                    <Input
                                        type="password"
                                        autoComplete="new-password"
                                        maxLength={4096}
                                        value={apiKey}
                                        disabled={busy}
                                        onChange={(event) => setApiKey(event.target.value)}
                                    />
                                </label>
                            )}

                            <p className="text-sm text-muted-foreground">
                                {config.api_key_set
                                    ? t('pages.speechGateway.keySet')
                                    : t('pages.speechGateway.keyMissing')}
                            </p>

                            <p className="text-sm text-muted-foreground">
                                {t('pages.speechGateway.availability', {
                                    asr: t(config.asr_available ? 'pages.speechGateway.ready' : 'pages.speechGateway.unavailable'),
                                    tts: t(config.tts_available ? 'pages.speechGateway.ready' : 'pages.speechGateway.unavailable'),
                                })}
                                {config.unavailable_reason ? ` (${config.unavailable_reason})` : ''}
                            </p>

                            <div className="flex gap-2">
                                <Button disabled={busy || timeoutInvalid || keyInvalid} onClick={() => void save()}>
                                    {t('pages.speechGateway.save')}
                                </Button>
                            </div>
                        </>
                    )}
                    <div role="status" aria-live="polite" className="text-sm">
                        {busy && <p>{t('pages.speechGateway.busy')}</p>}
                        {status && <p>{t(`pages.speechGateway.${status}`)}</p>}
                    </div>
                </CardContent>
            </Card>
        </div>
    );
}
