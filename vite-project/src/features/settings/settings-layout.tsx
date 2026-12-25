import { useMemo } from "react"
import { Navigate, NavLink, Outlet, useLocation, useNavigate } from "react-router-dom"
import { useTranslation } from "react-i18next"
import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo"
import { useGetCurrentUser } from "@/services/hooks/userController/useGetCurrentUser"
import { sessionPath } from "@/features/desk/device-target-paths"
import { SettingsScope } from "@/features/flags/settings-scope"
import {
    Select,
    SelectContent,
    SelectGroup,
    SelectItem,
    SelectLabel,
    SelectTrigger,
    SelectValue,
} from "@/components/ui/select"
import { cn } from "@/lib/utils"
import { canOpenSetting } from "./settings-access"
import { buildSettingsNav } from "./settings-nav"

export function SettingsLayout() {
    const { t } = useTranslation()
    const { pathname } = useLocation()
    const navigate = useNavigate()
    const serverInfo = useQueryServerInfo().data?.data
    const user = useGetCurrentUser().data?.data

    const nav = useMemo(
        () => (serverInfo ? buildSettingsNav(serverInfo) : { groups: [], advancedItem: null }),
        [serverInfo],
    )

    if (!serverInfo || !user) return null
    if (user.access === "device_user") {
        return <Navigate to={user.target_connection_id ? sessionPath(user.target_connection_id) : "/"} replace />
    }
    if (serverInfo.startup_mode === "session-worker") {
        return <Navigate to="/" replace />
    }

    const normalizedPath = pathname.replace(/\/+$/, "")
    const page = normalizedPath.split("/").pop()?.toLowerCase() ?? ""
    const settingKey = page === "system" ? "" : page
    if (!canOpenSetting(serverInfo, settingKey)) {
        const fallback = settingKey === "" || settingKey === "settings" || !canOpenSetting(serverInfo, "settings")
            ? "/"
            : "/system/settings"
        return <Navigate to={fallback} replace />
    }

    const currentUrl = normalizedPath === "/system" ? "/system/settings" : normalizedPath

    return (
        <SettingsScope>
            <div className="flex flex-col md:flex-row h-full w-full overflow-hidden">
                <div className="md:hidden shrink-0 border-b bg-background px-4 py-3">
                    <Select value={currentUrl} onValueChange={(next) => navigate(next)}>
                        <SelectTrigger aria-label={t("menu.settings")}>
                            <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                            {nav.groups.map((group) => (
                                <SelectGroup key={group.id}>
                                    <SelectLabel>{t(group.labelKey)}</SelectLabel>
                                    {group.items.map((item) => (
                                        <SelectItem key={item.to} value={item.to}>
                                            {t(item.labelKey)}
                                        </SelectItem>
                                    ))}
                                </SelectGroup>
                            ))}
                            {nav.advancedItem && (
                                <SelectGroup className="mt-1 border-t pt-1">
                                    <SelectItem value={nav.advancedItem.to}>
                                        {t(nav.advancedItem.labelKey)}
                                    </SelectItem>
                                </SelectGroup>
                            )}
                        </SelectContent>
                    </Select>
                </div>

                <aside
                    aria-label={t("menu.settings")}
                    className="hidden md:flex md:w-56 lg:w-60 shrink-0 flex-col border-r bg-muted/20"
                >
                    <nav className="flex-1 overflow-y-auto px-3 py-4 space-y-5">
                        {nav.groups.map((group) => (
                            <div key={group.id} className="space-y-1">
                                <div className="px-2 pb-1 text-xs font-medium text-muted-foreground">
                                    {t(group.labelKey)}
                                </div>
                                {group.items.map((item) => {
                                    const Icon = item.icon
                                    return (
                                        <NavLink
                                            key={item.to}
                                            to={item.to}
                                            className={({ isActive }) =>
                                                cn(
                                                    "flex items-center gap-2 rounded-md px-2.5 py-1.5 text-sm transition-colors",
                                                    isActive
                                                        ? "bg-primary/10 font-medium text-primary"
                                                        : "text-muted-foreground hover:bg-muted/60 hover:text-foreground",
                                                )
                                            }
                                        >
                                            <Icon className="h-4 w-4 shrink-0" />
                                            <span className="truncate">{t(item.labelKey)}</span>
                                        </NavLink>
                                    )
                                })}
                            </div>
                        ))}
                    </nav>
                    {nav.advancedItem && (() => {
                        const Icon = nav.advancedItem.icon
                        return (
                            <div className="shrink-0 border-t px-3 py-3">
                                <NavLink
                                    to={nav.advancedItem.to}
                                    className={({ isActive }) =>
                                        cn(
                                            "flex items-center gap-2 rounded-md px-2.5 py-1.5 text-sm transition-colors",
                                            isActive
                                                ? "bg-primary/10 font-medium text-primary"
                                                : "text-muted-foreground hover:bg-muted/60 hover:text-foreground",
                                        )
                                    }
                                >
                                    <Icon className="h-4 w-4 shrink-0" />
                                    <span className="truncate">{t(nav.advancedItem.labelKey)}</span>
                                </NavLink>
                            </div>
                        )
                    })()}
                </aside>

                <main className="flex-1 overflow-y-auto min-h-0 bg-background rounded-b-lg">
                    <Outlet />
                </main>
            </div>
        </SettingsScope>
    )
}
