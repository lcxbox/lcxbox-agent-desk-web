import { MicVAD, utils } from '@ricky0123/vad-web'
import { stopTracks } from './media'

declare const __DESKTOP_VAD_PATH__: string

export async function listen(signal: AbortSignal, state: (value: 'listening' | 'speaking') => void,
    submit: (wav: ArrayBuffer) => void, fail: (error: 'microphone' | 'tooLong') => void) {
    signal.throwIfAborted()
    const path = new URL(import.meta.env.BASE_URL + __DESKTOP_VAD_PATH__, location.origin).href
    const audioContext = new AudioContext()
    let stream: MediaStream | undefined
    let timer: number | undefined
    let detector: MicVAD | undefined
    function release() {
        window.clearTimeout(timer)
        stopTracks(stream)
        if (audioContext.state !== 'closed') void audioContext.close()
        if (detector) {
            void detector.destroy().catch(() => undefined)
            detector = undefined
        }
    }
    signal.addEventListener('abort', release, { once: true })
    try {
        const mic = await MicVAD.new({
            audioContext, model: 'v5', processorType: 'AudioWorklet',
            startOnLoad: false, submitUserSpeechOnPause: false,
            baseAssetPath: path, onnxWASMBasePath: path,
            ortConfig: ort => { ort.env.wasm.numThreads = 1 },
            minSpeechMs: 250, preSpeechPadMs: 300, redemptionMs: 800,
            getStream: async () => {
                signal.throwIfAborted()
                stream = await navigator.mediaDevices.getUserMedia({
                    audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true },
                    video: false,
                })
                if (signal.aborted) stopTracks(stream)
                signal.throwIfAborted()
                stream.getAudioTracks()[0].onended = () => {
                    if (!signal.aborted) fail('microphone')
                }
                return stream
            },
            onSpeechStart: () => {
                if (signal.aborted) return
                timer = window.setTimeout(() => fail('tooLong'), 30_000)
            },
            onSpeechRealStart: () => {
                if (!signal.aborted) state('speaking')
            },
            onVADMisfire: () => {
                window.clearTimeout(timer)
                if (!signal.aborted) state('listening')
            },
            onSpeechEnd: samples => {
                window.clearTimeout(timer)
                if (signal.aborted) return
                if (samples.length > 480000) return fail('tooLong')
                submit(utils.encodeWAV(samples, 1, 16000, 1, 16))
            },
        })
        detector = mic
        signal.throwIfAborted()
        await audioContext.resume()
        signal.throwIfAborted()
        await mic.start()
        signal.throwIfAborted()
        state('listening')
    } catch (error) {
        release()
        if (!signal.aborted) throw error
    }
}
