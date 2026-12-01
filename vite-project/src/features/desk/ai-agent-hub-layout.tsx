import type { ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { ArrowLeft } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { useShellHeader } from '@/features/layout/shell-header';

export function AiAgentHubLayout({ children }: { children: ReactNode }) {
    const { t } = useTranslation();
    // The shell breadcrumb already links back to the AI agent overview.
    const breadcrumbLinksBack = useShellHeader()?.showsPageTitle ?? false;

    return <section className="mx-auto w-full max-w-6xl space-y-4 p-6">
        {!breadcrumbLinksBack && <Button variant="ghost" size="sm" className="gap-2" asChild>
            <Link to="/ai-agent">
                <ArrowLeft className="h-4 w-4" aria-hidden="true" />
                {t('pages.aiAgent.backToOverview')}
            </Link>
        </Button>}
        {children}
    </section>;
}
