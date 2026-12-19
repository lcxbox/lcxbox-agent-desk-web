import type { ComponentProps } from 'react';
import { useTranslation } from 'react-i18next';
import { CodeBlock } from '@/components/code-block';
import { SecretText } from '@/components/secret-placeholder';
import { Button } from '@/components/ui/button';

const renderAgentText = (text: string, index?: number) => text.includes('<secret:') ? <SecretText key={index} text={text} /> : text;

export function AgentCodeBlock(props: Pick<ComponentProps<typeof CodeBlock>, 'text' | 'label' | 'format' | 'testId' | 'headerActions'>) {
    return <CodeBlock {...props} renderText={renderAgentText} />;
}

export function AgentOutputViewToggle({ view, onToggle }: { view: 'model' | 'raw'; onToggle: () => void }) {
    const { t } = useTranslation();
    const label = t(`pages.aiAgent.toolCall.${view === 'model' ? 'rawView' : 'modelView'}`);
    return <Button type="button" variant="ghost" size="sm" className="agent-detail-icon h-7 px-2 text-xs"
        aria-pressed={view === 'raw'} title={label} onClick={onToggle}>{label}</Button>;
}
