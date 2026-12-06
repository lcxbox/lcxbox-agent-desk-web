import type { ComponentProps } from 'react';
import { CodeBlock } from '@/components/code-block';
import { SecretText } from '@/components/secret-placeholder';

const renderAgentText = (text: string, index?: number) => text.includes('<secret:') ? <SecretText key={index} text={text} /> : text;

export function AgentCodeBlock(props: Pick<ComponentProps<typeof CodeBlock>, 'text' | 'label' | 'format' | 'testId'>) {
    return <CodeBlock {...props} renderText={renderAgentText} />;
}
