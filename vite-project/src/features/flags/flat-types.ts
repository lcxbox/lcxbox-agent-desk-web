import type { TFunction } from 'i18next';
import type { CatalogEntry } from '@/services/types';

export type Scalar = string | number | boolean | null;
export type Item = Record<string, Scalar>;
export type Value = Scalar | Item[];
export type Choice = { value: Scalar; label: string; disabled?: boolean };
export type Column = {
    name: string; label: string;
    kind: 'select' | 'number' | 'text' | 'password' | 'textarea';
    choices?: Choice[];
    min?: number; max?: number; step?: number; required?: boolean; readOnly?: boolean;
    placeholder?: string;
};
export type FlatField = {
    kind: Column['kind'] | 'list';
    value: Value;
    label?: string;
    hint?: string;
    // A provided defaultLabel allows reset by submitting null, even for lists.
    defaultLabel?: string;
    choices?: Choice[];
    min?: number; max?: number; step?: number; required?: boolean;
    draftScope?: string;
    configured?: boolean; // Passwords never expose their value.
    disabled?: boolean;
    invalid?: boolean;
    columns?: Column[];
    newItem?: Item;
    fixed?: boolean; // No add/remove controls.
    objects?: { id: string; label: string; field: FlatField }[];
    parent?: { group: string; choices: { id: string; label: string }[] };
    objectGroup?: string;
    validate?: (value: Value) => string | undefined;
    confirm?: string | ((value: Value) => string | undefined);
    save?: (value: Value, requestConfirm: (message: string) => Promise<boolean>) => Promise<unknown>;
};
export type Fields = Record<string, FlatField>;
export type FlatSource = {
    id: string;
    manual?: boolean;
    refresh?: string[];
    load: (signal: AbortSignal) => Promise<Fields>;
};
export type FlatContext = {
    t: TFunction; scope: string; identity: string; org?: number; user?: number; selected?: Record<string, string>;
};
export type Resolver = (entry: CatalogEntry, ctx: FlatContext) => FlatSource | undefined;

export function flatSettingsKey(identity: string, source: string, language: string, access: CatalogEntry['access']) {
    return ['flat-settings', identity, source, language, access];
}

// Only localized client-side validation errors can be displayed verbatim.
export class FlatInputError extends Error {}
