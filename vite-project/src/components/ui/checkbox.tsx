"use client"

import * as React from "react"
import * as CheckboxPrimitive from "@radix-ui/react-checkbox"
import { Check } from "lucide-react"

import { cn } from "@/lib/utils"

const checkboxStyle = "peer h-4 w-4 shrink-0 rounded-sm border border-primary ring-offset-background focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 disabled:cursor-not-allowed disabled:opacity-50 data-[state=checked]:bg-primary data-[state=checked]:text-primary-foreground"

// Markdown task states are content, including in file previews that prohibit buttons.
function TaskCheckbox({ checked = false }: { checked?: boolean }) {
    return (
        <span role="checkbox" aria-checked={checked} aria-readonly="true" aria-disabled="true"
            data-state={checked ? "checked" : "unchecked"}
            className={cn(checkboxStyle, "mr-1 inline-flex items-center justify-center align-middle opacity-60")}>
            {checked && <Check className="size-4" aria-hidden="true" />}
        </span>
    )
}

const Checkbox = React.forwardRef<
    React.ElementRef<typeof CheckboxPrimitive.Root>,
    React.ComponentPropsWithoutRef<typeof CheckboxPrimitive.Root>
>(({ className, ...props }, ref) => (
    <CheckboxPrimitive.Root
        ref={ref}
        className={cn(
            checkboxStyle,
            className
        )}
        {...props}
    >
        <CheckboxPrimitive.Indicator
            className={cn("flex items-center justify-center text-current")}
        >
            <Check className="h-4 w-4" />
        </CheckboxPrimitive.Indicator>
    </CheckboxPrimitive.Root>
))
Checkbox.displayName = CheckboxPrimitive.Root.displayName

export { Checkbox, TaskCheckbox }
