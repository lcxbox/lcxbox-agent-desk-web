import * as z from "zod"
import type { useTranslation } from "react-i18next"

/**
 * `IP:port`, with IPv6 literals in brackets — the same shape the server binds
 * and advertises. Checked before submit so values rejected at startup are
 * caught inline while editing.
 */
export const SOCKET_ADDRESS = /^(\[[0-9a-fA-F:.]+\]|[0-9]{1,3}(\.[0-9]{1,3}){3}):([0-9]{1,5})$/

export function parsePort(address: string): number | null {
    const match = SOCKET_ADDRESS.exec(address)
    if (!match) return null
    const port = Number(match[3])
    return port <= 65535 ? port : null
}

export type TranslateFn = ReturnType<typeof useTranslation>["t"]

/** Shared Zod schema for TURN relay configuration used by both TurnSettings and SetupWizard. */
export const makeTurnSettingsSchema = (t: TranslateFn) =>
    z
        .object({
            realm: z.string().min(1, t("pages.turn.settings.validation.realmRequired")),
            interfaces: z.array(
                z.object({
                    transport: z.enum(["tcp", "udp"]),
                    listen: z
                        .string()
                        .refine((value) => parsePort(value) !== null, {
                            message: t("pages.turn.settings.validation.addressFormat"),
                        }),
                    external: z.string().refine(
                        (value) => {
                            const port = parsePort(value)
                            // A wildcard address or port zero names nothing a peer can dial.
                            return port !== null && port !== 0 && !/^(\[::\]|0\.0\.0\.0):/.test(value)
                        },
                        { message: t("pages.turn.settings.validation.externalDialable") },
                    ),
                }),
            ),
            enable_turn: z.boolean(),
            relay_min_port: z.number().int().min(1).max(65535),
            relay_max_port: z.number().int().min(1).max(65535),
        })
        .refine((values) => values.relay_min_port <= values.relay_max_port, {
            path: ["relay_max_port"],
            message: t("pages.turn.settings.validation.portRangeOrder"),
        })

export type TurnSettingsFormValues = z.infer<ReturnType<typeof makeTurnSettingsSchema>>
