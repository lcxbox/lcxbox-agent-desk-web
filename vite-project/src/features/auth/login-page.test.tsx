import { act, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { MemoryRouter, useLocation } from "react-router-dom"
import { beforeEach, describe, expect, it, vi } from "vitest"
import { RestResponseError } from "@/lib/kubb-client"
import { deskErrorCodeEnum } from "@/services/types"

vi.mock("react-i18next", () =>
    import("@/test-utils/i18n-mock").then((module) => module.reactI18nextMock()),
)
vi.mock("@/components/mode-toggle", () => ({ ModeToggle: () => null }))
vi.mock("@/components/language-toggle", () => ({ LanguageToggle: () => null }))

const tauriLogin = vi.hoisted(() => vi.fn())
vi.mock("@/services/hooks/authController/useLoginTauri", () => ({
    useLoginTauri: () => ({ mutateAsync: tauriLogin }),
}))
const fetchUserInfo = vi.hoisted(() => vi.fn())
const accountLogin = vi.hoisted(() => vi.fn())
vi.mock("@/services/hooks/authController/useLoginAccount", () => ({
    useLoginAccount: () => ({ mutateAsync: accountLogin }),
}))
const redeemCode = vi.hoisted(() => vi.fn())
vi.mock("@/services/hooks/authController/useRedeemCode", () => ({
    useRedeemCode: () => ({ mutateAsync: redeemCode }),
}))
vi.mock("@/services/hooks/userController/useGetCurrentUser", () => ({
    useGetCurrentUser: () => ({ refetch: fetchUserInfo }),
}))
vi.mock("@/services/hooks/systemController/useQueryServerInfo", () => ({
    useQueryServerInfo: () => ({
        data: { data: { initialized: true, startup_mode: "default" } },
        isLoading: false,
    }),
}))
const toast = vi.hoisted(() => vi.fn())
vi.mock("@/hooks/use-toast", () => ({
    useToast: () => ({ toast }),
}))

import LoginPage from "./login-page"

function deferred<T>() {
    let resolve!: (value: T) => void
    const promise = new Promise<T>((resolvePromise) => {
        resolve = resolvePromise
    })
    return { promise, resolve }
}

/**
 * Types into an input the way a browser does: characters beyond `maxLength` are
 * dropped. jsdom does not enforce `maxlength` on programmatic value changes, so
 * the cap is applied here to keep the attribute under test.
 */
function typeIntoInput(input: HTMLInputElement, text: string) {
    const value = input.maxLength >= 0 ? text.slice(0, input.maxLength) : text
    fireEvent.change(input, { target: { value } })
}

function LocationProbe() {
    return <span data-testid="location">{useLocation().pathname}</span>
}

describe("LoginPage Tauri auto-login", () => {
    beforeEach(() => {
        tauriLogin.mockReset()
        fetchUserInfo.mockReset()
        accountLogin.mockReset()
    })

    it("blocks normal login until auto-login, user refresh, and navigation complete", async () => {
        const login = deferred<{ data: { startup_mode: string } }>()
        const currentUser = deferred<unknown>()
        tauriLogin.mockReturnValue(login.promise)
        fetchUserInfo.mockReturnValue(currentUser.promise)
        render(
            <MemoryRouter initialEntries={["/user/login?token=tauri-token"]}>
                <LoginPage />
                <LocationProbe />
            </MemoryRouter>,
        )
        const submit = await screen.findByRole("button", { name: "Signing in…" })
        expect(submit).toBeDisabled()
        expect(submit).toHaveAttribute("aria-busy", "true")

        expect(tauriLogin).toHaveBeenCalledWith({ params: { token: "tauri-token" } })
        act(() => login.resolve({ data: { startup_mode: "default" } }))
        await waitFor(() => expect(fetchUserInfo).toHaveBeenCalledTimes(1))
        expect(submit).toBeDisabled()
        expect(submit).toHaveTextContent("Signing in…")

        act(() => currentUser.resolve({}))
        await waitFor(() => expect(screen.getByTestId("location")).toHaveTextContent("/desk/list"))
        expect(tauriLogin).toHaveBeenCalledTimes(1)
    })

    it("returns to the normal form when the generated mutation rejects a business failure", async () => {
        tauriLogin.mockRejectedValue(new Error("invalid token"))
        render(
            <MemoryRouter initialEntries={["/user/login?token=bad-token"]}>
                <LoginPage />
            </MemoryRouter>,
        )

        await waitFor(() => expect(tauriLogin).toHaveBeenCalledWith({ params: { token: "bad-token" } }))
        await waitFor(() => expect(screen.getByRole("button", { name: "Login" })).toBeEnabled())
    })

    it("disables account login for the server-provided lock duration", async () => {
        const clearInterval = vi.spyOn(window, "clearInterval")
        accountLogin.mockRejectedValue(
            new RestResponseError("locked", deskErrorCodeEnum.ACCOUNT_LOCKED, {
                retry_after_sec: 1,
            }),
        )
        render(
            <MemoryRouter initialEntries={["/user/login"]}>
                <LoginPage />
            </MemoryRouter>,
        )

        fireEvent.change(screen.getByPlaceholderText("Please input your username"), {
            target: { value: "admin" },
        })
        fireEvent.change(screen.getByPlaceholderText("Please input your password"), {
            target: { value: "password" },
        })
        fireEvent.click(screen.getByRole("button", { name: "Login" }))

        await waitFor(() => expect(accountLogin).toHaveBeenCalledTimes(1))
        expect(screen.getByRole("button", { name: "Try again in 1s" })).toBeDisabled()
        await waitFor(() => expect(screen.getByRole("button", { name: "Login" })).toBeEnabled(), {
            timeout: 2500,
        })
        expect(clearInterval).toHaveBeenCalled()
        clearInterval.mockRestore()
    })
})

describe("LoginPage device code", () => {
    beforeEach(() => {
        redeemCode.mockReset()
        toast.mockReset()
    })

    function submitDeviceCode(code: string) {
        render(
            <MemoryRouter initialEntries={["/user/login?tab=device_code"]}>
                <LoginPage />
            </MemoryRouter>,
        )
        typeIntoInput(
            screen.getByPlaceholderText("Enter a device or support code") as HTMLInputElement,
            code,
        )
        fireEvent.click(screen.getByRole("button", { name: "Connect" }))
    }

    it("redeems the full default-length code in uppercase", async () => {
        redeemCode.mockResolvedValue({
            data: { target_connection_id: "conn-1", grant_session_id: "grant-1", access_ceiling: null },
        })
        submitDeviceCode("abcd2345")

        await waitFor(() => expect(redeemCode).toHaveBeenCalledTimes(1))
        expect(redeemCode).toHaveBeenCalledWith({ data: { code: "ABCD2345" } })
        await waitFor(() =>
            expect(toast).toHaveBeenCalledWith({ title: "Connected to the device" }),
        )
    })

    it("shows the localized message when the code matches no online device", async () => {
        redeemCode.mockRejectedValue(
            new RestResponseError(
                "Code not found or device is offline",
                deskErrorCodeEnum.DEVICE_NOT_FOUND,
                null,
            ),
        )
        submitDeviceCode("abcd2345")

        await waitFor(() =>
            expect(toast).toHaveBeenCalledWith({
                variant: "destructive",
                title: "Login failed, please try again!",
                description: "Device is offline or device code is invalid",
            }),
        )
    })
})
