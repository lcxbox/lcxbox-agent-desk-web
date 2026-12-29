import { Outlet } from 'react-router-dom';
import { FiniteTargetBoundary } from './device-target-context';
import DeskSession from './desk-session';
import TerminalSessionLauncher from '@/features/terminal/terminal-session-launcher';

export default function FiniteDeviceTarget() {
    // Anonymous OSS grants are bound to the server's private code-session cookie.
    return <div className="h-screen bg-background text-foreground"><FiniteTargetBoundary accountKey="code-session">
        <Outlet />
    </FiniteTargetBoundary></div>;
}

export function FiniteDeskSession() {
    return <DeskSession showAgent={false} agentFeatureProfile={null} preferenceOwnerKey={null} />;
}

export function FiniteTerminalSession() {
    return <TerminalSessionLauncher agentFeatureProfile={null} />;
}
