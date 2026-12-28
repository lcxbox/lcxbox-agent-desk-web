import { afterEach, describe, expect, it, vi } from 'vitest'
import { changed, checkSurface, Speaker } from './media'
import { DesktopSession } from './session'
import en from '@/locales/en-US/desktopPoc'
import zh from '@/locales/zh-CN/desktopPoc'

afterEach(() => {
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
    vi.useRealTimers()
})

function videoStream(displaySurface?: string) {
    const track = { getSettings: () => ({ displaySurface }), stop: vi.fn(), readyState: 'live' }
    const stream = { getVideoTracks: () => [track], getTracks: () => [track] } as unknown as MediaStream
    return { track, stream }
}

describe('desktop laboratory', () => {
    it('keeps experiment locales and interpolation in sync', () => {
        const placeholders = (values: Record<string,string>) => Object.fromEntries(
            Object.entries(values).map(([key, value]) => [key, value.match(/{{\w+}}/g)?.sort() ?? []]),
        )
        expect(placeholders(en)).toEqual(placeholders(zh))
    })

    it.each(['monitor', undefined, 'unknown'])('rejects and stops an unsafe selection %s', surface => {
        const { stream, track } = videoStream(surface)
        expect(checkSurface(stream)).toBeNull()
        expect(track.stop).toHaveBeenCalledOnce()
    })

    it('does not resurrect a surface granted after stop', async () => {
        const { stream, track } = videoStream('window')
        const lab = new DesktopSession()
        const video = document.createElement('video')
        vi.stubGlobal('WebSocket', class { static OPEN = 1; readyState = 0; close() {} })
        vi.stubGlobal('navigator', { mediaDevices: { getDisplayMedia: async () => stream } })
        lab.connect(video, '', 'zh')
        const pending = lab.share()
        lab.end()
        await pending
        expect(track.stop).toHaveBeenCalledOnce()
        expect(lab.snapshot().sharing).toBe(false)
        expect(video.srcObject).toBeNull()
    })

    it('ignores noise and detects meaningful change', () => {
        const before = new Uint8ClampedArray(160 * 90 * 4)
        const after = before.slice().fill(5)
        expect(changed(before, after)).toBe(false)
        expect(changed(before, after.fill(120, 0, 200))).toBe(true)
    })

    it('accepts one current response, coalesces busy frames and ignores late output', async () => {
        vi.useFakeTimers()
        const sent: {type:string, id:number}[] = []
        let receive!: (data: object) => void
        class FakeSocket {
            static OPEN = 1
            readyState = 1
            onmessage?: (e: { data: string }) => void
            constructor() { receive = data => this.onmessage?.({data: JSON.stringify(data)}) }
            send(value: string) { sent.push(JSON.parse(value)) }
        }
        const { stream, track } = videoStream('browser')
        vi.stubGlobal('WebSocket', FakeSocket)
        vi.stubGlobal('navigator', { mediaDevices: {getDisplayMedia: async () => stream} })
        const video = document.createElement('video')
        Object.defineProperty(video, 'readyState', { value: 4 })
        video.play = vi.fn(async () => undefined)
        let brightness = 0
        vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({
            canvas: document.createElement('canvas'),
            drawImage() {},
            getImageData: () => ({data: new Uint8ClampedArray(100).fill(brightness)}),
        } as unknown as CanvasRenderingContext2D)
        vi.spyOn(HTMLCanvasElement.prototype, 'toDataURL').mockReturnValue('data:image/jpeg;base64,/9j/')
        const lab = new DesktopSession()
        lab.connect(video, '', 'zh')
        receive({ type: 'ready', live: false })
        await lab.share()
        vi.advanceTimersByTime(60_000)
        expect(sent).toEqual([])
        lab.start('watch', true)
        const request = sent.find(m => m.type === 'watch')!
        receive({ type: 'accepted', id: request.id, left: 9 })
        brightness = 120
        vi.advanceTimersByTime(10_000)
        expect(lab.snapshot().count).toBe(1)
        receive({ type: 'answer', id: request.id, text: 'current' })
        vi.advanceTimersByTime(500)
        const next = sent.find(m => m.type === 'change')!
        expect(next.id).not.toEqual(request.id)
        lab.stopTask()
        receive({ type: 'answer', id: next.id, text: 'stale' })
        expect(lab.snapshot().history.map(entry => entry.text)).toEqual(['current'])
        brightness = 0
        vi.advanceTimersByTime(60_000)
        expect(lab.snapshot().count).toBe(2)
        lab.end()
        expect(lab.snapshot().history).toEqual([])
        expect(track.stop).toHaveBeenCalledOnce()
    })

    it('waits for local voices on first use and discards interrupted playback', () => {
        vi.useFakeTimers()
        const local = { localService: true, lang: 'zh-CN' }
        const voices = Object.assign(new EventTarget(), {
            getVoices: vi.fn().mockReturnValue([]), speak: vi.fn(),
        })
        vi.stubGlobal('speechSynthesis', voices)
        vi.stubGlobal('SpeechSynthesisUtterance', class {
            constructor(public text: string) {}
        })
        const fail = vi.fn()
        const speaker = new Speaker()
        speaker.preview('cancelled', 'zh', vi.fn(), fail)
        speaker.stop()
        speaker.preview('current', 'zh', vi.fn(), fail)
        expect(voices.speak).not.toHaveBeenCalled()
        voices.getVoices.mockReturnValue([{ ...local, localService: false }, local])
        voices.dispatchEvent(new Event('voiceschanged'))
        vi.advanceTimersByTime(4000)
        expect(voices.speak).toHaveBeenCalledOnce()
        expect(voices.speak).toHaveBeenCalledWith(expect.objectContaining({ text: 'current', voice: local }))
        expect(fail).not.toHaveBeenCalled()
    })

    it('decodes little endian PCM and cancels queued playback on interrupt', async () => {
        const stop = vi.fn()
        let pcm = new Float32Array()
        const source = { stop, connect: vi.fn(), start: vi.fn() }
        vi.stubGlobal('AudioContext', class {
            state = 'running'
            currentTime = 0
            resume() {}
            createBuffer(_: number, length: number, rate: number) {
                pcm = new Float32Array(length)
                return { getChannelData: () => pcm, duration: length / rate }
            }
            createBufferSource() { return source }
        })
        const speaker = new Speaker()
        await speaker.enable()
        speaker.play(new Uint8Array([0,0,0,8,0,64,0,128]).buffer)
        expect(Array.from(pcm)).toEqual([0.5, -1])
        const done = vi.fn()
        speaker.drain(done)
        speaker.stop()
        expect(stop).toHaveBeenCalledOnce()
        expect(done).not.toHaveBeenCalled()
    })
})
