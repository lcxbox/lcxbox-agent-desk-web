import { Outlet } from "react-router-dom";

export function SettingsLayout() {
    return (
        <div className="flex flex-col h-full w-full overflow-hidden">
            <main className="flex-1 overflow-y-auto min-h-0 bg-background rounded-b-lg">
                <Outlet />
            </main>
        </div>
    );
}
