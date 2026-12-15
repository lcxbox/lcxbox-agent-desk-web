import { useTranslation } from "react-i18next"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"

interface DefaultSwitchProps {
    value: boolean | null
    label: string
    settingField?: string
    onChange: (value: boolean | null) => void
    disabled?: boolean
    defaultValue?: boolean
    defaultLabel?: string
}

export function DefaultSwitch({ settingField, value, onChange, label, disabled, defaultValue, defaultLabel }: DefaultSwitchProps) {
    const { t } = useTranslation()
    const enabled = t("settings.choice.on")
    const off = t("settings.choice.off")
    const inherit = defaultLabel ?? (defaultValue == null
        ? t("settings.choice.default")
        : t("settings.choice.effective", { value: defaultValue ? enabled : off }))
    return (
        <Select value={value == null ? "default" : String(value)} disabled={disabled}
            onValueChange={next => {
                // Radix can emit an empty native form value while its options mount.
                if (next === "default") onChange(null)
                if (next === "true" || next === "false") onChange(next === "true")
            }}>
            <SelectTrigger data-setting-field={settingField} className="w-auto min-w-32" aria-label={label}><SelectValue /></SelectTrigger>
            <SelectContent>
                <SelectItem value="default">{inherit}</SelectItem>
                <SelectItem value="true">{enabled}</SelectItem>
                <SelectItem value="false">{off}</SelectItem>
            </SelectContent>
        </Select>
    )
}
