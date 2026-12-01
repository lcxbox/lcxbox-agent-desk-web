import { Children, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { KeyRound } from 'lucide-react';
import { splitSecretText } from '@/lib/agent-secret-text';

/** An owner secret shown in place of its placeholder; the value is never available here. */
export function SecretChip({ placeholder }: { placeholder: string }) {
    const { t } = useTranslation();
    const label = t('pages.aiAgent.secrets.chip');
    return <span data-secret-placeholder={placeholder} title={placeholder} aria-label={label}
        className="mx-0.5 inline-flex items-center gap-1 whitespace-nowrap rounded border border-primary/30 bg-primary/10 px-1.5 align-baseline font-sans text-[0.85em] font-medium text-primary">
        <KeyRound className="h-3 w-3 shrink-0" aria-hidden="true" />{label}
    </span>;
}

/** Text with every `<secret:…>` placeholder rendered as a chip. */
export function SecretText({ text }: { text: string | null | undefined }) {
    if (!text) return <>{text}</>;
    const parts = splitSecretText(text);
    if (parts.length === 1 && typeof parts[0] === 'string') return <>{text}</>;
    return <>{parts.map((part, index) => typeof part === 'string' ? part
        : <SecretChip key={index} placeholder={part.text} />)}</>;
}

/** Render chips inside string children, leaving elements unchanged. */
export function withSecretChips(children: ReactNode): ReactNode {
    return Children.map(children, child => typeof child === 'string' && child.includes('<secret:')
        ? <SecretText text={child} /> : child);
}

type Node = { type: string; value?: string; url?: string; children?: Node[]; data?: unknown };

const AUTOLINK = /^secret:([a-z2-7]{16})$/;

function chipNode(placeholder: string): Node {
    return { type: 'secretPlaceholder', data: { hName: 'span',
        hProperties: { 'data-agent-secret': placeholder }, hChildren: [{ type: 'text', value: placeholder }] } };
}

/**
 * Markdown parses `<secret:REF>` as an autolink. Turn those, and the same text
 * in plain text runs, into chip nodes before links are rendered.
 */
export function remarkSecretPlaceholders() {
    return (tree: Node) => {
        const visit = (node: Node) => {
            if (!node.children || node.type === 'code' || node.type === 'inlineCode') return;
            node.children = node.children.flatMap(child => {
                if (child.type === 'link' && child.url) {
                    const match = AUTOLINK.exec(child.url);
                    const label = child.children?.length === 1 ? child.children[0].value : undefined;
                    if (match && label === child.url) return [chipNode(`<secret:${match[1]}>`)];
                }
                if (child.type === 'text' && child.value?.includes('<secret:')) {
                    return splitSecretText(child.value).map(part => typeof part === 'string'
                        ? { type: 'text', value: part } : chipNode(part.text));
                }
                visit(child);
                return [child];
            });
        };
        visit(tree);
    };
}
