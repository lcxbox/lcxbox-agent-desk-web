import { useMemo } from "react"

import { useQueryServerInfo } from "@/services/hooks/systemController/useQueryServerInfo"
import { useGetCurrentUser } from "@/services/hooks/userController/useGetCurrentUser"
import { buildNavItems } from "@/features/layout/sidebar-nav"

/**
 * The navigation entries offered to the signed-in principal, shared by the
 * sidebar and the top-bar breadcrumb so both expose the same destinations.
 * Empty until both the current user and the server info have loaded, so no
 * entry the final mode would withhold is ever shown in between.
 */
export function useNavItems() {
    const { data: serverInfoResp } = useQueryServerInfo()
    const { data: userResp } = useGetCurrentUser()
    const serverInfo = serverInfoResp?.data
    const user = userResp?.data

    const navItems = useMemo(() => {
        if (!user || !serverInfo) return []
        return buildNavItems({
            access: user.access,
            targetConnectionId: user.target_connection_id,
            startupMode: serverInfo.startup_mode,
        })
    }, [user, serverInfo])

    return { navItems, serverInfo, user }
}
