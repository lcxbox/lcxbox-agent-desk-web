import { afterEach, expect, it, vi } from 'vitest'
import { Speaker } from './media'
import { DesktopSession } from './session'
import { listen } from './listen'

vi.mock('./listen', () => ({ listen: vi.fn() }))

afterEach(async () => {
    await vi.dynamicImportSettled()
    vi.restoreAllMocks()
    vi.resetAllMocks()
    vi.unstubAllGlobals()
    vi.useRealTimers()
})

async function setup(watch = true) {
    vi.useFakeTimers()
    const sent: { type: string, id: number, question: string, task: number }[] = []
    let receive!: (data: object) => void
    let recording = 0
    class Socket {
        static OPEN = 1
        readyState = 1
        onmessage?: (event: { data: string | ArrayBuffer }) => void
        constructor() {
            receive = data => this.onmessage?.({ data: data instanceof ArrayBuffer ? data : JSON.stringify(data) })
        }
        send(data: string | Uint8Array) {
            if (typeof data === 'string') sent.push(JSON.parse(data))
            else recording = new DataView(data.buffer).getUint32(0)
        }
    }
    vi.stubGlobal('WebSocket', Socket)
    const track = { readyState: 'live', getSettings: () => ({ displaySurface: 'window' }), stop: vi.fn() }
    const stream = { getVideoTracks: () => [track], getTracks: () => [track] }
    vi.stubGlobal('navigator', { mediaDevices: { getDisplayMedia: async () => stream } })
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({
        canvas: document.createElement('canvas'), drawImage() {},
        getImageData: () => ({data: new Uint8ClampedArray(100)}),
    } as unknown as CanvasRenderingContext2D)
    vi.spyOn(HTMLCanvasElement.prototype, 'toDataURL').mockReturnValue('data:image/jpeg;base64,/9j/')
    vi.spyOn(Speaker.prototype, 'enable').mockResolvedValue()
    const stop = vi.spyOn(Speaker.prototype, 'stop')
    const play = vi.spyOn(Speaker.prototype, 'play').mockImplementation(() => {})
    const lab = new DesktopSession()
    const video = document.createElement('video')
    Object.defineProperty(video, 'readyState', {value: 4})
    video.play = vi.fn(async () => undefined)
    lab.connect(video, '', 'zh')
    receive({ type: 'ready', live: true })
    await lab.share()
    await lab.toggleAudio(true)
    lab.start('读取订单号', watch)
    const first = sent.at(-1)!
    receive({ type: 'accepted', id: first.id, left: watch ? 9 : 0 })
    receive({ type: 'answer', id: first.id, text: '订单编号为 3759。' })
    expect(lab.snapshot().playing).toBe(true)
    lab.toggleMic()
    await vi.waitFor(() => expect(listen).toHaveBeenCalledOnce())
    const [signal, state, submit] = vi.mocked(listen).mock.calls[0]
    state('listening')
    expect(lab.snapshot().playing).toBe(true)
    stop.mockClear()
    const speak = () => state('speaking')
    const finish = () => submit(new ArrayBuffer(48))
    const transcribe = (text: string) => {
        expect(recording).toBeGreaterThan(0)
        receive({ type: 'draft', id: recording, text })
    }
    return { lab, sent, first, receive, stop, play, signal, speak, finish, transcribe }
}

it('interrupts on voice before ASR, rejects stale PCM and asks on a static frame within the original watch', async () => {
    const { lab, sent, first, receive, stop, play, signal, speak, finish, transcribe } = await setup()
    speak()
    expect(stop).toHaveBeenCalledOnce()
    expect(sent.at(-1)?.type).toBe('mute')
    expect(lab.snapshot().playing).toBe(false)
    expect(signal.aborted).toBe(false)
    const pcm = new ArrayBuffer(8)
    new DataView(pcm).setUint32(0, first.id)
    receive(pcm)
    receive({ type: 'audioEnd', id: first.id, text: null })
    expect(play).not.toHaveBeenCalled()
    expect(lab.snapshot().tts).toBe(true)
    finish()
    transcribe(' 现在什么状态？ ')
    expect(lab.snapshot().queued).toBe('现在什么状态？')
    vi.advanceTimersByTime(4800)
    expect(lab.snapshot().count).toBe(1)
    vi.advanceTimersByTime(1000)
    const next = sent.at(-1)!
    expect(next).toMatchObject({ type: 'change', task: first.task, question: '现在什么状态？' })
    expect(lab.snapshot().draft).toBe('')
    expect(lab.snapshot().seconds).toBeLessThan(120)
    receive({ type: 'accepted', id: next.id, left: 8 })
    receive({ type: 'answer', id: next.id, text: '已完成' })
    expect(lab.snapshot().history[0].question).toBe('现在什么状态？')
    expect(lab.snapshot().left).toBe(8)
    expect(lab.snapshot().playing).toBe(true)
    expect(sent.filter(command => command.type === 'watch')).toHaveLength(1)
    lab.end()
})

it('keeps a spoken interruption outside watch as an editable draft', async () => {
    const { lab, speak, finish, transcribe } = await setup(false)
    speak()
    finish()
    transcribe('另一句')
    expect(lab.snapshot()).toMatchObject({ playing: false, draft: '另一句', mic: 'review', count: 1 })
    lab.end()
})

it('suppresses a transcription matching the interrupted speech', async () => {
    const { lab, speak, finish, transcribe } = await setup()
    speak()
    finish()
    transcribe('订单编号为3759')
    vi.advanceTimersByTime(7000)
    expect(lab.snapshot()).toMatchObject({ count: 1, queued: '', draft: '' })
    lab.end()
})

it.each(['typing', 'stop', 'disable', 'expiry', 'end', 'new task'])('drops late recognition after %s', async action => {
    const { lab, speak, finish, transcribe, sent } = await setup()
    speak()
    finish()
    if (action === 'stop') lab.stopTask()
    if (action === 'disable') lab.toggleMic()
    if (action === 'typing') lab.setDraft('手工输入')
    if (action === 'expiry') vi.advanceTimersByTime(121000)
    if (action === 'end') lab.end()
    if (action === 'new task') lab.start('新的任务', true)
    transcribe('迟到的转写')
    vi.advanceTimersByTime(7000)
    expect(sent.some(command => command.type === 'cancelDraft')).toBe(true)
    expect(sent.some(command => command.type === 'change')).toBe(false)
    expect(lab.snapshot().draft).toBe(action === 'typing' ? '手工输入' : '')
    lab.end()
})

it('cancels a queued question on stop', async () => {
    const { lab, speak, finish, transcribe, sent } = await setup()
    speak()
    finish()
    transcribe('等待发送的提问')
    lab.stopTask()
    vi.advanceTimersByTime(6000)
    expect(sent.some(command => command.type === 'change')).toBe(false)
    expect(lab.snapshot()).toMatchObject({ mic: 'off', watching: false, queued: '' })
    lab.end()
})
