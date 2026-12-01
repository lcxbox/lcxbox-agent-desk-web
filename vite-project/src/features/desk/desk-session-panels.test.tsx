import { act, render, screen } from '@testing-library/react';
import { createInstance } from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { describe, expect, it } from 'vitest';
import en from '@/locales/en-US/pages';
import zh from '@/locales/zh-CN/pages';
import { DeskSessionStats, DeskSessionStatusBar, ResolutionStatusToast } from './desk-session-panels';
import type { RTCStatsData } from './use-desk-rtc';

describe('ResolutionStatusToast', () => {
    it('distinguishes unchanged and applied resolutions with localized messages', async () => {
        const i18n = createInstance();
        await i18n.init({
            lng: 'zh-CN',
            fallbackLng: 'en-US',
            resources: {
                'zh-CN': { translation: zh },
                'en-US': { translation: en },
            },
        });
        const { rerender } = render(
            <I18nextProvider i18n={i18n}>
                <ResolutionStatusToast toast={{ phase: 'unchanged', currentW: 1280, currentH: 800 }} />
            </I18nextProvider>,
        );
        expect(screen.getByTestId('resolution-toast')).toHaveTextContent('无需切换，保持 1280×800');
        expect(screen.getByTestId('resolution-toast')).toHaveAttribute('data-phase', 'unchanged');

        await act(() => i18n.changeLanguage('en-US'));
        expect(screen.getByTestId('resolution-toast')).toHaveTextContent('No change needed; keeping 1280×800');

        rerender(
            <I18nextProvider i18n={i18n}>
                <ResolutionStatusToast toast={{ phase: 'success', appliedW: 1920, appliedH: 1080 }} />
            </I18nextProvider>,
        );
        expect(screen.getByTestId('resolution-toast')).toHaveTextContent('Applied 1920×1080');
        expect(screen.getByTestId('resolution-toast')).toHaveAttribute('data-phase', 'success');
    });
});

const rtcStats = {
    fps: 30, bitrate: 0, rtt: 4, width: 1920, height: 1080, videoCodec: 'H264', audioCodec: '',
    packetLoss: 0, networkType: 'host', framesDecoded: 0, keyFramesDecoded: 0, pFramesDecoded: 0,
    framesDecodedDelta: 0, keyFramesDelta: 0, pliCount: 0, nackCount: 0, firCount: 0, pliDelta: 0,
    framesDropped: 0, avgQp: null, freezeCount: 0, totalFreezesDurationMs: 0, jitterMs: 0,
    receiverProcessingMs: null, jitterBufferMs: null, decodeMs: null,
} satisfies RTCStatsData;

async function renderStats(inputLatency: Parameters<typeof DeskSessionStats>[0]['inputLatency']) {
    const i18n = createInstance();
    await i18n.init({ lng: 'en-US', resources: { 'en-US': { translation: en } } });
    render(
        <I18nextProvider i18n={i18n}>
            <DeskSessionStats
                adaptiveQualityEnabled
                currentVideoQuality={22}
                lastQualityAdjustedAt={0}
                onClose={() => {}}
                qualityAdjustmentCount={0}
                rtcStats={rtcStats}
                inputLatency={inputLatency}
            />
        </I18nextProvider>,
    );
    return (label: string) => screen.getByText(`${label}:`).parentElement!;
}

describe('DeskSessionStats — input latency', () => {
    it('shows a dash before any echoed frame', async () => {
        const row = await renderStats(null);
        expect(row('Input to Display')).toHaveTextContent('-');
        expect(row('Network (Estimated)')).toHaveTextContent('-');
        expect(screen.queryByText('Last sample')).toBeNull();
    });

    it('shows rounded segments and marks a stale reading as the last sample', async () => {
        const segments = { inputToDisplay: 75.4, host: 30.2, network: 29.9, receiveToDisplay: 15.3 };
        const row = await renderStats({ segments, stale: true });
        expect(row('Input to Display')).toHaveTextContent('75 ms');
        expect(row('Host')).toHaveTextContent('30 ms');
        expect(row('Network (Estimated)')).toHaveTextContent('30 ms');
        expect(row('Receive to Display')).toHaveTextContent('15 ms');
        expect(screen.getByText('Last sample')).toBeInTheDocument();
    });
});

describe('DeskSessionStatusBar', () => {
    it('gives every status an icon and keeps compact labels in titles', async () => {
        const i18n = createInstance();
        await i18n.init({ lng: 'zh-CN', resources: { 'zh-CN': { translation: zh } } });
        const { container } = render(
            <I18nextProvider i18n={i18n}>
                <DeskSessionStatusBar hasControl isConnected packetLoss={0} rtt={10} systemAudioState="active" />
            </I18nextProvider>,
        );

        for (const label of ['键鼠控制中', '系统音频：采集中', '已连接']) {
            const item = screen.getByTitle(label);
            expect(item.querySelector('svg, .rounded-full')).not.toBeNull();
            const text = screen.getByText(label);
            expect(text).toHaveClass('sr-only', 'sm:not-sr-only');
        }
        expect(screen.getByText('流畅')).toHaveClass('hidden', 'sm:inline');
        expect(container.querySelector('.lucide-volume-2')).not.toBeNull();
    });

    it('shows a muted speaker for silent audio states and omits absent statuses', async () => {
        const i18n = createInstance();
        await i18n.init({ lng: 'en-US', resources: { 'en-US': { translation: en } } });
        const { container } = render(
            <I18nextProvider i18n={i18n}>
                <DeskSessionStatusBar hasControl={false} isConnected={false} packetLoss={0} rtt={0} systemAudioState="denied" />
            </I18nextProvider>,
        );

        expect(container.querySelector('.lucide-volume-x')).not.toBeNull();
        expect(screen.queryByText('In control')).toBeNull();
        expect(screen.getByTitle('Disconnected')).toBeInTheDocument();
    });
});
