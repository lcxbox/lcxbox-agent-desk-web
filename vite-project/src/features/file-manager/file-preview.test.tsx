import { cleanup, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { deskErrorCodeEnum } from '@/services/types';
import { FilePreview } from './file-preview';
import { previewFormat } from './preview-format';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));
afterEach(cleanup);

function show(name: string, size: number | undefined, blob = vi.fn()) {
    const prepare = vi.fn().mockResolvedValue({ blob });
    const file = { name, size, path: '/files/' + name, format: previewFormat(name)! };
    const view = render(<FilePreview file={file} prepare={prepare} close={vi.fn()} download={vi.fn()} trigger={null} />);
    return { view, prepare };
}

it('offers download without connecting for a file that exceeds the limit', async () => {
    const { prepare } = show('large.txt', 1024 * 1024 + 1);
    expect(await screen.findByRole('alert')).toHaveTextContent('exceeds the preview size limit');
    expect(screen.getByRole('button', { name: 'Download' })).toBeEnabled();
    expect(prepare).not.toHaveBeenCalled();
});

it('rejects mislabeled HTML before exposing a PDF URL', async () => {
    const blob = vi.fn().mockResolvedValue({ slice: () => ({ text: async () => '<html' }) });
    show('sample.pdf', 5, blob);
    expect(await screen.findByRole('alert')).toBeVisible();
    expect(screen.queryByRole('link')).toBeNull();
    expect(document.querySelector('iframe')).toBeNull();
});

it.each([
    ['sample.svg', '<svg onload="example()"/>'],
    ['sample.jsonl', '{"n":1}\n{"n":2}'],
    ['large.json', '{"value":"' + 'x'.repeat(65536) + '"}'],
])('shows %s as literal, unformatted text', async (name, raw) => {
    const blob = vi.fn().mockResolvedValue({ arrayBuffer: async () => new TextEncoder().encode(raw).buffer });
    show(name, raw.length, blob);
    await waitFor(() => expect(document.querySelector('pre code')?.textContent).toBe(raw));
    expect(document.querySelector('pre code')?.childElementCount).toBe(0);
});

it('streams preview when size is unknown and renders missing-file message on FILE_PATH_NOT_FOUND', async () => {
    const error = Object.assign(new Error('not found'), { code: deskErrorCodeEnum.FILE_PATH_NOT_FOUND });
    const { prepare } = show('missing.log', undefined, vi.fn().mockRejectedValue(error));
    expect(await screen.findByRole('alert')).toHaveTextContent('This file no longer exists on the device.');
    expect(prepare).toHaveBeenCalledTimes(1);
});
