import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo";
import { canOpenSetting } from "./settings-access";
import { Navigate, Outlet, useLocation } from "react-router-dom";

export function SettingsLayout() {
    const { pathname } = useLocation();
    const serverInfo = useQueryServerInfo().data?.data;
    if (!serverInfo) return null;
    const page = pathname.replace(/\/+$/, "").split("/").pop()?.toLowerCase() ?? "";
    if (!canOpenSetting(serverInfo, page === "system" ? "" : page)) {
        return <Navigate to={page === "system" ? "/" : "/system"} replace />;
    }
    return (
        <div className="flex flex-col h-full w-full overflow-hidden">
            <main className="flex-1 overflow-y-auto min-h-0 bg-background rounded-b-lg">
                <Outlet />
            </main>
        </div>
    );
}
