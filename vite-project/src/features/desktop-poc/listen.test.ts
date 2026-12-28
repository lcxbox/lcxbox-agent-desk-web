import { afterEach, expect, it, vi } from 'vitest'
import { listen } from './listen'

const create = vi.hoisted(() => vi.fn())
vi.mock('@ricky0123/vad-web', () => ({ MicVAD: { new: create }, utils: {} }))

afterEach(() => {
    vi.unstubAllGlobals()
    vi.resetAllMocks()
})

function fixture() {
    const stop = vi.fn()
    const close = vi.fn()
    const stream = { getTracks: () => [{ stop }], getAudioTracks: () => [{}] }
    const getUserMedia = vi.fn().mockResolvedValue(stream)
    const destroy = vi.fn().mockResolvedValue(undefined)
    const controller = new AbortController()
    const submit = vi.fn()
    const state = vi.fn()
    vi.stubGlobal('__DESKTOP_VAD_PATH__', 'vad/test/')
    vi.stubGlobal('navigator', { mediaDevices: { getUserMedia } })
    vi.stubGlobal('AudioContext', class {
        state = 'running'
        resume = vi.fn()
        close = () => { this.state = 'closed'; close() }
    })
    create.mockImplementation(options => ({
        start: async () => { await options.getStream(); throw Error('worklet') },
        destroy,
    }))
    const run = () => listen(controller.signal, state, submit, vi.fn())
    return { run, stop, close, stream, getUserMedia, destroy, controller, submit, state }
}

it('does not request a microphone if model initialization fails', async () => {
    const lab = fixture()
    create.mockRejectedValueOnce(Error('model'))
    await expect(lab.run()).rejects.toThrow('model')
    expect(lab.getUserMedia).not.toHaveBeenCalled()
    expect(lab.close).toHaveBeenCalledOnce()
})

it('waits for confirmed speech before interrupting and ignores a cancelled detector', async () => {
    const lab = fixture()
    create.mockImplementationOnce(options => ({
        start: options.getStream, destroy: lab.destroy,
    }))
    await lab.run()
    const vad = create.mock.calls[0][0]
    vad.onSpeechStart()
    vad.onVADMisfire()
    expect(lab.state).not.toHaveBeenCalledWith('speaking')
    expect(lab.submit).not.toHaveBeenCalled()
    vad.onSpeechStart()
    vad.onSpeechRealStart()
    expect(lab.state).toHaveBeenLastCalledWith('speaking')
    lab.controller.abort()
    lab.state.mockClear()
    vad.onSpeechRealStart()
    vad.onSpeechEnd(new Float32Array(16000))
    expect(lab.state).not.toHaveBeenCalled()
    expect(lab.submit).not.toHaveBeenCalled()
})

it('closes the microphone when worklet setup fails after permission', async () => {
    const lab = fixture()
    await expect(lab.run()).rejects.toThrow('worklet')
    expect(lab.stop).toHaveBeenCalledOnce()
    expect(lab.destroy).toHaveBeenCalledOnce()
    expect(lab.close).toHaveBeenCalledOnce()
    expect(lab.submit).not.toHaveBeenCalled()
})

it('releases a late microphone grant without starting capture', async () => {
    const lab = fixture()
    const permission = Promise.withResolvers<typeof lab.stream>()
    lab.getUserMedia.mockReturnValueOnce(permission.promise)
    const pending = lab.run()
    await vi.waitFor(() => expect(lab.getUserMedia).toHaveBeenCalledOnce())
    lab.controller.abort()
    permission.resolve(lab.stream)
    await pending
    expect(lab.stop).toHaveBeenCalled()
    expect(lab.destroy).toHaveBeenCalledOnce()
    expect(lab.close).toHaveBeenCalledOnce()
    expect(lab.submit).not.toHaveBeenCalled()
    expect(lab.state).not.toHaveBeenCalled()
})
