import { Speaker, capture, changed, checkSurface, stopTracks } from './media'

type Listening = 'off' | 'loading' | 'listening' | 'speaking' | 'transcribing' | 'queued' | 'review' | 'paused'
type Problem = 'microphone' | 'tooLong' | 'shareError' | 'surface' | 'visionError' | 'audioError' | 'asrError' | 'frameError'
type Entry = { question: string, text: string, time: number, index: number }

const initial = {
    status: 'connecting' as 'connecting' | 'denied' | 'connected' | 'offline',
    live: false, sharing: false, pending: false, watching: false, left: 0, seconds: 0,
    mic: 'off' as Listening, tts: false, playing: false, busy: false, count: 0,
    draft: '', question: '', queued: '', error: '' as '' | Problem, history: [] as Entry[],
}

function isEcho(text: string, playback: string) {
    const normalize = (value: string) => value.toLowerCase().replace(/[^\p{L}\p{N}]/gu, '')
    const words = normalize(text)
    return words.length >= 4 && normalize(playback).includes(words)
}

export class DesktopSession {
    private state = initial
    private listeners = new Set<() => void>()
    private ws?: WebSocket
    private stream?: MediaStream
    private player = new Speaker()
    private mic?: AbortController
    private seq = 0
    private task = 0
    private turn = 0
    private speech = 0
    private recording = 0
    private echo = ''
    private expires = 0
    private selection = 0
    private timer?: number
    private video?: HTMLVideoElement
    private last?: Uint8ClampedArray
    private lastTime = 0

    subscribe = (listener: () => void) => {
        this.listeners.add(listener)
        return () => { this.listeners.delete(listener) }
    }
    snapshot = () => this.state
    private update(change: Partial<typeof initial>) {
        this.state = { ...this.state, ...change }
        this.listeners.forEach(listener => listener())
    }

    connect(video: HTMLVideoElement, code: string, language: 'zh' | 'en') {
        this.video = video
        this.ws?.close()
        this.update({ status: 'connecting' })
        const socket = new WebSocket('ws://' + location.host + import.meta.env.BASE_URL + 'session')
        this.ws = socket
        socket.binaryType = 'arraybuffer'
        socket.onopen = () => {
            socket.send(JSON.stringify({ code, language }))
            socket.onopen = null
        }
        socket.onclose = () => {
            if (this.ws !== socket) return
            this.ws = undefined
            this.end()
            if (this.state.status !== 'denied') this.update({ status: 'offline' })
        }
        socket.onmessage = event => {
            if (socket !== this.ws) return
            if (event.data instanceof ArrayBuffer) {
                if (this.speech && new DataView(event.data).getUint32(0) === this.speech) {
                    try { this.player.play(event.data) } catch { this.audioFailed() }
                }
                return
            }
            const { type, id, text, live, left } = JSON.parse(event.data)
            if (type === 'denied') this.update({ status: 'denied' })
            if (type === 'ready') this.update({ status: 'connected', live })
            if (type === 'draft' && this.recording && id === this.recording) {
                this.recording = 0
                if (!text?.trim()) return this.micFailed('asrError')
                if (this.echo && isEcho(text, this.echo)) {
                    this.update({ mic: 'paused' })
                    return this.resumeMic()
                }
                if (!this.state.watching || !this.state.left) return this.update({ draft: text, mic: 'review' })
                this.update({ queued: text.trim(), mic: 'queued' })
                return this.watchStep()
            }
            if (type === 'audioEnd' && this.speech && id === this.speech) {
                if (text === null) return this.audioFailed()
                this.player.drain(() => this.audioDone(id))
            }
            if (id !== this.turn) return
            if (type === 'limit') return this.stopTask()
            if (type === 'accepted') this.update({ left })
            if (type === 'answer') {
                if (!text) {
                    this.stopTask()
                    this.update({ error: 'visionError' })
                    return
                }
                const entry = { question: this.state.question, text, time: Date.now(), index: this.state.count }
                this.update({ busy: false, history: [entry, ...this.state.history].slice(0, 10) })
                if (!this.state.left) this.stopTimer()
                if (this.state.queued) return this.watchStep()
                if (this.state.tts && !['speaking', 'transcribing', 'review'].includes(this.state.mic)) {
                    this.speech = id
                    this.update({ playing: true })
                    if (this.state.live) this.send({ type: 'speak', id })
                    else this.player.preview(text, language, () => this.audioDone(id), () => this.audioFailed())
                } else this.resumeMic()
            }
        }
    }

    private send(value: object) {
        if (this.ws?.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(value))
    }

    async share() {
        if (!this.video || this.stream || this.state.pending) return
        const selection = ++this.selection
        this.update({ pending: true, error: '' })
        try {
            const options = { video: true, audio: false, monitorTypeSurfaces: 'exclude',
                surfaceSwitching: 'exclude', selfBrowserSurface: 'exclude' } as DisplayMediaStreamOptions
            const stream = await navigator.mediaDevices.getDisplayMedia(options)
            if (selection !== this.selection) return stopTracks(stream)
            const track = checkSurface(stream)
            if (!track) return this.update({ error: 'surface' })
            this.stream = stream
            track.onended = () => this.end()
            track.onmute = () => this.end()
            stream.onaddtrack = () => this.end()
            this.video.srcObject = stream
            await this.video.play()
            if (selection === this.selection) this.update({ sharing: true })
        } catch {
            if (selection !== this.selection) return
            this.end()
            this.update({ error: 'shareError' })
        } finally {
            if (selection === this.selection) this.update({ pending: false })
        }
    }

    start(question: string, watch: boolean) {
        if (!this.state.sharing || !question.trim()) return
        this.pauseMic()
        this.stopTimer()
        this.send({ type: 'stop' })
        this.player.stop()
        this.speech = 0
        this.task = ++this.seq
        this.update({ watching: watch, playing: false, question: question.trim(), seconds: watch ? 120 : 0,
            draft: '', error: '', left: watch ? 10 : 0 })
        this.frame(watch ? 'watch' : 'ask')
        this.resumeMic()
        if (!watch || !this.state.watching) return
        this.expires = performance.now() + 120000
        this.timer = window.setInterval(() => this.watchStep(), 500)
    }

    private watchStep() {
        const now = performance.now()
        if (now >= this.expires) return this.stopTask()
        this.update({ seconds: Math.ceil((this.expires - now) / 1000) })
        if (this.state.busy || this.state.playing || !this.last || !this.state.left
            || now - this.lastTime < 5500 || !this.video) return
        if (this.state.queued) {
            this.update({ question: this.state.queued, queued: '', mic: 'paused' })
            this.frame('change')
            this.resumeMic()
            return
        }
        if (this.state.mic === 'speaking' || this.state.mic === 'transcribing' || this.state.draft) return
        const sample = capture(this.video, true).getImageData(0, 0, 160, 90).data
        if (changed(this.last, sample)) this.frame('change')
    }

    private frame(type: 'watch' | 'ask' | 'change') {
        const video = this.video
        const track = this.stream?.getVideoTracks()[0]
        if (!video || !track || track.readyState !== 'live' || track.muted || video.readyState < 2
            || !['browser', 'window'].includes(track.getSettings().displaySurface ?? '')) return this.end()
        this.last = capture(video, true).getImageData(0, 0, 160, 90).data
        this.lastTime = performance.now()
        const image = capture(video, false).canvas.toDataURL('image/jpeg', 0.8)
        if (image.length > 1950000) {
            this.stopTask()
            return this.update({ error: 'frameError' })
        }
        this.turn = ++this.seq
        this.update({ busy: true, count: this.state.count + 1 })
        this.send({ type, id: this.turn, task: this.task, question: this.state.question, image })
    }

    private stopTimer() {
        window.clearInterval(this.timer)
        this.last = undefined
        this.update({ watching: false, left: 0, seconds: 0 })
    }

    stopTask() {
        this.turn = 0
        if (this.state.watching && this.state.mic !== 'off') this.toggleMic()
        this.stopTimer()
        this.send({ type: 'stop' })
        this.update({ busy: false })
        this.interrupt()
    }

    setDraft(draft: string) {
        if (this.state.mic !== 'off' && this.state.mic !== 'review') this.pauseMic()
        this.update({ draft, mic: this.state.mic === 'off' ? 'off' : 'review' })
    }

    clearDraft() {
        this.setDraft('')
        if (this.state.mic === 'review') this.update({ mic: 'paused' })
        this.resumeMic()
    }

    private micFailed(error: Problem) {
        this.pauseMic()
        this.update({ mic: 'off', error })
    }

    private pauseMic() {
        if (this.state.mic === 'off') return
        this.mic?.abort()
        this.mic = undefined
        if (this.recording) this.send({ type: 'cancelDraft' })
        this.recording = 0
        this.update({ mic: 'paused', queued: '' })
    }

    private resumeMic() {
        if (this.state.mic !== 'paused' || this.state.draft) return
        const controller = new AbortController()
        this.mic = controller
        const signal = controller.signal
        this.echo = ''
        this.update({ mic: 'loading' })
        void import('./listen').then(({ listen }) => listen(signal,
            mic => {
                if (signal.aborted) return
                this.update({ mic })
                if (mic === 'speaking' && this.state.playing) {
                    this.echo = this.state.history[0].text
                    this.interrupt()
                }
            }, wav => {
                if (signal.aborted) return
                if (this.state.watching && performance.now() >= this.expires) return this.stopTask()
                this.pauseMic()
                this.recording = ++this.seq
                const packet = new Uint8Array(wav.byteLength + 4)
                new DataView(packet.buffer).setUint32(0, this.recording)
                packet.set(new Uint8Array(wav), 4)
                this.update({ mic: 'transcribing' })
                this.ws?.send(packet)
            }, reason => this.micFailed(reason)
        )).catch(() => { if (!signal.aborted) this.micFailed('microphone') })
    }

    toggleMic() {
        if (this.state.mic !== 'off') {
            this.pauseMic()
            this.update({ mic: 'off' })
            return
        }
        this.update({ mic: 'paused', error: '' })
        this.resumeMic()
    }

    async toggleAudio(checked: boolean) {
        this.update({ tts: checked, error: '' })
        if (!checked) {
            this.interrupt()
            this.player.dispose()
            return
        }
        try {
            if (!this.state.live) window.speechSynthesis?.getVoices()
            await this.player.enable()
        } catch { this.audioFailed() }
    }

    private audioDone(id: number) {
        if (this.speech !== id) return
        this.speech = 0
        this.update({ playing: false })
        this.resumeMic()
    }

    private audioFailed() {
        this.update({ tts: false, error: 'audioError' })
        this.interrupt()
    }

    interrupt() {
        if (this.speech) this.send({ type: 'mute' })
        this.player.stop()
        this.speech = 0
        this.update({ playing: false })
        this.resumeMic()
    }

    end() {
        this.selection++
        this.pauseMic()
        this.update({ mic: 'off' })
        this.stopTask()
        this.player.dispose()
        stopTracks(this.stream)
        this.stream = undefined
        if (this.video) this.video.srcObject = null
        this.update({ ...initial, status: this.state.status, live: this.state.live })
    }

    disconnect() {
        this.end()
        this.ws?.close()
        this.ws = undefined
    }
}
