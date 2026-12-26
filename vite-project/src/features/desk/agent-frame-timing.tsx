import { useTranslation } from 'react-i18next';
import type { AiAgentVisualEvidence } from './ai-agent-event';

export function AgentFrameTiming({ frame }: { frame: AiAgentVisualEvidence['frame_observation'] }) {
    const { t } = useTranslation();
    if (!frame) return null;
    const valid = Number.isSafeInteger(frame.received_at_unix_ms) && frame.received_at_unix_ms > 0
        && Number.isSafeInteger(frame.receipt_age_ms) && frame.receipt_age_ms >= 0
        && (frame.source_timestamp_ns == null || (Number.isInteger(frame.source_timestamp_ns) && frame.source_timestamp_ns >= 0))
        && ['latest_observed', 'fresh', 'unchanged_verified'].includes(frame.freshness);
    if (!valid) {
        return <div className="px-2 py-1 text-xs text-muted-foreground">
            <p>{t('pages.aiAgent.observation.unavailable')}</p>
        </div>;
    }
    if (frame.freshness !== 'latest_observed') return null;
    return <div className="px-2 py-1 text-xs text-muted-foreground">
        <p>{frame.receipt_age_ms > 0
            ? t('pages.aiAgent.observation.latestObservedWithAge', { age: frame.receipt_age_ms })
            : t('pages.aiAgent.observation.latestObserved')}</p>
    </div>;
}
