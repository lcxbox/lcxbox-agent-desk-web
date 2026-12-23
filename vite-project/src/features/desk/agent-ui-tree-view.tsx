import { ChevronDown, ChevronRight } from 'lucide-react';
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';
import { Disclosure } from '@/components/ui/disclosure';
import { cn } from '@/lib/utils';
import { record, uiTree, type UiBranch, type UiRecord } from './agent-ui-tree';

const roles: Record<string, string> = {
    application: 'application', window: 'window', button: 'button', textbox: 'text',
    textfield: 'text', textarea: 'text', text: 'text', statictext: 'text',
    checkbox: 'checkbox', radiobutton: 'radio', combobox: 'combo',
    scrollarea: 'scrollArea', scrollbar: 'scrollBar', menu: 'menu', menuitem: 'menuItem',
    group: 'group', list: 'list', row: 'row', table: 'table', tab: 'tab', slider: 'slider',
    popover: 'popover', dialog: 'dialog', sheet: 'sheet', grid: 'grid', tree: 'tree', outline: 'tree',
};
const knownActions = ['invoke', 'select', 'focus', 'toggle', 'set_value', 'set_range_value', 'set_expanded', 'scroll'];

function applicationState(value: unknown) {
    if (value === 'foreground') return 'stateForeground';
    if (value === 'background' || value === 'hidden') return value;
}

function Branch({ item, depth, ui }: { item: UiBranch; depth: number; ui: UiRecord }) {
    const { t } = useTranslation();
    const label = (name: string, options?: Record<string, unknown>) => t(`pages.aiAgent.observation.${name}`, options);
    const [expanded, setExpanded] = useState(depth === 0 || item.hasFocus);
    const { node, children, kind } = item;
    const scope = kind === 'scope';
    const adapter = record(ui.adapter).kind;
    const supportsMissingEnabled = adapter === 'macos_accessibility' || adapter === 'windows_uia';
    const role = typeof node.role === 'string' ? node.role.toLowerCase().replace(/^ax/, '').replace(/[_\s-]/g, '') : '';
    const enabled = node.enabled;
    const protectedControl = node.is_protected !== false;
    const eligible = !scope && !protectedControl && (enabled === 'enabled' || (enabled === 'unsupported' && supportsMissingEnabled));
    const actions = eligible && Array.isArray(node.supported_actions) ? node.supported_actions.filter((action): action is string => typeof action === 'string' && knownActions.includes(action)) : [];
    const states: string[] = [];
    const focused = !scope && node.focused === true;
    if (scope) states.push(label('scope'));
    if (kind === 'focus') states.push(label('extraFocus'));
    if (!scope && typeof node.focused === 'boolean') states.push(label(node.focused ? 'focused' : 'notFocused'));
    if (!scope && typeof node.selected === 'boolean') states.push(label(node.selected ? 'selected' : 'notSelected'));
    if (!scope && typeof node.toggle_state === 'boolean') states.push(label(node.toggle_state ? 'on' : 'off'));
    if (!scope && !protectedControl) {
        const range = record(node.range);
        if ([range.value, range.minimum, range.maximum].every(Number.isFinite)) {
            states.push(label('numericValue', { value: range.value, min: range.minimum, max: range.maximum }));
            if (range.read_only === true) states.push(label('readOnly'));
        }
        if (typeof node.expansion === 'string' && ['collapsed', 'expanded', 'partially_expanded', 'leaf'].includes(node.expansion)) {
            states.push(label(`expansion.${node.expansion}`));
        }
    }
    if (focused && !protectedControl) {
        if (typeof node.editable === 'boolean') states.push(label(node.editable ? 'editable' : 'readOnly'));
        if (node.text_selection === 'caret' || node.text_selection === 'range') states.push(label(node.text_selection));
    }
    if (!scope && enabled === 'unknown' && role !== 'application' && role !== 'window') states.push(label('enabledUnknown'));
    if (!scope && enabled === 'disabled') states.push(label('disabled'));
    if (!scope && typeof node.collapsed_children === 'number' && node.collapsed_children > 0) {
        states.push(label('collapsed', { count: node.collapsed_children }));
    }
    const app = applicationState(node.application_state);
    if (app) states.push(label(app));
    const roleLabel = Object.hasOwn(roles, role)
        ? label(`role.${roles[role]}`) : scope && typeof node.role === 'string' ? node.role : label('role.control');
    const name = typeof node.name === 'string' && node.name.trim() ? node.name : label('unnamed');
    const path = Array.isArray(node.ancestor_path) ? node.ancestor_path.filter(text => typeof text === 'string').join(' / ') : '';
    const Chevron = expanded ? ChevronDown : ChevronRight;
    return <li className="min-w-0">
        <div className={cn('rounded-md border p-2 [overflow-wrap:anywhere]', focused && 'border-primary bg-primary/10')}>
            {path && <p className="mb-1 text-xs text-muted-foreground">{path}</p>}
            <div className="flex min-w-0 items-start gap-1">
                {children.length > 0 && <Button variant="unstyled" type="button" aria-expanded={expanded}
                    aria-label={label(expanded ? 'collapseBranch' : 'expandBranch', { name })}
                    onClick={() => setExpanded(value => !value)}
                    className="flex size-7 shrink-0 items-center justify-center rounded hover:bg-muted">
                    <Chevron className="size-4" aria-hidden="true" />
                </Button>}
                <div className="min-w-0 flex-1 space-y-1">
                    <p className="font-medium">{name}
                        <span className="ml-2 text-xs font-normal text-muted-foreground">{roleLabel}</span>
                    </p>
                    {!scope && (protectedControl ? <p>{label('protected')}</p> : typeof node.value === 'string' && node.value !== '' && <p className="whitespace-pre-wrap">{label('value', { value: node.value })}</p>)}
                    {states.length > 0 && <p className="flex flex-wrap gap-x-2 text-xs text-muted-foreground">
                        {states.map(state => <span key={state}>{state}</span>)}
                    </p>}
                    {!expanded && children.some(child => child.hasFocus) && <p className="text-xs text-primary">{label('containsFocus')}</p>}
                    {actions.length > 0 && <p className="text-xs text-muted-foreground">{label('actions', { value: actions.map(action => label(`action.${action}`)).join(' / ') })}</p>}
                </div>
            </div>
        </div>
        {children.length > 0 && <ul hidden={!expanded} className={cn('mt-1 space-y-1', depth < 5 && 'ml-1 border-l pl-2')}>
            {children.map(child => <Branch key={child.index} item={child} depth={depth + 1} ui={ui} />)}
        </ul>}
    </li>;
}

export function AgentUiTreeView({ ui }: { ui: UiRecord }) {
    const { t } = useTranslation();
    const { roots, count } = useMemo(() => uiTree(ui), [ui]);
    const app = applicationState(ui.application_state);
    return <div className="min-w-0 space-y-2">
        <p className="flex flex-wrap gap-2">
            <span>{t('pages.aiAgent.observation.count', { count })}</span>
            {app && <span>{t(`pages.aiAgent.observation.${app}`)}</span>}
        </p>
        {ui.truncated === true && <p className="text-muted-foreground">{t('pages.aiAgent.observation.truncated')}</p>}
        {count === 0 && !ui.truncated && <p className="text-muted-foreground">
            {t(roots.length ? 'pages.aiAgent.observation.emptyWithFocus' : 'pages.aiAgent.observation.empty')}
        </p>}
        <ul key={typeof ui.snapshot_id === 'string' ? ui.snapshot_id : undefined}
            className="max-h-96 min-w-0 space-y-1 overflow-auto" aria-label={t('pages.aiAgent.observation.controls')}>
            {roots.map(item => <Branch key={item.index} item={item} depth={0} ui={ui} />)}
        </ul>
    </div>;
}

export function ToolUiPreview({ output }: { output: string }) {
    const { t } = useTranslation();
    const ui = useMemo(() => {
        try {
            return record(JSON.parse(output)?.ReadContext?.DesktopUiInspect);
        } catch {
            return null;
        }
    }, [output]);
    if (!ui || !Array.isArray(ui.nodes)) return null;
    return <Disclosure title={t('pages.aiAgent.observation.tree')} defaultOpen className="min-w-0 space-y-2">
        <AgentUiTreeView ui={ui} />
    </Disclosure>;
}
