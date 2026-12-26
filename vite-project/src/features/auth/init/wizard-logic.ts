// Pure logic for the minimal pre-login initialization page.

export type InitRequirementsState = {
    loading: boolean
    error: boolean
    bootstrapTokenRequired: boolean
}

/** Fail-closed gate while initialization requirements are unavailable. */
export function isAccountStepValid(
    accountFieldsValid: boolean,
    requirements: InitRequirementsState,
    bootstrapToken: string,
): boolean {
    if (requirements.loading || requirements.error) return false
    if (requirements.bootstrapTokenRequired && bootstrapToken.trim().length === 0) return false
    return accountFieldsValid
}
