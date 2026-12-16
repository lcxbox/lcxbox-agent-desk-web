import type { FieldValues, UseFormReturn } from "react-hook-form"

/** Compare with the snapshot that initialized this draft, never a later refresh. */
export function changedFields<T extends object>(initial: Partial<T>, values: T): Partial<T> {
    const patch: Partial<T> = {}
    for (const key of Object.keys(values) as (keyof T)[]) {
        if (JSON.stringify(values[key]) !== JSON.stringify(initial[key])) patch[key] = values[key]
    }
    return patch
}

// Preserve edits made after submit while resetting defaultValues to the server-normalized baseline.
export function markSaved<T extends FieldValues>(
    form: UseFormReturn<T>,
    baseline: T,
    submitted: T = baseline,
) {
    const concurrent = changedFields(submitted, form.getValues())
    form.reset(baseline)
    if (Object.keys(concurrent).length) {
        form.reset({ ...baseline, ...concurrent }, { keepDefaultValues: true })
    }
}
