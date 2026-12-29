import { Badge } from "@/components/ui/badge"

export type StepTone = "ready" | "disabled" | "pending"

export function StatusBadge({ tone, label }: { tone: StepTone; label: string }) {
    return (
        <Badge
            variant={tone === "ready" ? "default" : tone === "disabled" ? "secondary" : "outline"}
        >
            {label}
        </Badge>
    )
}
