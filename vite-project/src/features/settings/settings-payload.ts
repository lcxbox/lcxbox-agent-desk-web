import type { FieldValues, UseFormReturn } from "react-hook-form"

/** Compare with the snapshot that initialized this draft, never a later refresh. */
export function changedFields<T extends object>(initial: Partial<T>, values: T): Partial<T> {
    const patch: Partial<T> = {}
    for (const key of Object.keys(values) as (keyof T)[]) {
        if (JSON.stringify(values[key]) !== JSON.stringify(initial[key])) patch[key] = values[key]
    }
    return patch
}

// A returned-to-original value is still an edit if the pending save changed it.
export function markSaved<T extends FieldValues>(form: UseFormReturn<T>, submitted: T) {
    const current = form.getValues()
    form.reset(submitted)
    if (Object.keys(changedFields(submitted, current)).length) {
        form.reset(current, { keepDefaultValues: true })
    }
}
