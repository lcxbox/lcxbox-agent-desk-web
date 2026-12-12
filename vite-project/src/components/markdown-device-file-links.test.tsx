import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { MemoryRouter } from 'react-router-dom';
import { MarkdownContent } from './markdown-content';
import { type KnownDeviceFile } from './markdown-device-file-links';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
afterEach(cleanup);

function renderMarkdown(
    markdown: string,
    props: Partial<React.ComponentProps<typeof MarkdownContent>> = {},
) {
    return render(
        <MemoryRouter>
            <MarkdownContent disableLinks {...props}>
                {markdown}
            </MarkdownContent>
        </MemoryRouter>,
    );
}

describe('MarkdownContent device-file links', () => {
    it('renders device-file:/// links as interactive buttons and passes target metadata on click', () => {
        const onOpenDeviceFile = vi.fn();
        renderMarkdown('Inspect [report](device-file:///tmp/out/report.csv#L10-L20) next.', {
            defaultDeviceRef: 'dev-1',
            onOpenDeviceFile,
        });

        const button = screen.getByRole('button', { name: 'report' });
        fireEvent.click(button);

        expect(onOpenDeviceFile).toHaveBeenCalledTimes(1);
        expect(onOpenDeviceFile).toHaveBeenCalledWith({
            path: '/tmp/out/report.csv',
            name: 'report.csv',
            format: { kind: 'text', mime: 'text/plain' },
            deviceRef: 'dev-1',
            trigger: button,
        });
    });

    it('resolves multi-device aliases, Windows /C:/ paths, and spaces wrapped in angle brackets', () => {
        const onOpenDeviceFile = vi.fn();
        renderMarkdown(
            'Open [my log](<device-file://dev2/C:/Logs/app%20crash.log#L5>).',
            {
                deviceAliases: { dev1: 'host-a', dev2: 'host-b' },
                onOpenDeviceFile,
            },
        );

        const button = screen.getByRole('button', { name: 'my log' });
        fireEvent.click(button);

        expect(onOpenDeviceFile).toHaveBeenCalledWith({
            path: 'C:/Logs/app crash.log',
            name: 'app crash.log',
            format: { kind: 'text', mime: 'text/plain' },
            deviceRef: 'host-b',
            trigger: button,
        });
    });

    it('falls back to plain text when alias is unknown or extension is unpreviewable', () => {
        const onOpenDeviceFile = vi.fn();
        renderMarkdown(
            'Skip [bin](device-file://dev1/usr/bin/app.exe) and [missing](device-file://dev9/tmp/a.txt).',
            {
                deviceAliases: { dev1: 'host-a' },
                defaultDeviceRef: 'host-a',
                onOpenDeviceFile,
            },
        );

        expect(screen.queryByRole('button')).toBeNull();
        expect(screen.getByText((_, node) => node?.tagName === 'P')).toHaveTextContent(
            'Skip bin and missing.',
        );
    });

    it('matches tool-known POSIX, Windows, unique relative, and inlineCode paths while rejecting noise', () => {
        const onOpenDeviceFile = vi.fn();
        const knownDeviceFiles: KnownDeviceFile[] = [
            {
                fullPath: '/var/log/app.log',
                name: 'app.log',
                format: { kind: 'text', mime: 'text/plain' },
                deviceRef: 'dev-a',
            },
            {
                fullPath: 'C:\\Reports\\Summary.csv',
                name: 'Summary.csv',
                format: { kind: 'text', mime: 'text/plain' },
                deviceRef: 'dev-a',
            },
            {
                fullPath: '/srv/project/src/index.ts',
                relativePath: 'src/index.ts',
                uniqueRelativePath: 'src/index.ts',
                name: 'index.ts',
                format: { kind: 'text', mime: 'text/plain' },
                deviceRef: 'dev-a',
            },
            {
                fullPath: '/tmp/a.txt',
                name: 'a.txt',
                format: { kind: 'text', mime: 'text/plain' },
                deviceRef: 'dev-a',
            },
            {
                fullPath: '/shared/config.yaml',
                name: 'config.yaml',
                format: { kind: 'text', mime: 'text/plain' },
                deviceRef: 'dev-a',
            },
            {
                fullPath: '/shared/config.yaml',
                name: 'config.yaml',
                format: { kind: 'text', mime: 'text/plain' },
                deviceRef: 'dev-b',
            },
        ];

        const markdown = [
            'Check /var/log/app.log:42, `src/index.ts#L10-L20`, and c:\\Reports\\Summary.csv.',
            '',
            'Ignore /tmp/a.txt.bak, https://example.com/var/log/app.log, bare index.ts, `/var/log/app.log --tail 20`, and /shared/config.yaml.',
            '',
            'Then open /tmp/a.txt in the same block.',
            '',
            '```',
            '/var/log/app.log',
            '```',
        ].join('\n');

        renderMarkdown(markdown, {
            defaultDeviceRef: 'dev-a',
            knownDeviceFiles,
            onOpenDeviceFile,
        });

        const buttons = screen.getAllByRole('button');
        expect(buttons.map(btn => btn.textContent)).toEqual([
            '/var/log/app.log:42',
            'src/index.ts#L10-L20',
            'c:\\Reports\\Summary.csv',
            '/tmp/a.txt',
        ]);

        fireEvent.click(buttons[1]);
        expect(onOpenDeviceFile).toHaveBeenLastCalledWith({
            path: '/srv/project/src/index.ts',
            name: 'index.ts',
            format: { kind: 'text', mime: 'text/plain' },
            deviceRef: 'dev-a',
            trigger: buttons[1],
        });

        fireEvent.click(buttons[2]);
        expect(onOpenDeviceFile).toHaveBeenLastCalledWith({
            path: 'C:\\Reports\\Summary.csv',
            name: 'Summary.csv',
            format: { kind: 'text', mime: 'text/plain' },
            deviceRef: 'dev-a',
            trigger: buttons[2],
        });
    });

    it('recovers a valid prose match after an earlier non-boundary collision in the same text node', () => {
        const onOpenDeviceFile = vi.fn();
        renderMarkdown('Compare /tmp/a.txt.bak with /tmp/a.txt right here.', {
            defaultDeviceRef: 'dev-a',
            knownDeviceFiles: [{
                fullPath: '/tmp/a.txt',
                name: 'a.txt',
                format: 'text',
                deviceRef: 'dev-a',
            }],
            onOpenDeviceFile,
        });

        const buttons = screen.getAllByRole('button');
        expect(buttons).toHaveLength(1);
        expect(buttons[0]).toHaveTextContent('/tmp/a.txt');
    });

    it('degrades to read-only text when onOpenDeviceFile is omitted and updates memo when deviceAliases change', () => {
        const { rerender } = render(
            <MemoryRouter>
                <MarkdownContent disableLinks defaultDeviceRef="dev-a">
                    {'See [log](device-file:///tmp/a.log) and /tmp/a.log.'}
                </MarkdownContent>
            </MemoryRouter>,
        );
        expect(screen.queryByRole('button')).toBeNull();

        const onOpenDeviceFile = vi.fn();
        rerender(
            <MemoryRouter>
                <MarkdownContent
                    disableLinks
                    deviceAliases={{}}
                    onOpenDeviceFile={onOpenDeviceFile}
                >
                    {'Open [log](device-file://dev1/tmp/a.log)'}
                </MarkdownContent>
            </MemoryRouter>,
        );
        expect(screen.queryByRole('button')).toBeNull();

        rerender(
            <MemoryRouter>
                <MarkdownContent
                    disableLinks
                    deviceAliases={{ dev1: 'host-a' }}
                    onOpenDeviceFile={onOpenDeviceFile}
                >
                    {'Open [log](device-file://dev1/tmp/a.log)'}
                </MarkdownContent>
            </MemoryRouter>,
        );
        fireEvent.click(screen.getByRole('button', { name: 'log' }));
        expect(onOpenDeviceFile).toHaveBeenCalledWith(expect.objectContaining({
            path: '/tmp/a.log',
            deviceRef: 'host-a',
        }));
    });
});
