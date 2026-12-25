import { useEffect, useRef, useState } from 'react';
import { useDeviceTarget } from './device-target-context';
import { Link, useLocation } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { ArrowLeft, Check, Copy, Monitor } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card';

const EXTENSION_PATHS = [
    { id: 'windows', label: 'Windows', path: '%LOCALAPPDATA%\\LCXBOX\\AgentDesk\\browser-extension' },
    { id: 'macos', label: 'macOS', path: '~/Library/Application Support/LCXBOX/AgentDesk/browser-extension' },
    { id: 'linux', label: 'Linux', path: '~/.local/share/lcxbox-agent-desk/browser-extension' },
] as const;

async function copyText(text: string): Promise<boolean> {
    if (navigator.clipboard?.writeText) {
        try {
            await navigator.clipboard.writeText(text);
            return true;
        } catch {
            // Fall through to legacy selection copy for non-HTTPS origins.
        }
    }
    try {
        const textarea = document.createElement('textarea');
        textarea.value = text;
        textarea.setAttribute('readonly', '');
        textarea.style.position = 'fixed';
        textarea.style.opacity = '0';
        document.body.appendChild(textarea);
        textarea.select();
        const copied = typeof document.execCommand === 'function' && document.execCommand('copy');
        document.body.removeChild(textarea);
        return copied;
    } catch {
        return false;
    }
}

export default function BrowserSetupPage() {
    const target = useDeviceTarget();
    const { t } = useTranslation();
    const location = useLocation();
    const origin = location.state?.returnTo;
    const [copiedId, setCopiedId] = useState<string | null>(null);
    const [copyFailedId, setCopyFailedId] = useState<string | null>(null);
    const resetTimerRef = useRef<number | null>(null);

    useEffect(() => () => {
        if (resetTimerRef.current !== null) {
            window.clearTimeout(resetTimerRef.current);
        }
    }, []);

    const handleCopy = async (id: string, value: string) => {
        if (resetTimerRef.current !== null) {
            window.clearTimeout(resetTimerRef.current);
            resetTimerRef.current = null;
        }
        const ok = await copyText(value);
        if (ok) {
            setCopyFailedId(null);
            setCopiedId(id);
            resetTimerRef.current = window.setTimeout(() => {
                setCopiedId(null);
                resetTimerRef.current = null;
            }, 2000);
        } else {
            setCopiedId(null);
            setCopyFailedId(id);
        }
    };

    const agentPath = (() => {
        if (typeof origin !== 'string') return target.path('agent');
        const resolved = new URL(origin, window.location.origin);
        const sameScope = resolved.searchParams.get('org_id') === (target.orgId == null ? null : String(target.orgId));
        return resolved.origin === window.location.origin && sameScope
            && [target.path('agent'), target.path('control')].some(path => path.split('?')[0] === resolved.pathname)
            ? origin : target.path('agent');
    })();

    return (
        <div className="h-full overflow-y-auto p-4 sm:p-6">
            <main className="mx-auto max-w-3xl space-y-6 pb-8">
                <Button asChild variant="ghost"><Link to={agentPath}>
                    <ArrowLeft className="mr-2 h-4 w-4" />{t('pages.aiAgent.browserSetup.back')}
                </Link></Button>
                <header className="space-y-2">
                    <h1 className="text-2xl font-semibold">{t('pages.aiAgent.browserSetup.title')}</h1>
                    <p className="text-muted-foreground">{t('pages.aiAgent.browserSetup.intro')}</p>
                </header>
                <div className="space-y-3 rounded-lg border bg-muted/40 p-4">
                    <p className="text-sm">{t('pages.aiAgent.browserSetup.device')}</p>
                    <p className="text-sm text-muted-foreground">{t('pages.aiAgent.browserTakeoverBusy')}</p>
                    <Button asChild variant="outline"><Link to={target.path('control')}>
                        <Monitor className="mr-2 h-4 w-4" />{t('pages.aiAgent.browserTakeoverAction')}
                    </Link></Button>
                </div>
                <ol className="space-y-4">
                    {(['install', 'permission', 'finish'] as const).map((step, index) => (
                        <li key={step}>
                            <Card>
                                <CardHeader><CardTitle className="text-base">
                                    {index + 1}. {t(`pages.aiAgent.browserSetup.${step}Title`)}
                                </CardTitle></CardHeader>
                                <CardContent className="space-y-3 text-sm leading-relaxed">
                                    <p>{t(`pages.aiAgent.browserSetup.${step}Body`)}</p>
                                    {step === 'install' && (
                                        <div className="space-y-2 rounded-md border bg-muted/30 p-3">
                                            <div className="text-xs font-medium text-muted-foreground">
                                                {t('pages.aiAgent.browserSetup.pathHeading')}
                                            </div>
                                            <dl className="space-y-2">
                                                {EXTENSION_PATHS.map((item) => {
                                                    const isCopied = copiedId === item.id;
                                                    const isFailed = copyFailedId === item.id;
                                                    return (
                                                        <div key={item.id} className="space-y-1">
                                                            <div className="flex items-center justify-between gap-2">
                                                                <dt className="w-16 shrink-0 text-xs font-medium text-muted-foreground">
                                                                    {item.label}
                                                                </dt>
                                                                <dd className="min-w-0 flex-1">
                                                                    <code className="block overflow-x-auto rounded bg-background px-2 py-1 font-mono text-xs">
                                                                        {item.path}
                                                                    </code>
                                                                </dd>
                                                                <Button
                                                                    type="button"
                                                                    variant="outline"
                                                                    size="sm"
                                                                    className="shrink-0"
                                                                    aria-label={`${t('pages.aiAgent.browserSetup.copyPath')} ${item.label}`}
                                                                    onClick={() => void handleCopy(item.id, item.path)}
                                                                >
                                                                    {isCopied
                                                                        ? <Check className="mr-1 h-3.5 w-3.5" />
                                                                        : <Copy className="mr-1 h-3.5 w-3.5" />}
                                                                    {isCopied
                                                                        ? t('pages.aiAgent.browserSetup.copiedPath')
                                                                        : t('pages.aiAgent.browserSetup.copyPath')}
                                                                </Button>
                                                            </div>
                                                            {isFailed && (
                                                                <p role="alert" className="text-xs text-destructive">
                                                                    {t('pages.aiAgent.browserSetup.copyFailed')}
                                                                </p>
                                                            )}
                                                        </div>
                                                    );
                                                })}
                                            </dl>
                                        </div>
                                    )}
                                    <p className="text-muted-foreground">{t(`pages.aiAgent.browserSetup.${step}Check`)}</p>
                                </CardContent>
                            </Card>
                        </li>
                    ))}
                </ol>
                <section className="space-y-2 rounded-lg border p-4">
                    <h2 className="font-semibold">{t('pages.aiAgent.browserSetup.troubleTitle')}</h2>
                    <p className="text-sm leading-relaxed text-muted-foreground">{t('pages.aiAgent.browserSetup.troubleBody')}</p>
                </section>
                <Button asChild><Link to={agentPath}>{t('pages.aiAgent.browserSetup.back')}</Link></Button>
            </main>
        </div>
    );
}
