import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { RemoteFrameMonitor } from './frame-capture';

type ListenerMap = Record<string, Set<EventListener>>;

function makeFakeTrack(id: string, initialMuted = false) {
    const listeners: ListenerMap = {};
    const track = {
        id,
        readyState: 'live' as MediaStreamTrackState,
        muted: initialMuted,
        addEventListener: vi.fn((type: string, cb: EventListener) => {
            if (!listeners[type]) listeners[type] = new Set();
            listeners[type].add(cb);
        }),
        removeEventListener: vi.fn((type: string, cb: EventListener) => {
            listeners[type]?.delete(cb);
        }),
        emit(type: string) {
            if (type === 'mute') track.muted = true;
            if (type === 'unmute') track.muted = false;
            if (type === 'ended') track.readyState = 'ended';
            for (const cb of listeners[type] ?? []) {
                cb(new Event(type));
            }
        },
    };
    return track;
}

function makeFakeVideo(width = 1280, height = 720) {
    const listeners: ListenerMap = {};
    const video = {
        videoWidth: width,
        videoHeight: height,
        addEventListener: vi.fn((type: string, cb: EventListener) => {
            if (!listeners[type]) listeners[type] = new Set();
            listeners[type].add(cb);
        }),
        removeEventListener: vi.fn((type: string, cb: EventListener) => {
            listeners[type]?.delete(cb);
        }),
        emit(type: string) {
            for (const cb of listeners[type] ?? []) {
                cb(new Event(type));
            }
        },
    };
    return video;
}

describe('RemoteFrameMonitor mute and source validity', () => {
    beforeEach(() => {
        vi.useFakeTimers();
    });

    afterEach(() => {
        vi.useRealTimers();
    });

    it('keeps observation alive on transient WebRTC mute and only stops on ended', () => {
        const track = makeFakeTrack('track-1', false);
        const video = makeFakeVideo(1280, 720);
        const stream = { getVideoTracks: () => [track] } as unknown as MediaStream;
        const onTrackLost = vi.fn();
        const onChange = vi.fn();

        const monitor = new RemoteFrameMonitor();
        const attached = monitor.attach(video as unknown as HTMLVideoElement, stream, {
            onChange,
            onTrackLost,
        });
        expect(attached).toBe(true);
        expect(monitor.canCaptureFrame()).toBe(true);

        track.emit('mute');
        vi.advanceTimersByTime(1500);
        expect(onTrackLost).not.toHaveBeenCalled();

        track.emit('ended');
        expect(onTrackLost).toHaveBeenCalledTimes(1);
        monitor.detach();
    });

    it('allows attaching an initially muted live track and blocks capture until fresh frame arrives', () => {
        const track = makeFakeTrack('track-muted', true);
        const video = makeFakeVideo(1280, 720);
        const stream = { getVideoTracks: () => [track] } as unknown as MediaStream;
        const onTrackLost = vi.fn();

        const monitor = new RemoteFrameMonitor();
        expect(
            monitor.attach(video as unknown as HTMLVideoElement, stream, {
                onChange: vi.fn(),
                onTrackLost,
            }),
        ).toBe(true);
        expect(monitor.canCaptureFrame()).toBe(false);

        track.emit('unmute');
        expect(monitor.canCaptureFrame()).toBe(true);

        monitor.markSourceChanged();
        expect(monitor.canCaptureFrame()).toBe(false);

        video.emit('loadeddata');
        expect(monitor.canCaptureFrame()).toBe(true);
        monitor.detach();
    });
});
