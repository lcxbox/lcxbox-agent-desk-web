vi.mock('@/features/desk/device-target-context', async (importOriginal) => ({
    ...(await importOriginal<typeof import('@/features/desk/device-target-context')>()),
    useDeviceTarget: () => ({ kind: 'device', connectionId: 'connection-1', basePath: '/desk/device/stable-device-1' }),
}));
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { MemoryRouter, Route, Routes } from "react-router-dom"
import { beforeEach, describe, expect, it, vi } from "vitest"

vi.mock("react-i18next", () =>
    import("@/test-utils/i18n-mock").then((module) => module.reactI18nextMock()),
)

const h = vi.hoisted(() => ({
    listFiles: vi.fn(),
    uploadFile: vi.fn(),
    deleteFile: vi.fn(),
    createDirectory: vi.fn(),
    toast: vi.fn(),
    querySystemInfo: vi.fn().mockResolvedValue(null),
    closeConnection: vi.fn(),
    prepareTransfers: vi.fn(),
    preparePreview: vi.fn(),
}))
vi.mock("@/services/hooks/connectionController/useListConnections", () => ({
    useListConnections: () => ({
        data: [{
            connection_id: "connection-1",
            version_info: null, peer: { remote_desk_type:'server', operation_system:'Other', display_name:null }, exec_capabilities: { available_exec_shells: [], exec_pty:false, exec_pty_elevation:false, max_ai_command_runtime_ms:null }, ai_agent_settings: null, device_id: "stable-device-1",
        }],
    }),
}))
vi.mock("./use-file-transfer", async (importOriginal) => ({
    // The real module is kept for the error helpers the page imports alongside
    // the hook; only the hook itself is replaced.
    ...(await importOriginal<typeof import("./use-file-transfer")>()),
    useFileTransfer: () => ({
        transfers: [],
        downloadFile: vi.fn(),
        uploadFile: h.uploadFile,
        cancelTransfer: vi.fn(),
        removeTransfer: vi.fn(),
        listFiles: h.listFiles,
        deleteFile: h.deleteFile,
        createDirectory: h.createDirectory,
        querySystemInfo: h.querySystemInfo,
        closeConnection: h.closeConnection,
        prepareTransfers: h.prepareTransfers,
        preparePreview: h.preparePreview,
        channelStatus: 'ready' as const,
        channelFailure: null,
        sessionTargets: [],
        selectSessionTarget: vi.fn(),
    }),
}))
vi.mock("@/hooks/use-toast", () => ({
    useToast: () => ({ toast: h.toast }),
}))

import FileList from "./file-list"

function deferred<T>() {
    let resolve!: (value: T) => void
    const promise = new Promise<T>((resolvePromise) => {
        resolve = resolvePromise
    })
    return { promise, resolve }
}

describe("FileList manual refresh", () => {
    beforeEach(() => h.listFiles.mockReset())

    it("keeps the refresh disabled and spinning until the listing settles", async () => {
        const initial = deferred<{ path: string; file_info_list: unknown[]; total_count: number }>()
        const refresh = deferred<{ path: string; file_info_list: unknown[]; total_count: number }>()
        h.listFiles
            .mockReturnValueOnce(initial.promise)
            .mockReturnValueOnce(refresh.promise)
        render(
            <MemoryRouter initialEntries={["/files/connection-1"]}>
                <Routes>
                    <Route path="/files/:id" element={<FileList />} />
                </Routes>
            </MemoryRouter>,
        )
        act(() => initial.resolve({ path: "", file_info_list: [], total_count: 0 }))
        const refreshButton = await screen.findByRole("button", { name: "Refresh" })
        await waitFor(() => expect(refreshButton).toBeEnabled())
        const goUp = screen.getByRole("button", { name: "Up one directory" })
        expect(goUp).toHaveAttribute("title", "Up one directory")
        expect(goUp).toBeDisabled()
        expect(screen.queryByTitle("添加到 AI 智能体")).toBeNull()

        fireEvent.click(refreshButton)
        fireEvent.click(refreshButton)

        expect(h.listFiles).toHaveBeenCalledTimes(2)
        expect(refreshButton).toBeDisabled()
        expect(refreshButton).toHaveAttribute("aria-busy", "true")
        expect(refreshButton.querySelector("svg")).toHaveClass("animate-spin")

        act(() => refresh.resolve({ path: "", file_info_list: [], total_count: 0 }))
        await waitFor(() => expect(refreshButton).toBeEnabled())
        expect(refreshButton).not.toHaveAttribute("aria-busy")
    })
})

describe("FileList initial user directory", () => {
    beforeEach(() => {
        h.listFiles.mockReset()
        h.uploadFile.mockReset()
    })

    function renderList() {
        return render(
            <MemoryRouter initialEntries={["/files/connection-1"]}>
                <Routes><Route path="/files/:id" element={<FileList />} /></Routes>
            </MemoryRouter>,
        )
    }

    it("uses the resolved home for refresh and upload without listing it twice", async () => {
        h.listFiles.mockResolvedValue({ path: "/home/user", file_info_list: [], total_count: 0, can_write: true })
        const { container } = renderList()
        await screen.findByText("/home/user")
        expect(h.listFiles).toHaveBeenCalledExactlyOnceWith({
            path: "", prefer_user_home: true, page_no: 1, page_count: 100,
        })
        fireEvent.click(screen.getByRole("button", { name: "Refresh" }))
        await waitFor(() => expect(h.listFiles).toHaveBeenCalledTimes(2))
        expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "/home/user", prefer_user_home: false, page_no: 1, page_count: 100,
        })
        const file = new File(["text"], "file.txt", { type: "text/plain" })
        fireEvent.change(container.querySelector('input[type="file"]')!, { target: { files: [file] } })
        expect(h.uploadFile).toHaveBeenCalledWith("/home/user", file)
    })

    it("preserves an explicit root visit after opening home", async () => {
        h.listFiles
            .mockResolvedValueOnce({ path: "/home/user", file_info_list: [], total_count: 0 })
            .mockResolvedValue({ path: "", file_info_list: [], total_count: 0 })
        renderList()
        await screen.findByText("/home/user")
        fireEvent.click(screen.getByRole("button", { name: "My Computer" }))
        await screen.findByText("My Computer")
        expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "", prefer_user_home: false, page_no: 1, page_count: 100,
        })
    })

    it("keeps pagination in the resolved home directory", async () => {
        h.listFiles.mockResolvedValue({ path: "/home/user", file_info_list: [], total_count: 150 })
        renderList()
        await screen.findByText("/home/user")
        const pagination = screen.getByText("1 / 2").parentElement!
        fireEvent.click(pagination.querySelectorAll("button")[1])
        await waitFor(() => expect(h.listFiles).toHaveBeenCalledTimes(2))
        expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "/home/user", prefer_user_home: false, page_no: 2, page_count: 100,
        })
    })

    it("re-resolves Home from root and on repeated Home clicks", async () => {
        h.listFiles
            .mockResolvedValueOnce({ path: "/home/user", file_info_list: [], total_count: 0 })
            .mockResolvedValueOnce({ path: "", file_info_list: [], total_count: 0 })
            .mockResolvedValueOnce({ path: "/home/changed", file_info_list: [], total_count: 0 })
            .mockResolvedValueOnce({ path: "/home/latest", file_info_list: [], total_count: 0 })
        renderList()
        await screen.findByText("/home/user")
        fireEvent.click(screen.getByRole("button", { name: "My Computer" }))
        await waitFor(() => expect(screen.getByRole("button", { name: "Refresh" })).toBeEnabled())
        fireEvent.click(screen.getByRole("button", { name: "User home" }))
        await screen.findByText("/home/changed")
        expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "", prefer_user_home: true, page_no: 1, page_count: 100,
        })
        fireEvent.click(screen.getByRole("button", { name: "User home" }))
        await screen.findByText("/home/latest")
        expect(h.listFiles).toHaveBeenCalledTimes(4)
        expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "", prefer_user_home: true, page_no: 1, page_count: 100,
        })
    })

    it("resets pagination and retries Home after the server previously fell back to root", async () => {
        h.listFiles.mockResolvedValue({ path: "", file_info_list: [], total_count: 150 })
        renderList()
        const pagination = (await screen.findByText("1 / 2")).parentElement!
        fireEvent.click(pagination.querySelectorAll("button")[1])
        await waitFor(() => expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "", prefer_user_home: false, page_no: 2, page_count: 100,
        }))
        h.listFiles.mockResolvedValue({ path: "/home/user", file_info_list: [], total_count: 0 })
        fireEvent.click(screen.getByRole("button", { name: "User home" }))
        await screen.findByText("/home/user")
        expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "", prefer_user_home: true, page_no: 1, page_count: 100,
        })
    })

    it("retries the home request when the initial request failed", async () => {
        h.listFiles.mockRejectedValueOnce(new Error("Connection interrupted"))
            .mockResolvedValue({ path: "/home/user", file_info_list: [], total_count: 0 })
        renderList()
        const refresh = screen.getByRole("button", { name: "Refresh" })
        await waitFor(() => expect(refresh).toBeEnabled())
        expect(screen.queryByRole("button", { name: "Upload" })).toBeNull()
        fireEvent.click(refresh)
        await screen.findByText("/home/user")
        expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "", prefer_user_home: true, page_no: 1, page_count: 100,
        })
    })

    it("keeps the root fallback on subsequent refreshes", async () => {
        h.listFiles.mockResolvedValue({ path: "", file_info_list: [], total_count: 0 })
        renderList()
        const refresh = await screen.findByRole("button", { name: "Refresh" })
        await waitFor(() => expect(refresh).toBeEnabled())
        fireEvent.click(refresh)
        await waitFor(() => expect(h.listFiles).toHaveBeenCalledTimes(2))
        expect(h.listFiles).toHaveBeenLastCalledWith({
            path: "", prefer_user_home: false, page_no: 1, page_count: 100,
        })
    })

    it("does not let a delayed initial listing override an explicit root visit", async () => {
        const initial = deferred<{ path: string; file_info_list: unknown[]; total_count: number }>()
        h.listFiles.mockReturnValueOnce(initial.promise)
            .mockResolvedValue({ path: "", file_info_list: [], total_count: 0 })
        renderList()
        expect(screen.queryByRole("button", { name: "Upload" })).toBeNull()
        fireEvent.click(screen.getByRole("button", { name: "My Computer" }))
        await waitFor(() => expect(h.listFiles).toHaveBeenCalledTimes(2))
        await act(async () => initial.resolve({ path: "/home/user", file_info_list: [], total_count: 0 }))
        expect(screen.queryByText("/home/user")).toBeNull()
        expect(screen.getByText("My Computer")).toBeInTheDocument()
    })
})

describe("FileList actions follow the host's flags", () => {
    beforeEach(() => {
        h.listFiles.mockReset()
        h.uploadFile.mockReset()
        h.deleteFile.mockReset()
        h.createDirectory.mockReset()
        h.toast.mockReset()
    })

    function renderList() {
        return render(
            <MemoryRouter initialEntries={["/files/connection-1"]}>
                <Routes><Route path="/files/:id" element={<FileList />} /></Routes>
            </MemoryRouter>,
        )
    }

    const entry = (name: string, flags: Record<string, boolean>) => ({
        name, path: `/home/user/${name}`, size: 1, is_dir: false, is_file: true,
        modified: "2026-01-01T00:00:00Z", can_open: false, can_read: false, can_delete: false, ...flags,
    })

    it("opens readable JSON, preserves literal content and returns focus to its filename", async () => {
        const raw = '{"id":9007199254740993,"id":"<secret:abcdefghijklmnop>"}'
        const data = new TextEncoder().encode(raw)
        const blob = vi.fn().mockResolvedValue({ arrayBuffer: async () => data.buffer })
        h.preparePreview.mockResolvedValue({ blob })
        const writeText = vi.fn().mockResolvedValue(undefined)
        Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } })
        h.listFiles.mockResolvedValue({
            path: "/home/user", file_info_list: [entry("sample.json", { can_read: true }), entry("locked.json", {})],
            total_count: 2, can_write: false,
        })
        renderList()
        const filename = await screen.findByRole("button", { name: "sample.json" })
        expect(screen.queryByRole("button", { name: "locked.json" })).toBeNull()
        fireEvent.click(filename)
        const dialog = await screen.findByRole("dialog")
        await waitFor(() => expect(dialog.querySelector(".cm-content")?.textContent).toContain('  "id": 9007199254740993'))
        expect(dialog.querySelector(".cm-content")?.textContent).toContain("<secret:abcdefghijklmnop>")
        expect(dialog.querySelector("[data-secret-placeholder]")).toBeNull()
        fireEvent.click(screen.getByRole("button", { name: "Copy original" }))
        expect(writeText).toHaveBeenCalledWith(raw)
        const wrap = screen.getByRole("button", { name: "Wrap lines" })
        fireEvent.click(wrap)
        expect(wrap).toHaveAttribute("aria-pressed", "true")
        const signal = h.preparePreview.mock.lastCall![0] as AbortSignal
        fireEvent.click(screen.getByRole("button", { name: "Close" }))
        await waitFor(() => expect(filename).toHaveFocus())
        expect(signal.aborted).toBe(true)
    })

    it("offers only the actions the host allows", async () => {
        h.listFiles.mockResolvedValue({
            path: "/home/user",
            file_info_list: [
                entry("open.txt", { can_read: true, can_delete: true }),
                entry("locked.txt", {}),
                { ...entry("closed", {}), is_dir: true, is_file: false },
            ],
            total_count: 3,
            can_write: false,
        })
        renderList()
        await screen.findByText("open.txt")
        expect(screen.getAllByRole("button", { name: "Download" })).toHaveLength(1)
        expect(screen.getAllByRole("button", { name: "Delete" })).toHaveLength(1)
        expect(screen.queryByRole("button", { name: "Upload" })).toBeNull()
        expect(screen.queryByRole("button", { name: "New folder" })).toBeNull()
        fireEvent.click(screen.getByText("closed"))
        expect(h.listFiles).toHaveBeenCalledTimes(1)
    })

    it("keeps writes on the last listing that succeeded", async () => {
        h.listFiles
            .mockResolvedValueOnce({
                path: "/home/user",
                file_info_list: [{ ...entry("sub", { can_open: true }), is_dir: true, is_file: false }],
                total_count: 1,
                can_write: true,
            })
            .mockRejectedValueOnce(new Error("Access denied"))
        const { container } = renderList()
        fireEvent.click(await screen.findByText("sub"))
        await waitFor(() => expect(h.listFiles).toHaveBeenCalledTimes(2))
        await waitFor(() => expect(screen.getByRole("button", { name: "Refresh" })).toBeEnabled())
        expect(screen.getByText("/home/user")).toBeInTheDocument()
        const file = new File(["text"], "file.txt", { type: "text/plain" })
        fireEvent.change(container.querySelector('input[type="file"]')!, { target: { files: [file] } })
        expect(h.uploadFile).toHaveBeenCalledWith("/home/user", file)
    })

    it("keeps the compact toolbar actions named when their labels are visually hidden", async () => {
        h.listFiles.mockResolvedValue({ path: "/home/user", file_info_list: [], total_count: 0, can_write: true })
        renderList()
        for (const name of ["New folder", "Upload"]) {
            const button = await screen.findByRole("button", { name })
            expect(button.querySelector("svg")).toBeInTheDocument()
            expect(screen.getByText(name, { selector: "button span" })).toHaveClass("sr-only", "sm:not-sr-only")
        }
    })

    it("creates a folder in the listed directory and refreshes", async () => {
        h.listFiles.mockResolvedValue({ path: "/home/user", file_info_list: [], total_count: 0, can_write: true })
        h.createDirectory.mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error("exists"))
        renderList()
        fireEvent.click(await screen.findByRole("button", { name: "New folder" }))
        fireEvent.change(screen.getByRole("textbox", { name: "Folder name" }), { target: { value: " reports " } })
        fireEvent.click(screen.getByRole("button", { name: "Confirm" }))
        await waitFor(() => expect(h.createDirectory).toHaveBeenCalledWith({ parent_path: "/home/user", name: "reports" }))
        await waitFor(() => expect(h.listFiles).toHaveBeenCalledTimes(2))

        fireEvent.click(screen.getByRole("button", { name: "New folder" }))
        fireEvent.change(screen.getByRole("textbox", { name: "Folder name" }), { target: { value: "reports" } })
        fireEvent.click(screen.getByRole("button", { name: "Confirm" }))
        await waitFor(() => expect(h.toast).toHaveBeenCalledWith(expect.objectContaining({ variant: "destructive" })))
    })

    it("warns about a missing trash without forcing a permanent delete", async () => {
        h.listFiles.mockResolvedValue({
            path: "/home/user",
            file_info_list: [entry("old.txt", { can_delete: true })],
            total_count: 1,
            trash_available: false,
        })
        renderList()
        await screen.findByText("old.txt")
        fireEvent.click(screen.getByRole("button", { name: "Delete" }))
        const checkbox = await screen.findByRole("checkbox")
        expect(checkbox).not.toBeChecked()
        expect(checkbox).toBeEnabled()
        const tip = screen.getByRole("button", { name: /may not have a trash/ })
        fireEvent.click(tip)
        expect(await screen.findAllByText(/may not have a trash/)).not.toHaveLength(0)
    })
})
