import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { AgentOpenUI } from './agent-openui';
import { formText, updatePreview, type DisplayPart } from './openui';
vi.mock('react-i18next', () => ({ useTranslation: () => ({ i18n: { language: 'en' } }) }));
afterEach(cleanup);
const part: DisplayPart = {
    segment: 1,
    position: 1,
    kind: 'form',
    text: 'Budget',
    fields: [
        { label: 'Amount', kind: 'number', required: true, options: [] },
        { label: 'Color', kind: 'multi', required: false, options: ['red', 'blue'] },
    ],
    action: '',
    target: 0,
    device: '',
    device_ref: '',
    unit: '',
    series: [],
    rows: [],
    sampled: false,
    truncated: false,
};
it('keeps a disabled preview, then sends only the reviewed text once', () => {
    const send = vi.fn(() => true);
    const props = { parts: [part], markdown: (text: string) => text };
    const view = render(<AgentOpenUI {...props} />);
    expect((screen.getByLabelText('Amount') as HTMLInputElement).disabled).toBe(true);
    view.rerender(<AgentOpenUI {...props} action={{ id: 'a', targets: [], context: 'owner', send }} />);
    fireEvent.change(screen.getByLabelText('Amount'), { target: { value: '0' } });
    fireEvent.click(screen.getByText('blue'));
    fireEvent.click(screen.getByText('red'));
    fireEvent.click(screen.getByText('Preview message'));
    expect(send).not.toHaveBeenCalled();
    const box = screen.getByLabelText('Message preview') as HTMLTextAreaElement;
    expect(box.value).toContain('"Color" = ["red","blue"]');
    fireEvent.change(box, { target: { value: 'edited' } });
    fireEvent.click(screen.getByText('Send'));
    expect(send).toHaveBeenCalledWith('edited');
    expect(send).toHaveBeenCalledTimes(1);
});
it('rejects hidden choices, exponent and empty values', () => {
    for (const values of [[['']], [['1e4']], [['-1'], ['other']]]) expect(formText(part, values, false)).toBeNull();
});
it('requires the first fragment and isolates message and step identities', () => {
    const delta = { is_start: false, part: { ...part, text: 'ok', kind: 'markdown' } };
    expect(updatePreview(null, 'a', 1, delta)).toBeNull();
    const prev = updatePreview(null, 'a', 1, { ...delta, is_start: true });
    expect(updatePreview(prev, 'b', 2, delta)).toBe(prev);
    expect(updatePreview(prev, 'a', 1, delta)?.parts[0].text).toBe('okok');
    expect(updatePreview(prev, 'a', 1, { ...delta, part: { ...part, kind: 'remove' } })?.parts).toEqual([]);
});
it('renders the first point before the second row and preserves table selection', () => {
    const p = { ...part, kind: 'line', series: ['A'], rows: [{ label: 'Jan', values: ['120'] }] };
    const props = { markdown: (s: string) => s };
    const view = render(<AgentOpenUI {...props} parts={[p]} />);
    expect(view.container.querySelectorAll('circle')).toHaveLength(1);
    fireEvent.click(screen.getByText('Table'));
    view.rerender(<AgentOpenUI {...props} parts={[{ ...p, rows: [...p.rows, { label: 'Feb', values: ['90'] }] }]} />);
    expect(screen.getByText('Feb')).toBeTruthy();
});

it('opens local sample details independently of the main table', () => {
    const source = {
        ...part,
        kind: 'metrics',
        device: 'd1',
        sampled: true,
        series: ['cpuPct'],
        rows: [{ label: 'now', values: ['42'] }],
    };
    const details = { ...part, kind: 'button', position: 2, action: 'details', target: 1 };
    const send = vi.fn(() => true);
    render(
        <AgentOpenUI
            parts={[source, details]}
            action={{ id: 'a', targets: ['d1'], context: 'owner', send }}
            markdown={(s) => s}
        />,
    );
    const button = screen.getByText('Device sample details');
    fireEvent.click(button);
    expect(screen.getAllByText('42.00%')).toHaveLength(2);
    fireEvent.click(button);
    expect(screen.getAllByText('42.00%')).toHaveLength(1);
    expect(send).not.toHaveBeenCalled();
});

it('pins one process name column and sorts the original samples, even for reordered fields', () => {
    const p = {
        ...part,
        kind: 'processes',
        sampled: true,
        text: 'Processes',
        series: ['pid', 'memoryBytes', 'name', 'cpuPct'],
        rows: [
            { label: 'worker (10)', values: ['10', '1073741824', 'worker', '16.09'] },
            {
                label: 'lcxbox-agent-desk-tauri (70336)',
                values: ['70336', '536870912', 'lcxbox-agent-desk-tauri', '16.039742'],
            },
        ],
    };
    render(<AgentOpenUI parts={[p]} markdown={String} />);
    const table = screen.getByRole('table') as HTMLTableElement;
    const row = (i: number) => Array.from(table.rows[i].cells, (c) => c.textContent?.trim());
    expect(row(0)).toEqual(['Process', 'PID', 'Memory', 'CPU']);
    expect(row(2)).toEqual(['lcxbox-agent-desk-tauri', '70336', '512 MB', '16.04%']);
    expect(table.parentElement).toHaveClass('overflow-auto');
    expect(table.rows[1].cells[0]).toHaveClass('sticky', 'left-0');
    fireEvent.click(screen.getByRole('button', { name: 'CPU' }));
    expect(row(1)[0]).toBe('lcxbox-agent-desk-tauri');
    fireEvent.click(screen.getByRole('button', { name: 'Memory' }));
    expect(row(1)[0]).toBe('lcxbox-agent-desk-tauri');
    fireEvent.click(screen.getByRole('button', { name: /Memory/ }));
    expect(row(1)).toEqual(['worker', '10', '1 GB', '16.09%']);
    fireEvent.change(screen.getByPlaceholderText('Filter processes'), { target: { value: '70336' } });
    expect(table.rows).toHaveLength(2);
    expect(row(1)[1]).toBe('70336');
    expect(p.rows[1].values[3]).toBe('16.039742');
});

it('keeps a process identifier when only some fields were requested', () => {
    const p = { ...part, sampled: true, kind: 'processes', text: 'Processes' };
    const renderFields = (series: string[], values: (string | null)[]) => (
        <AgentOpenUI parts={[{ ...p, series, rows: [{ label: 'App (Beta) (123)', values }] }]} markdown={String} />
    );
    const view = render(renderFields(['cpuPct'], [null]));
    expect(screen.getByText('App (Beta) (123)')).toBeTruthy();
    expect(screen.getByText('—')).toBeTruthy();
    view.rerender(renderFields(['pid', 'cpuPct'], ['123', '0']));
    expect(screen.getByText('App (Beta)')).toBeTruthy();
    expect(screen.getByText('123')).toBeTruthy();
    expect(screen.getByText('0.00%')).toBeTruthy();
});

it('formats device comparisons with signed bytes and percentage points', () => {
    const p = {
        ...part,
        kind: 'compare',
        sampled: true,
        series: ['cpuPct', 'usedBytes', 'totalBytes'],
        rows: [
            { label: 'first', values: ['15.125', '2147483648', '34359738368'] },
            { label: 'second', values: ['20', '1610612736', '34359738368'] },
            { label: 'Δ (CPU pp)', values: ['4.88', '-536870912.00', '0.00'] },
        ],
    };
    render(<AgentOpenUI parts={[p]} markdown={String} />);
    expect(screen.getByText('15.13%')).toBeTruthy();
    expect(screen.getByText('4.88 pp')).toBeTruthy();
    expect(screen.getByText('-512 MB')).toBeTruthy();
    expect(screen.getAllByText('32 GB')).toHaveLength(2);
    expect(screen.getByText('0 Bytes')).toBeTruthy();
});

it('shares formatting between device chart readouts and tables without converting generated series', () => {
    const p = {
        ...part,
        kind: 'bar',
        sampled: true,
        text: 'memoryBytes',
        unit: 'B',
        series: ['memoryBytes'],
        rows: [{ label: 'process', values: ['536870912'] }],
    };
    const view = render(<AgentOpenUI parts={[p]} markdown={String} />);
    expect(screen.getByText(/512 MB/)).toBeTruthy();
    fireEvent.click(screen.getByText('Table'));
    expect(screen.getByText('512 MB')).toBeTruthy();
    expect(screen.queryByText('B')).toBeNull();
    const generated = {
        ...p,
        text: 'Estimate',
        sampled: false,
        unit: 'MB',
        series: ['memoryBytes', 'cpuPct'],
        rows: [{ label: 'sample', values: ['536870912', '16.039742'] }],
    };
    view.rerender(<AgentOpenUI parts={[generated]} markdown={String} />);
    for (const value of ['MB', 'memoryBytes', 'cpuPct', '536870912', '16.039742'])
        expect(screen.getByText(value)).toBeTruthy();
    fireEvent.click(screen.getByText('Chart'));
    expect(screen.getByText(/536870912 MB/)).toBeTruthy();
});

it('shows a generated pie value in its own unit and its share with a single percent sign', () => {
    const pie = {
        ...part,
        kind: 'pie',
        unit: 'GB',
        series: ['Size', '%'],
        rows: [
            { label: 'Used', values: ['8', '25'] },
            { label: 'Free', values: ['24', '75'] },
        ],
    };
    render(<AgentOpenUI parts={[pie]} markdown={String} />);
    expect(screen.getByText('Size 8 GB')).toBeTruthy();
    expect(screen.getByText('Share 25%')).toBeTruthy();
});
