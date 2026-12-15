import { createContext, useContext } from 'react';

export const ActiveSetting = createContext<string | undefined>(undefined);

// Object selection is always explicit. Only focus fields in the dialog the user opened.
export function useSettingDialogFocus(kind: 'model' | 'model_provider') {
    const key = useContext(ActiveSetting);
    return (event: Event) => {
        if (!key || !(event.target instanceof HTMLElement)) return;
        if (!key.startsWith(kind + '.') && !(kind === 'model' && key.startsWith('request_options.'))) return;
        if (focusField(event.target, key)) event.preventDefault();
    };
}

// Match the complete path before falling back to a form field within this group.
export function focusField(root: HTMLElement, key: string) {
    const name = key.split('.').pop()!;
    const camel = name.replace(/_([a-z])/g, (_, c: string) => c.toUpperCase());
    const targets = Array.from(root.querySelectorAll<HTMLElement>('[data-setting-key],[data-setting-keys],[data-setting-object],[data-setting-field],[name],[id]'));
    const object = key.startsWith('request_options.') ? 'model'
        : key === 'model_providers' || key === 'ai.providers' ? 'model_provider' : key.split('.')[0];
    const target = targets.find(e => e.dataset.settingKey === key)
        ?? targets.find(e => e.dataset.settingKeys?.split(' ').includes(key))
        ?? targets.find(e => [name, camel].includes(e.dataset.settingField ?? ''))
        ?? targets.find(e => [name, camel].includes(e.getAttribute('name') ?? '') || [name, camel].includes(e.id))
        ?? (key.includes('request_options') ? targets.find(e => e.dataset.settingField === 'request_options_text') : undefined)
        ?? targets.find(e => e.dataset.settingObject === object);
    if (!target) return false;

    // Disclosure content stays mounted while closed. Open it from the outside in.
    const triggers: HTMLElement[] = [];
    for (let parent = target.parentElement; parent && parent !== root; parent = parent.parentElement) {
        if (parent.dataset.slot !== 'disclosure') continue;
        const trigger = parent.querySelector<HTMLElement>(':scope > button[aria-expanded="false"]');
        if (trigger) triggers.unshift(trigger);
    }
    if (triggers.length) {
        triggers[0].click();
        return false;
    }
    const control = 'input:not([type=hidden]):enabled, textarea:enabled, select:enabled, button:enabled, [tabindex="0"]';
    const input = target.matches(control) ? target : target.querySelector<HTMLElement>(control);
    if (!input && target.matches(':disabled')) return false;
    if (!input && !target.hasAttribute('tabindex')) target.tabIndex = -1;
    (input ?? target).focus({ preventScroll: true });
    target.scrollIntoView?.({ block: 'center' });
    return true;
}
