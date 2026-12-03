import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { formatRunDuration } from '@/lib/local-time';

/** How long a background service has run, updated every second. */
export function AgentRunDuration({ since }: { since: string }) {
    const { t } = useTranslation();
    const [now, setNow] = useState(() => Date.now());
    useEffect(() => {
        const timer = window.setInterval(() => setNow(Date.now()), 1000);
        return () => window.clearInterval(timer);
    }, []);
    return <>{t('pages.aiAgent.backgroundRunningFor', { duration: formatRunDuration(since, now) })}</>;
}
