import { createRef, useState } from 'react';
import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { Disclosure } from './disclosure';
import { Input } from './input';
import { SelectField } from './select-field';
import { SelectItem } from './select';
import { selectOption } from '@/test-utils/select-option';

vi.mock('react-i18next', () => import('@/test-utils/i18n-mock').then(m => m.reactI18nextMock()));

function Form() {
    const [value, setValue] = useState('one');
    return <SelectField aria-label="Filter" value={value} onValueChange={setValue}>
        <SelectItem value="__empty__">All</SelectItem>
        <SelectItem value="one">One</SelectItem>
        <SelectItem value="two">Two</SelectItem>
    </SelectField>;
}

describe('shared field interactions', () => {
    it('steps a labeled form input through the original ref without submitting or blurring', () => {
        const ref = createRef<HTMLInputElement>();
        const change = vi.fn();
        const submit = vi.fn((event: React.FormEvent) => event.preventDefault());
        function Quota() {
            const [limit, setLimit] = useState('2');
            return <form onSubmit={submit}>
                <label>Device limit<Input ref={ref} type="number" name="quota" className="w-32"
                    value={limit} min={1} max={3} onChange={event => {
                        change(event.target.name, event.target.valueAsNumber);
                        setLimit(event.target.value);
                    }} /></label>
            </form>;
        }
        render(<Quota />);
        const input = screen.getByRole('spinbutton', { name: 'Device limit' });
        expect(ref.current).toBe(input);
        const up = screen.getByRole('button', { name: 'Increase value' });
        input.focus();
        expect(fireEvent.mouseDown(up)).toBe(false);
        fireEvent.click(up);
        expect(change).toHaveBeenCalledExactlyOnceWith('quota', 3);
        expect(input).toHaveValue(3);
        expect(input).toHaveFocus();
        expect(screen.getByRole('button', { name: 'Increase value' })).toBeDisabled();
        fireEvent.click(screen.getByRole('button', { name: 'Decrease value' }));
        expect(input).toHaveValue(2);
        expect(submit).not.toHaveBeenCalled();
    });
    it('respects disabled fieldsets and read-only numeric fields', () => {
        const change = vi.fn();
        render(<>
            <fieldset disabled><Input type="number" aria-label="Rate" value="2" onChange={change} /></fieldset>
            <Input type="number" readOnly aria-label="Limit" value="8" onChange={change} />
        </>);
        const buttons = screen.getAllByRole('button');
        expect(buttons).toHaveLength(4);
        for (const button of buttons) expect(button).toBeDisabled();
        expect(change).not.toHaveBeenCalled();
    });
    it.each([['date', '2026-12-15'], ['time', '09:21:01'], ['datetime-local', '2026-12-15T09:21']])(
        'preserves the native %s picker and value', (type, value) => {
            const ref = createRef<HTMLInputElement>();
            const change = vi.fn();
            render(<label>Schedule<Input ref={ref} type={type} step="1" required onChange={e => change(e.target.value)} /></label>);
            const input = screen.getByLabelText('Schedule');
            expect(input).toBe(ref.current);
            expect(input).toHaveAttribute('type', type);
            expect(input).toBeRequired();
            fireEvent.change(input, { target: { value } });
            expect(change).toHaveBeenCalledExactlyOnceWith(value);
            expect(screen.queryByRole('button')).toBeNull();
        },
    );
    it('opens through the keyboard and supports choosing and clearing a filter', async () => {
        render(<Form />);
        await selectOption(screen.getByRole('combobox'), 'Two');
        expect(screen.getByRole('combobox')).toHaveTextContent('Two');
        await selectOption(screen.getByRole('combobox'), 'All');
        expect(screen.getByRole('combobox')).toHaveTextContent('All');
    });
    it('disables the actual trigger and does not change the value', () => {
        const change = vi.fn();
        render(<SelectField aria-label="Filter" value="one" disabled onValueChange={change}><SelectItem value="one">One</SelectItem></SelectField>);
        expect(screen.getByRole('combobox')).toBeDisabled();
        fireEvent.click(screen.getByRole('combobox'));
        expect(change).not.toHaveBeenCalled();
        expect(screen.queryByRole('listbox')).not.toBeInTheDocument();
    });
    it('keeps edited content and nested expansion when collapsed and never submits a form', () => {
        const submit = vi.fn((event: React.FormEvent) => event.preventDefault());
        render(<form onSubmit={submit}><Disclosure title="Advanced"><Input aria-label="Note" defaultValue="" /><Disclosure title="More">Nested content</Disclosure></Disclosure></form>);
        const trigger = screen.getByRole('button', { name: 'Advanced' });
        expect(trigger).toHaveAttribute('aria-expanded', 'false');
        fireEvent.click(trigger);
        fireEvent.change(screen.getByLabelText('Note'), { target: { value: 'Keep this' } });
        fireEvent.click(screen.getByRole('button', { name: 'More' }));
        fireEvent.click(trigger);
        fireEvent.click(trigger);
        expect(screen.getByLabelText('Note')).toHaveValue('Keep this');
        expect(screen.getByRole('button', { name: 'More' })).toHaveAttribute('aria-expanded', 'true');
        expect(submit).not.toHaveBeenCalled();
    });
});
