import * as React from "react"
import { CalendarDays, ChevronDown, ChevronUp, Clock3 } from "lucide-react"
import { useTranslation } from "react-i18next"

import { cn } from "@/lib/utils"
import { Button } from "./button"

const inputStyle = "flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-base shadow-sm transition-colors file:border-0 file:bg-transparent file:text-sm file:font-medium file:text-foreground placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 md:text-sm"

type InputProps = React.ComponentPropsWithoutRef<"input">

const NumericInput = React.forwardRef<HTMLInputElement, InputProps>(
  ({ className, ...props }, ref) => {
    const { t } = useTranslation()
    const input = React.useRef<HTMLInputElement>(null)
    React.useImperativeHandle(ref, () => input.current!, [])
    const value = props.value
    const label = props["aria-label"] || t("component.input.value")

    function adjust(up: boolean) {
      const el = input.current!
      el.focus({ preventScroll: true })
      const before = el.value
      if (up) el.stepUp()
      else el.stepDown()
      // stepUp/stepDown apply native bounds and precision but do not emit an input event.
      if (before !== el.value) el.dispatchEvent(new Event("input", { bubbles: true }))
    }

    return (
      <span className={cn("relative flex h-9 w-full min-w-0", className)}>
        <input {...props} ref={input} className={cn(inputStyle,
          "h-full min-w-0 pr-9 text-foreground [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none"
        )} />
        <span className="absolute inset-y-px right-px grid w-7 grid-rows-2 overflow-hidden rounded-r-[calc(var(--radius)-1px)] border-l border-input text-muted-foreground">
          {[true, false].map(up => {
            const Icon = up ? ChevronUp : ChevronDown
            const bound = up ? props.max : props.min
            const atLimit = value != null && value !== "" && bound != null &&
              (up ? Number(value) >= Number(bound) : Number(value) <= Number(bound))
            return (
              <Button key={up ? "up" : "down"} type="button" variant="ghost" size="icon" tabIndex={-1}
                aria-label={t(up ? "component.input.increase" : "component.input.decrease", { label })}
                className="h-full w-full rounded-none active:bg-primary/15 active:text-primary [&_svg]:size-3.5"
                disabled={props.disabled || props.readOnly || atLimit}
                onMouseDown={event => event.preventDefault()} onClick={() => adjust(up)}>
                <Icon aria-hidden="true" />
              </Button>
            )
          })}
        </span>
      </span>
    )
  }
)
NumericInput.displayName = "NumericInput"

const Input = React.forwardRef<HTMLInputElement, InputProps>(
  ({ className, type, ...props }, ref) => {
    if (type === "number" && props.step !== "any") {
      return <NumericInput type={type} ref={ref} className={className} {...props} />
    }
    if (type === "date" || type === "time" || type === "datetime-local") {
      const Icon = type === "time" ? Clock3 : CalendarDays
      // Keep the browser's picker and hit target. Only replace the icon where it is exposed.
      return (
        <span className={cn("relative flex w-full min-w-0 items-center", className)}>
          <input {...props} type={type} ref={ref} className={cn(inputStyle,
            "peer min-w-0 dark:[color-scheme:dark] [&::-webkit-calendar-picker-indicator]:m-0 [&::-webkit-calendar-picker-indicator]:size-4 [&::-webkit-calendar-picker-indicator]:cursor-pointer [&::-webkit-calendar-picker-indicator]:p-0 [&::-webkit-calendar-picker-indicator]:opacity-0"
          )} />
          <Icon aria-hidden="true" className="pointer-events-none absolute right-3 hidden size-4 text-muted-foreground peer-disabled:opacity-50 supports-[selector(input::-webkit-calendar-picker-indicator)]:block" />
        </span>
      )
    }
    return <input type={type} className={cn(inputStyle, className)} ref={ref} {...props} />
  }
)
Input.displayName = "Input"

export { Input }
