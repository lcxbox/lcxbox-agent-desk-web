import { Fragment } from "react"
import { ChevronRight } from "lucide-react"
import { useTranslation } from "react-i18next"
import { Link, useMatches } from "react-router-dom"

import {
    Breadcrumb,
    BreadcrumbItem,
    BreadcrumbList,
    BreadcrumbPage,
} from "@/components/ui/breadcrumb"
import { resolveCrumbs } from "./route-crumbs"
import { useNavItems } from "./use-nav-items"

/**
 * The page location in the shell top bar. Parent segments link only to
 * destinations the sidebar offers the current principal, so the breadcrumb
 * never opens an entry point the navigation withholds.
 */
export function ShellBreadcrumb() {
    const { t } = useTranslation()
    const matches = useMatches()
    const { navItems } = useNavItems()
    const items = resolveCrumbs(matches)
    const offered = new Set(navItems.map((item) => item.url))

    return (
        <Breadcrumb aria-label={t("menu.breadcrumb")} className="min-w-0">
            <BreadcrumbList className="flex-nowrap">
                {items.map((crumb, index) => {
                    const label = t(crumb.titleKey)
                    const last = index === items.length - 1
                    return (
                        <Fragment key={`${index}:${crumb.titleKey}`}>
                            {index > 0 && (
                                <li role="presentation" aria-hidden="true" className="shrink-0">
                                    <ChevronRight className="h-3.5 w-3.5" />
                                </li>
                            )}
                            <BreadcrumbItem className={last ? "min-w-0" : "shrink-0"}>
                                {last ? (
                                    <BreadcrumbPage className="truncate">{label}</BreadcrumbPage>
                                ) : crumb.to && offered.has(crumb.to) ? (
                                    <Link to={crumb.to} className="transition-colors hover:text-foreground">
                                        {label}
                                    </Link>
                                ) : (
                                    <span>{label}</span>
                                )}
                            </BreadcrumbItem>
                        </Fragment>
                    )
                })}
            </BreadcrumbList>
        </Breadcrumb>
    )
}
