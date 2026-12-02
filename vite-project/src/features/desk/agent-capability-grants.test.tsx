import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { CapabilityGrantDto } from '@/services/types';
import { AgentCapabilityGrants } from './agent-capability-grants';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));

const future = Date.now() + 60_000;
const grant = (overrides: Partial<CapabilityGrantDto>): CapabilityGrantDto => ({
    grantId: 'grant-active', providerId: 'system.command', capabilityId: 'exec', toolName: 'exec_command',
    riskTier: 'high', resourceScope: [], operationScope: [], remainingUses: 1,
    expiresAtUnixMs: future, revokedAtUnixMs: null, revokedReason: null,
    ...overrides,
} as unknown as CapabilityGrantDto);

describe('capability grants', () => {
    it('renders nothing without grants', () => {
        const { container } = render(<AgentCapabilityGrants grants={[]} canRevoke revoking={null} onRevoke={vi.fn()} />);
        expect(container).toBeEmptyDOMElement();
    });

    it('shows each grant state and revokes only active grants', () => {
        const onRevoke = vi.fn().mockResolvedValue(true);
        render(<AgentCapabilityGrants canRevoke revoking={null} onRevoke={onRevoke} grants={[
            grant({}),
            grant({ grantId: 'grant-revoked', revokedAtUnixMs: 1, revokedReason: 'owner revoked' }),
            grant({ grantId: 'grant-expired', expiresAtUnixMs: 1 }),
            grant({ grantId: 'grant-used', remainingUses: 0 }),
        ]} />);
        for (const state of ['active', 'revoked', 'expired', 'exhausted']) {
            expect(screen.getByText(`pages.aiAgent.grantState.${state}`)).toBeInTheDocument();
        }
        expect(screen.getByText('owner revoked')).toBeInTheDocument();
        const revoke = screen.getAllByRole('button', { name: /pages.aiAgent.grantRevoke/ });
        expect(revoke).toHaveLength(1);
        fireEvent.click(revoke[0]);
        expect(onRevoke).toHaveBeenCalledWith('grant-active');
    });

    it('disables revocation while one is in progress or when the host does not allow it', () => {
        const { rerender } = render(<AgentCapabilityGrants grants={[grant({})]} canRevoke revoking="other" onRevoke={vi.fn()} />);
        expect(screen.getByRole('button', { name: /pages.aiAgent.grantRevoke/ })).toBeDisabled();
        rerender(<AgentCapabilityGrants grants={[grant({})]} canRevoke={false} revoking={null} onRevoke={vi.fn()} />);
        expect(screen.queryByRole('button', { name: /pages.aiAgent.grantRevoke/ })).not.toBeInTheDocument();
    });
});
