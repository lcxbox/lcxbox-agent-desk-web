export function stopTracks(stream?: MediaStream) {
    stream?.getTracks().forEach(track => track.stop())
}

export function checkSurface(stream: MediaStream) {
    const track = stream.getVideoTracks()[0]
    const kind = track?.getSettings().displaySurface
    if (kind !== 'window' && kind !== 'browser') {
        stopTracks(stream)
        return null
    }
    return track
}

export function changed(previous: Uint8ClampedArray, current: Uint8ClampedArray) {
    let pixels = 0
    for (let i = 0; i < current.length; i += 4) {
        if (Math.abs(current[i] - previous[i]) + Math.abs(current[i + 1] - previous[i + 1])
            + Math.abs(current[i + 2] - previous[i + 2]) > 75) pixels++
    }
    return pixels >= current.length / 4 * 0.002
}

export function capture(video: HTMLVideoElement, thumbnail: boolean) {
    const canvas = document.createElement('canvas')
    const scale = Math.min(1440 / video.videoWidth, 900 / video.videoHeight, 1)
    canvas.width = thumbnail ? 160 : Math.round(video.videoWidth * scale)
    canvas.height = thumbnail ? 90 : Math.round(video.videoHeight * scale)
    const ctx = canvas.getContext('2d')!
    ctx.drawImage(video, 0, 0, canvas.width, canvas.height)
    return ctx
}

export class Speaker {
    private context?: AudioContext
    private cursor = 0
    private sources = new Set<AudioBufferSourceNode>()
    private finish?: () => void
    private demo?: SpeechSynthesisUtterance
    private cancelVoiceWait?: () => void

    async enable() {
        this.context ??= new AudioContext()
        await this.context.resume()
    }

    play(data: ArrayBuffer) {
        const ctx = this.context
        if (!ctx || ctx.state !== 'running' || this.cursor - ctx.currentTime > 30) throw Error('audio')
        const samples = new DataView(data, 4)
        const buffer = ctx.createBuffer(1, samples.byteLength / 2, 24000)
        const channel = buffer.getChannelData(0)
        for (let i = 0; i < channel.length; i++) channel[i] = samples.getInt16(i * 2, true) / 32768
        const source = ctx.createBufferSource()
        source.buffer = buffer
        source.connect(ctx.destination)
        source.onended = () => {
            this.sources.delete(source)
            if (!this.sources.size) this.finish?.()
        }
        this.sources.add(source)
        this.cursor = Math.max(ctx.currentTime + 0.02, this.cursor)
        source.start(this.cursor)
        this.cursor += buffer.duration
    }

    drain(done: () => void) {
        this.finish = done
        if (!this.sources.size) done()
    }

    preview(text: string, lang: string, done: () => void, fail: () => void) {
        const synth = window.speechSynthesis
        if (!synth) return fail()
        const play = () => {
            this.cancelVoiceWait?.()
            const voice = synth.getVoices().find(v => v.localService && v.lang.startsWith(lang))
            if (!voice) return fail()
            const speech = new SpeechSynthesisUtterance(text)
            this.demo = speech
            speech.voice = voice
            speech.onend = done
            speech.onerror = fail
            synth.speak(speech)
        }
        if (synth.getVoices().length) return play()
        // Chrome populates the voice list asynchronously on first use.
        const timer = window.setTimeout(play, 3000)
        synth.addEventListener('voiceschanged', play)
        this.cancelVoiceWait = () => {
            window.clearTimeout(timer)
            synth.removeEventListener('voiceschanged', play)
            this.cancelVoiceWait = undefined
        }
    }

    stop() {
        this.cancelVoiceWait?.()
        this.finish = undefined
        if (this.demo) {
            this.demo.onend = this.demo.onerror = null
            window.speechSynthesis.cancel()
            this.demo = undefined
        }
        for (const source of this.sources) {
            source.onended = null
            source.stop()
        }
        this.sources.clear()
        this.cursor = 0
    }

    dispose() {
        this.stop()
        void this.context?.close()
        this.context = undefined
    }
}
