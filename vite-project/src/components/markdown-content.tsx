import { memo, useMemo } from "react"
import { Link } from "react-router-dom"
import { useTranslation } from "react-i18next"
import { agentSourceHref, agentSourceIdPattern, remarkAgentSources } from "./markdown-source-links"
import ReactMarkdown, { type Components } from "react-markdown"
import remarkGfm from "remark-gfm"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { remarkSecretPlaceholders, SecretChip, withSecretChips } from "./secret-placeholder"

type AgentSourceRef = { source_id: string; source_revision: number }
type MarkdownContentProps = {
    children: string
    className?: string
    disableLinks?: boolean
    agentSources?: readonly AgentSourceRef[]
}

function sameAgentSources(
    left?: readonly AgentSourceRef[],
    right?: readonly AgentSourceRef[],
): boolean {
    if (left === right) return true
    if (!left || !right || left.length !== right.length) return false
    return left.every((item, index) =>
        item.source_id === right[index].source_id
        && item.source_revision === right[index].source_revision,
    )
}

function areMarkdownPropsEqual(prev: MarkdownContentProps, next: MarkdownContentProps): boolean {
    return prev.children === next.children
        && prev.className === next.className
        && prev.disableLinks === next.disableLinks
        && sameAgentSources(prev.agentSources, next.agentSources)
}

const components: Components = {
    h1: ({ children }) => (
        <h1 className="mb-2 mt-3 text-base font-bold first:mt-0">{children}</h1>
    ),
    h2: ({ children }) => (
        <h2 className="mb-2 mt-3 text-sm font-bold first:mt-0">{children}</h2>
    ),
    h3: ({ children }) => (
        <h3 className="mb-1.5 mt-2.5 text-xs font-semibold first:mt-0">{children}</h3>
    ),
    p: ({ children }) => (
        <p className="mb-2 whitespace-pre-wrap last:mb-0">{children}</p>
    ),
    ul: ({ children }) => (
        <ul className="mb-2 list-disc space-y-1 pl-5 last:mb-0">{children}</ul>
    ),
    ol: ({ children }) => (
        <ol className="mb-2 list-decimal space-y-1 pl-5 last:mb-0">{children}</ol>
    ),
    li: ({ children }) => <li className="pl-0.5">{children}</li>,
    blockquote: ({ children }) => (
        <blockquote className="mb-2 border-l-2 border-border pl-2 text-muted-foreground last:mb-0">
            {children}
        </blockquote>
    ),
    hr: () => <hr className="my-3 border-border" />,
    pre: ({ children }) => (
        <pre className="mb-2 overflow-x-auto whitespace-pre rounded bg-muted p-2 text-foreground [&_code]:bg-transparent [&_code]:p-0 text-xs last:mb-0">
            {children}
        </pre>
    ),
    code: ({ children }) => (
        <code className="rounded bg-muted px-1 py-0.5 font-mono text-[0.9em] text-foreground">
            {withSecretChips(children)}
        </code>
    ),
    // Only remarkSecretPlaceholders creates spans: raw HTML is skipped.
    span: ({ children, node }) => {
        const placeholder = node?.properties?.['data-agent-secret']
        return typeof placeholder === 'string' ? <SecretChip placeholder={placeholder} /> : <span>{children}</span>
    },
    table: ({ children }) => (
        <div className="mb-2 rounded border border-border last:mb-0">
            <Table className="text-xs">{children}</Table>
        </div>
    ),
    thead: ({ children }) => <TableHeader className="bg-muted">{children}</TableHeader>,
    tbody: ({ children }) => <TableBody>{children}</TableBody>,
    tr: ({ children }) => <TableRow>{children}</TableRow>,
    th: ({ children }) => (
        <TableHead className="h-auto border-r border-border px-2 py-1.5 last:border-r-0">
            {children}
        </TableHead>
    ),
    td: ({ children }) => (
        <TableCell className="border-r border-border px-2 py-1.5 align-top last:border-r-0">
            {children}
        </TableCell>
    ),
    a: ({ children, ...props }) => (
        <a
            {...props}
            target="_blank"
            rel="noopener noreferrer"
            className="text-primary underline decoration-primary/50 underline-offset-2 hover:opacity-80"
        >
            {children}
        </a>
    ),
    // Never fetch model-supplied image URLs; they can be used as tracking pixels.
    img: ({ alt }) => <span>{alt}</span>,
}

const componentsWithoutLinks: Components = {
    ...components,
    // Some model outputs contain source-like or configuration URLs. Keep their
    // visible label/text, but never make a model-controlled destination clickable.
    a: ({ children }) => <span>{children}</span>,
}

const componentsWithSources: Components = {
    ...componentsWithoutLinks,
    a: ({ children, node }) => {
        const id = node?.properties?.['data-agent-source'];
        const revision = Number(node?.properties?.['data-agent-source-revision']);
        return typeof id === 'string' && agentSourceIdPattern.test(id) && Number.isSafeInteger(revision) && revision > 0
            ? <Link to={agentSourceHref(id, revision)} target="_blank" rel="noopener noreferrer"
                className="break-all text-primary underline underline-offset-2">{children}</Link>
            : <span>{children}</span>;
    },
}

export const MarkdownContent = memo(function MarkdownContent({
    children,
    className = "",
    disableLinks = false,
    agentSources,
}: MarkdownContentProps) {
    const { t } = useTranslation()
    const sourceLabel = t('pages.aiAgent.memory.citationLabel')
    const unavailableLabel = t('pages.aiAgent.memory.citationUnavailable')
    const remarkPlugins = useMemo(
        () => agentSources
            ? [remarkGfm, remarkSecretPlaceholders, [remarkAgentSources, { sources: agentSources, sourceLabel, unavailableLabel }]]
            : [remarkGfm, remarkSecretPlaceholders],
        [agentSources, sourceLabel, unavailableLabel],
    )
    return (
        <div className={`min-w-0 break-words ${className}`}>
            <ReactMarkdown
                remarkPlugins={remarkPlugins as NonNullable<React.ComponentProps<typeof ReactMarkdown>['remarkPlugins']>}
                components={agentSources ? componentsWithSources : disableLinks ? componentsWithoutLinks : components}
                skipHtml
            >
                {children}
            </ReactMarkdown>
        </div>
    )
}, areMarkdownPropsEqual)
