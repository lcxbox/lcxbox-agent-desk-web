import { useEffect, useRef, useState, useSyncExternalStore } from 'react'
import { createRoot } from 'react-dom/client'
import i18n from 'i18next'
import { initReactI18next, useTranslation } from 'react-i18next'
import { Activity, ArrowUp, AudioLines, Check, ExternalLink, Mic, Monitor, MonitorUp, ScanEye, Square, Volume2 } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import zh from '@/locales/zh-CN/desktopPoc'
import en from '@/locales/en-US/desktopPoc'
import { DesktopSession } from './session'

const language = new URLSearchParams(location.search).get('lang') === 'en' ? 'en' : 'zh'
const manager = import.meta.env.BASE_URL === '/console/'
const example = location.hash === '#sample'

function useCopy() {
    const { t } = useTranslation()
    return (key: string, fields?: Record<string, number>) => t('desktopPoc.' + key, fields)
}

function Sample() {
    const label = useCopy()
    const [revision, change] = useState(0)
    return <main className="grid min-h-screen place-content-center bg-secondary p-6">
        <section className="w-[min(85vw,32rem)] rounded-2xl border bg-card p-8 shadow-sm">
            <div className="flex items-center justify-between">
                <h1 className="text-xl font-semibold">{label('testTitle')}</h1>
                <span className="flex items-center gap-2 text-sm text-primary">
                    {revision % 2 === 0 ? <Activity size={18}/> : <Check size={18}/>}
                    {label(revision % 2 === 0 ? 'testState' : 'testDone')}
                </span>
            </div>
            <div className="mb-8 mt-10 text-muted-foreground">{label('testCode')}
                <div className="mt-2 text-6xl font-semibold tabular-nums tracking-widest text-foreground">
                    {String((3759 + revision * 5131) % 10000).padStart(4, '0')}
                </div>
            </div>
            <Button onClick={() => change(n => n + 1)}>{label('testChange')}</Button>
        </section>
    </main>
}

function Page() {
    const label = useCopy()
    const [session] = useState(() => new DesktopSession())
    const state = useSyncExternalStore(session.subscribe, session.snapshot)
    const video = useRef<HTMLVideoElement>(null)
    const [code, setCode] = useState('')
    const ready = state.status === 'connected'
    const canAsk = state.sharing && !!state.draft.trim()
    const listening = state.mic !== 'off'
    const handsFree = state.watching && listening && state.mic !== 'review' && state.left > 0

    useEffect(() => {
        const leave = () => session.disconnect()
        session.connect(video.current!, '', language)
        window.addEventListener('pagehide', leave)
        return () => { window.removeEventListener('pagehide', leave); leave() }
    }, [session])

    return <div className="min-h-screen bg-muted/50 text-foreground">
        <header className="border-b bg-card">
            <div className="mx-auto flex max-w-7xl flex-wrap items-center gap-3 px-5 py-4">
                <span className="rounded-xl bg-primary p-2 text-primary-foreground"><ScanEye size={21}/></span>
                <h1 className="font-semibold">{label('title')}</h1>
                <span className="text-sm text-muted-foreground">{manager ? 'Manager' : 'OSS'} · {label('lab')}</span>
                <div className="ml-auto flex items-center gap-4 text-sm">
                    <strong className={state.live ? 'text-primary' : 'text-muted-foreground'}>
                        {label(ready ? state.live ? 'live' : 'mock' : state.status)}
                    </strong>
                    <a href={language === 'zh' ? '?lang=en' : '?lang=zh'}>{language === 'zh' ? 'EN' : '中文'}</a>
                </div>
            </div>
        </header>
        <main className="mx-auto max-w-7xl p-5 md:py-9">
            {!ready && state.status !== 'connecting' && <form className="mb-5 flex gap-3" onSubmit={event => {
                event.preventDefault()
                session.connect(video.current!, code, language)
                setCode('')
            }}>
                {state.status === 'denied' && <Input className="max-w-xs" type="password" autoComplete="off"
                    aria-label={label('code')} placeholder={label('code')} value={code} onChange={e => setCode(e.target.value)}/>}
                <Button type="submit">{label(state.status === 'denied' ? 'enter' : 'reconnect')}</Button>
            </form>}
            <div className="grid gap-5 lg:grid-cols-[minmax(0,1.6fr)_minmax(22rem,1fr)]">
                <div className="space-y-4">
                    <section className="overflow-hidden rounded-2xl border bg-card shadow-sm">
                        <div className="flex items-center justify-between gap-2 px-5 py-4">
                            <h2 className="flex items-center gap-2 text-sm font-semibold"><Monitor size={17}/>{label('preview')}</h2>
                            <span className="text-xs text-muted-foreground">{state.sharing && label(state.count ? 'sharing' : 'source')}</span>
                            {state.sharing && <Button variant="destructive" size="sm" onClick={() => session.end()}>
                                <Square/>{label('end')}</Button>}
                        </div>
                        <div className="relative mx-3 flex aspect-video min-h-60 items-center justify-center overflow-hidden rounded-xl bg-secondary">
                            <video ref={video} playsInline muted className={state.sharing ? 'h-full w-full bg-foreground object-contain' : 'absolute invisible'}/>
                            {!state.sharing && <div className="flex flex-col items-center gap-4 px-6 text-center">
                                <MonitorUp className="text-primary" size={42} strokeWidth={1.45}/>
                                <h2 className="text-xl font-semibold">{label('start')}</h2>
                                <p className="text-sm text-muted-foreground">{label('local')}</p>
                                <Button disabled={!ready || state.pending} onClick={() => void session.share()}>
                                    {label(state.pending ? 'selecting' : 'choose')}
                                </Button>
                                <a className="flex items-center gap-1 text-sm text-primary" href="#sample" target="_blank" rel="noopener">
                                    {label('openExample')}<ExternalLink size={14}/>
                                </a>
                            </div>}
                        </div>
                        <div className="flex min-h-14 flex-wrap items-center gap-3 px-5 py-3 text-sm">
                            <span className="text-muted-foreground">{label('count', {count: state.count})}</span>
                            {state.watching && <span className="text-primary">{label('watching', {seconds: state.seconds, left: state.left})}</span>}
                            {(state.watching || state.busy) && <Button className="ml-auto" variant="outline" size="sm"
                                onClick={() => session.stopTask()}>{label('stop')}</Button>}
                        </div>
                    </section>
                    <div className="space-y-1 px-2 text-sm leading-relaxed text-muted-foreground">
                        <p>{label('secure')}</p><p>{label('scope')}</p>
                        {ready && <p className="font-medium text-foreground">{label(state.live ? 'liveNotice' : 'demoNotice')}</p>}
                    </div>
                </div>
                <section className="flex min-h-96 flex-col rounded-2xl border bg-card shadow-sm">
                    <div className="flex items-center justify-between border-b p-5">
                        <h2 className="font-semibold">{label('responses')}</h2>
                        <label className="flex items-center gap-2 text-sm"><Volume2 size={16}/>{label('tts')}
                            <Switch aria-label={label('tts')} checked={state.tts} disabled={!ready}
                                onCheckedChange={value => void session.toggleAudio(value)}/>
                        </label>
                    </div>
                    <div className="max-h-[45vh] flex-1 space-y-4 overflow-auto p-5" aria-live="polite">
                        {state.busy && <div className="space-y-1 text-sm">
                            <p className="break-words text-primary">{state.question}</p>
                            <p className="animate-pulse text-muted-foreground">{label('busy')}</p>
                        </div>}
                        {!state.history.length && !state.busy && <div className="space-y-3">
                            <p className="pb-1 text-sm text-muted-foreground">{label('empty')}</p>
                            {['preset','change'].map(key => <Button key={key} variant="outline"
                                className="h-auto w-full justify-start whitespace-normal py-3 text-left"
                                onClick={() => session.setDraft(label(key))}>{label(key)}</Button>)}
                        </div>}
                        {state.history.map(item => <article key={item.index} className="space-y-2 border-b pb-4 last:border-none">
                            <div className="flex justify-between text-xs text-muted-foreground">
                                <span>{label('record',{index:item.index})}</span><time>{new Date(item.time).toLocaleTimeString()}</time>
                            </div>
                            <p className="break-words text-sm text-primary">{item.question}</p>
                            <p className="whitespace-pre-wrap break-words text-sm leading-6">{item.text}</p>
                        </article>)}
                    </div>
                    <div className="space-y-3 border-t p-4">
                        {state.error && <p className="text-sm text-destructive" role="alert">{label(state.error)}</p>}
                        <p role="status" className={handsFree ? 'text-sm font-medium text-primary' : 'text-sm text-muted-foreground'}>
                            {label(handsFree ? 'handsFree' : 'voiceHint')}
                        </p>
                        {state.queued && <p className="break-words text-sm">{state.queued}</p>}
                        {state.playing && <Button size="sm" variant="outline" onClick={() => session.interrupt()}><AudioLines/>{label('mute')}</Button>}
                        <Textarea value={state.draft} maxLength={1800} aria-label={label('promptLabel')} placeholder={label('prompt')}
                            onChange={e => session.setDraft(e.target.value)}
                            onKeyDown={event => {
                                if (!event.nativeEvent.isComposing && event.key === 'Enter' && !event.shiftKey && canAsk) {
                                    event.preventDefault()
                                    session.start(state.draft, false)
                                }
                            }}/>
                        <div className="flex flex-wrap items-center gap-2">
                            <Button variant={listening ? 'secondary' : 'outline'} size="sm" aria-pressed={listening}
                                disabled={!ready || (!listening && !!state.draft)} title={label(listening ? 'disable' : 'off')}
                                onClick={() => session.toggleMic()}><Mic/>{label(state.mic)}</Button>
                            {state.draft && <Button variant="ghost" size="sm" onClick={() => session.clearDraft()}>{label('discard')}</Button>}
                            <Button className="ml-auto" variant="outline" size="sm" disabled={!state.sharing || (state.watching && !canAsk)}
                                onClick={() => session.start(state.draft.trim() || label('preset'), true)}><Activity/>{label('watch')}</Button>
                            <Button disabled={!canAsk} size="sm" onClick={() => session.start(state.draft, false)}>{label('ask')}<ArrowUp/></Button>
                        </div>
                    </div>
                </section>
            </div>
        </main>
    </div>
}

void i18n.use(initReactI18next).init({
    lng: language, resources: { zh: {translation: zh}, en: {translation: en} },
    interpolation: { escapeValue: false }, keySeparator: false,
}).then(() => {
    document.documentElement.lang = language
    document.title = String(i18n.t(example ? 'desktopPoc.testTitle' : 'desktopPoc.title'))
    createRoot(document.getElementById('root')!).render(example ? <Sample/> : <Page/>)
})
