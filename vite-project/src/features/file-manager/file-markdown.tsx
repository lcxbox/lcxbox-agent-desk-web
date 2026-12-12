import { memo } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { fileMarkdownComponents } from '@/components/markdown-content';
import { MAX_TABLE_CELLS } from './text-preview-data';

type MarkdownNode = { type: string; children?: MarkdownNode[]; align?: unknown[] };

// GFM pads each sparse row to the header width during HTML conversion.
function limitMarkdown() {
    return (tree: MarkdownNode) => {
        let nodes = 0;
        let cells = 0;
        function visit(node: MarkdownNode, depth: number) {
            if (++nodes > 12000 || depth > 64) throw new RangeError();
            if (node.type === 'table' && node.children) {
                cells += node.children.length * (node.align?.length ?? node.children[0]?.children?.length ?? 0);
                if (cells > MAX_TABLE_CELLS) throw new RangeError();
            }
            for (const child of node.children ?? []) visit(child, depth + 1);
        }
        visit(tree, 0);
    };
}

export default memo(function FileMarkdown({ text }: { text: string }) {
    return <article className="mx-auto max-w-3xl break-words px-5 py-6 text-sm leading-7 sm:px-9
        [&_h1]:mb-4 [&_h1]:border-b [&_h1]:pb-3 [&_h1]:text-2xl [&_h2]:mb-3 [&_h2]:mt-6 [&_h2]:text-xl
        [&_h3]:mt-5 [&_h3]:text-base [&_h4]:font-semibold [&_h5]:font-semibold [&_h6]:font-semibold
        [&_p]:mb-3 [&_p]:whitespace-normal [&_pre]:rounded-lg [&_pre]:p-4 [&_pre]:leading-5
        [&_blockquote]:border-primary/50 [&_blockquote]:pl-4 [&_table]:text-sm">
        <ReactMarkdown skipHtml remarkPlugins={[remarkGfm, limitMarkdown]} components={fileMarkdownComponents}>
            {text}
        </ReactMarkdown>
    </article>;
});
