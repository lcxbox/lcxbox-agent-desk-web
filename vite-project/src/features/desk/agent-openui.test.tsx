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
    expect(screen.getAllByText('42')).toHaveLength(2);
    fireEvent.click(button);
    expect(screen.getAllByText('42')).toHaveLength(1);
    expect(send).not.toHaveBeenCalled();
});
