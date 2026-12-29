import { getSpeechGateway, updateSpeechGateway } from '@/services/clients';
import { SpeechGatewayForm, type SpeechGatewaySettingsApi } from './speech-gateway-form';

const api: SpeechGatewaySettingsApi = {
    async load() {
        const result = await getSpeechGateway();
        if (!result.success || !result.data) throw new Error('Speech gateway unavailable');
        return result.data;
    },
    async save(update) {
        const result = await updateSpeechGateway(update);
        if (!result.success || !result.data) throw new Error('Speech gateway save failed');
        return result.data;
    },
};

export function SpeechGatewaySettings() {
    return <SpeechGatewayForm api={api} />;
}
