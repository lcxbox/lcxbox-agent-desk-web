import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import * as languages from './file-language';
import { FilePreview } from './file-preview';
import { previewFormat } from './preview-format';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

afterEach(() => { cleanup(); vi.restoreAllMocks(); });

function file(name: string) {
    return { name, path: '/' + name, format: previewFormat(name)! };
}

function preview(name: string, text: string) {
    const blob = vi.fn().mockResolvedValue({ arrayBuffer: async () => new TextEncoder().encode(text).buffer });
    const props = { file: file(name), prepare: vi.fn().mockResolvedValue({ blob }), close: vi.fn(), download: vi.fn(), trigger: null };
    const view = render(<FilePreview {...props} />);
    return { props, blob, view };
}

const button = (name: string) => screen.findByRole('button', { name });
const lines = () => Array.from(document.querySelectorAll('.cm-line'), line => line.textContent);
const sourceReady = () => waitFor(() => expect(document.querySelector('.cm-content')).toBeVisible());

it('renders a Markdown document without HTML, remote images, chat chips or device actions', async () => {
    const text = '# Guide\n\n- One\n- [x] Done\n- [ ] Later\n\n> Note\n\n| Key | Value |\n| --- | --- |\n| A | 2 |\n\n' +
        '![avatar](https://example.invalid/a) [open](device-file:///a.txt) [external](https://example.invalid)\n\n' +
        '`<secret:abcdefghij234567>`\n\n' +
        '<img src="/unexpected">\n\n```js\nalert(1)\n```';
    const { blob } = preview('Guide.MD', text);
    expect(await screen.findByRole('heading', { name: 'Guide' })).toBeVisible();
    expect(screen.getByRole('cell', { name: 'A' })).toBeVisible();
    expect(document.querySelector('blockquote')).toHaveTextContent('Note');
    const [done, later] = screen.getAllByRole('checkbox');
    expect(done).toBeChecked();
    expect(later).not.toBeChecked();
    expect(done).toHaveAttribute('aria-readonly', 'true');
    expect(document.querySelector('article input')).toBeNull();
    expect(document.querySelector('article pre code')).toHaveTextContent('alert(1)');
    expect(document.querySelector('article img,article a,article button,article script,[data-secret-placeholder]')).toBeNull();
    expect(screen.getByText('<secret:abcdefghij234567>')).toBeVisible();
    fireEvent.click(await button('Source'));
    await sourceReady();
    expect(lines()[0]).toBe('# Guide');
    fireEvent.click(await button('Preview'));
    expect(await screen.findByRole('table')).toBeVisible();
    expect(blob).toHaveBeenCalledTimes(1);
});

it('limits padded Markdown cells before rendering a sparse table', async () => {
    const text = '|h'.repeat(128) + '|\n' + '|---'.repeat(128) + '|\n' + '|x|\n'.repeat(150);
    preview('wide.markdown', text);
    await waitFor(() => expect(document.querySelector('pre code')?.textContent).toBe(text));
    expect(screen.queryByRole('table')).toBeNull();
});

it('shows a table with verbatim cells and returns to the same TSV source', async () => {
    const { props } = preview('data.TSV', 'Code\tValue\n007\t=2+3');
    expect(await screen.findByRole('columnheader', { name: 'Code' })).toBeVisible();
    expect(screen.getByRole('cell', { name: '007' })).toBeVisible();
    expect(screen.getByRole('cell', { name: '=2+3' })).toBeVisible();
    fireEvent.click(await button('Source'));
    await sourceReady();
    expect(lines()).toEqual(['Code\tValue', '007\t=2+3']);
    expect(props.prepare).toHaveBeenCalledTimes(1);
});

it('formats, highlights and folds JSON while keeping the original available', async () => {
    const text = '{"key":{"id":9007199254740993}}';
    const { blob } = preview('doc.json', text);
    await sourceReady();
    await waitFor(() => expect(document.querySelector('.tok-number')).toHaveTextContent('9007199254740993'));
    expect(lines()).toHaveLength(5);
    expect(document.querySelector('.cm-content')).toHaveAttribute('contenteditable', 'false');
    const marker = await screen.findAllByTitle('Fold line');
    fireEvent.click(marker[0]);
    await waitFor(() => expect(document.querySelector('.cm-foldPlaceholder')).toBeInTheDocument());
    fireEvent.click(await button('Source'));
    await waitFor(() => expect(lines()).toEqual([text]));
    expect(blob).toHaveBeenCalledTimes(1);
});

it('finds text, wraps lines, dismisses search before the dialog and copies the full original', async () => {
    const raw = 'entry\r\n'.repeat(5000) + 'end';
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
    const { props } = preview('service.log', raw);
    await sourceReady();
    expect(document.querySelector('.cm-lineNumbers')).toBeInTheDocument();
    fireEvent.click(await button('Wrap lines'));
    expect(document.querySelector('.cm-content')).toHaveClass('cm-lineWrapping');
    fireEvent.click(await button('Find in file'));
    const input = screen.getByRole('textbox', { name: 'Find in file' });
    fireEvent.change(input, { target: { value: 'missing' } });
    expect(screen.getByText('No matches')).toBeVisible();
    fireEvent.change(input, { target: { value: 'entry' } });
    expect(screen.queryByText('No matches')).toBeNull();
    fireEvent.click(await button('Next match'));
    fireEvent.click(await button('Previous match'));
    fireEvent.change(input, { target: { value: 'end' } });
    fireEvent.keyDown(input, { key: 'Enter', shiftKey: true });
    expect(screen.queryByText('No matches')).toBeNull();
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(props.close).not.toHaveBeenCalled();
    expect(screen.queryByPlaceholderText('Find in file')).toBeNull();
    fireEvent.click(await button('Copy original'));
    expect(await button('Copied')).toBeVisible();
    expect(writeText).toHaveBeenCalledWith(raw);
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(props.close).toHaveBeenCalledOnce();
});

it('clears stale content immediately while the next file is being loaded', async () => {
    const { view, props } = preview('old.md', '# Earlier');
    expect(await screen.findByText('Earlier')).toBeVisible();
    let finish!: (value: unknown) => void;
    const prepare = vi.fn(() => new Promise(resolve => { finish = resolve; }));
    view.rerender(<FilePreview {...props} file={file('new.txt')} prepare={prepare} />);
    expect(screen.queryByText('Earlier')).toBeNull();
    await act(async () => finish({ blob: async () => new Blob(['current']) }));
    await waitFor(() => expect(lines()).toEqual(['current']));
});

it.each([
    ['app.rs', 'fn main() {}', 'fn'],
    ['app.py', 'def add(a, b): return a + b', 'def'],
    ['app.ts', 'const count: number = 1', 'const'],
    ['app.js', 'function count() {}', 'function'],
    ['app.toml', 'port = 8080', '8080'],
    ['app.yaml', 'port: 8080', 'port'],
    ['app.xml', '<root />', 'root'],
])('loads syntax highlighting for %s', async (name, text, token) => {
    preview(name, text);
    await waitFor(() => {
        const highlighted = Array.from(document.querySelectorAll('.cm-line [class*="tok-"]'), span => span.textContent);
        expect(highlighted).toContain(token);
    });
});

it('ignores language support that arrives after switching files', async () => {
    const delayed = Promise.withResolvers<Awaited<ReturnType<typeof languages.fileLanguage>>>();
    const load = vi.spyOn(languages, 'fileLanguage').mockReturnValueOnce(delayed.promise);
    const { props, view } = preview('previous.rs', 'fn main() {}');
    await waitFor(() => expect(load).toHaveBeenCalledWith('rs'));
    view.rerender(<FilePreview {...props} file={file('current.log')} />);
    await waitFor(() => expect(load).toHaveBeenCalledWith('log'));
    await act(async () => delayed.resolve(await languages.fileLanguage('rs')));
    expect(lines()).toEqual(['fn main() {}']);
    expect(document.querySelector('.tok-keyword')).toBeNull();
});

it('still shows the original source when a syntax module is unavailable', async () => {
    vi.spyOn(languages, 'fileLanguage').mockRejectedValueOnce(new Error('unavailable'));
    preview('example.ts', 'const ok = true');
    await waitFor(() => expect(lines()).toEqual(['const ok = true']));
});
