import { useDeviceTarget } from '@/features/desk/device-target-context';
import { useState, useRef, useEffect, useCallback } from "react"
import { useNavigate } from "react-router-dom"
import { useTranslation } from "react-i18next"
import { FileIcon, FolderIcon, FolderPlus, ArrowUp, RefreshCw, Home, HardDrive, ArrowLeft, Download, Upload, Loader2, CheckCircle2, XCircle, X, ChevronLeft, ChevronRight, Trash2, Info, AlertCircle } from "lucide-react"

import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import { Label } from "@/components/ui/label"
import { Input } from "@/components/ui/input"
import {
    Dialog,
    DialogContent,
    DialogFooter,
    DialogHeader,
    DialogTitle,
} from "@/components/ui/dialog"
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import {
    AlertDialog,
    AlertDialogAction,
    AlertDialogCancel,
    AlertDialogContent,
    AlertDialogDescription,
    AlertDialogFooter,
    AlertDialogHeader,
    AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import {
    Table,
    TableBody,
    TableCell,
    TableHead,
    TableHeader,
    TableRow,
} from "@/components/ui/table"
import {
    Breadcrumb,
    BreadcrumbItem,
    BreadcrumbList,
    BreadcrumbPage,
} from "@/components/ui/breadcrumb"
import { Progress } from "@/components/ui/progress"
import { Skeleton } from "@/components/ui/skeleton"
import { formatBytes } from "@/lib/utils"
import { useFileTransfer, isConnectionError, type TransferProgress } from "./use-file-transfer"
import { CONNECTION_FAILURE_KEYS, TransferUnavailableAlert } from "./transfer-unavailable-alert"
import { useToast } from "@/hooks/use-toast"
import { deskErrorCodeEnum, startupModeEnum, type StartupMode } from "@/services/types"
import { CLIENT_VERSION_ERROR_KEYS, deskErrorMessage, errorCodeOf, type ErrorCodeKeyMap } from "@/lib/desk-error-i18n"
import { FilePreview, type PreviewTarget } from './file-preview'
import { usePreviewCache } from './preview-cache'
import { previewFormat } from './preview-format'
import { SessionTargetDialog } from "@/features/desk/session-target-selection"

// File browse / delete rejections the host phrases as raw English. Only the
// permission refusal gets a localized line: it is the one outcome whose backend
// text ("File delete access denied") carries no detail worth keeping. Everything
// else — an IO failure, a path that vanished — arrives as SYSTEM_ERROR with the
// real cause in the message, so it falls through and keeps that detail.
const FILE_ERROR_CODE_TO_KEY: ErrorCodeKeyMap = {
    ...CLIENT_VERSION_ERROR_KEYS,
    [deskErrorCodeEnum.PERMISSION_ERROR]: "pages.fileError.permissionDenied",
}

// Transfer failures the user can act on, and which the host's English does not
// explain on its own. Anything else — a vanished path, an OS write error —
// keeps the host's message, which names the actual file or errno.
const TRANSFER_ERROR_CODE_TO_KEY: ErrorCodeKeyMap = {
    ...CLIENT_VERSION_ERROR_KEYS,
    [deskErrorCodeEnum.PERMISSION_ERROR]: "pages.fileError.transferDenied",
    [deskErrorCodeEnum.TIMEOUT]: "pages.fileError.transferStalled",
    [deskErrorCodeEnum.NOT_IMPLEMENTED_YET]: "pages.desk.fileUpload.unsupported",
}

function formatRemainingTime(seconds: number): string {
    const s = Math.round(seconds);
    if (s < 60) return `0:${s.toString().padStart(2, '0')}`;
    const m = Math.floor(s / 60);
    const rs = s % 60;
    if (m < 60) return `${m}:${rs.toString().padStart(2, '0')}`;
    const h = Math.floor(m / 60);
    const rm = m % 60;
    return `${h}:${rm.toString().padStart(2, '0')}:${rs.toString().padStart(2, '0')}`;
}

export default function FileList({ orgId }: { orgId?: number } = {}) {
    const { connectionId: id } = useDeviceTarget()
    return <FileListContent key={`${orgId ?? ''}:${id ?? ''}`} orgId={orgId} />
}

function FileListContent({ orgId }: { orgId?: number }) {
    const target = useDeviceTarget()
    const { connectionId } = target
    const navigate = useNavigate()
    const { t } = useTranslation()
    // A fresh request also reloads Home when the previous request was Home.
    // Null resolves the user's home; an explicit empty path opens root.
    const [directoryRequest, setDirectoryRequest] = useState<{ path: string | null }>({ path: null })
    const requestedPath = directoryRequest.path
    const resolvedRequestPath = useRef<string | null>(null)
    const currentPath = requestedPath ?? resolvedRequestPath.current ?? ""
    const [page, setPage] = useState(1)
    const pageSize = 100
    const fileInputRef = useRef<HTMLInputElement>(null)
    const { toast } = useToast()
    const previewCache = usePreviewCache()
    const [preview, setPreview] = useState<(PreviewTarget & { trigger: HTMLButtonElement }) | null>(null)
    // The host's startup mode, asked of the host itself rather than of the
    // server this browser is connected to: that server may be a manager or a
    // signaling server, and its own mode says nothing about the machine whose
    // drives are listed below. `null` until the host answers, and after a
    // failure — the mode only decorates a hint, so not knowing it is not an
    // error worth showing anyone.
    const [hostStartupMode, setHostStartupMode] = useState<StartupMode | null>(null)
    const showDaemonMappedDriveHint =
        currentPath === "" && hostStartupMode === startupModeEnum["service-daemon"]

    const [deleteConfirmOpen, setDeleteConfirmOpen] = useState(false)
    const [deleteDoubleConfirmOpen, setDeleteDoubleConfirmOpen] = useState(false)
    const [fileToDelete, setFileToDelete] = useState<any>(null)
    const [isPermanentDelete, setIsPermanentDelete] = useState(false)
    const {
        transfers,
        preparePreview,
        downloadFile,
        uploadFile,
        cancelTransfer,
        removeTransfer,
        listFiles,
        deleteFile,
        createDirectory,
        querySystemInfo,
        closeConnection,
        prepareTransfers,
        channelStatus,
        channelFailure,
        sessionTargets,
        selectSessionTarget,
    } = useFileTransfer(connectionId, orgId)
    const [data, setData] = useState<any>(null)
    const [isLoading, setIsLoading] = useState(true)
    const [isDeleting, setIsDeleting] = useState(false)
    const listGeneration = useRef(0)
    // Transfers need the data channel; browsing does not. Only a failed channel
    // takes the buttons away — while it is still being set up a click simply
    // waits for it.
    const transfersUnavailable = channelStatus === 'failed'

    /**
     * What to tell the user about a failed operation.
     *
     * A locally-detected failure names its stage; anything else is a host
     * rejection and follows the file manager's usual policy of showing the
     * host's own text when there is no localized line for the code.
     */
    const describeError = useCallback((error: unknown): string => (
        isConnectionError(error)
            ? t(CONNECTION_FAILURE_KEYS[error.kind])
            : deskErrorMessage(
                t,
                FILE_ERROR_CODE_TO_KEY,
                errorCodeOf(error),
                error instanceof Error ? error.message : null,
                t("common.unknownError"),
            )
    ), [t])

    const loadFiles = useCallback(async () => {
        if (!connectionId) return
        const generation = ++listGeneration.current
        setIsLoading(true)
        try {
            const response = await listFiles({
                path: requestedPath ?? resolvedRequestPath.current ?? "",
                prefer_user_home: requestedPath === null && resolvedRequestPath.current === null,
                page_no: page,
                page_count: pageSize,
            })
            if (generation === listGeneration.current) {
                if (requestedPath === null) resolvedRequestPath.current = response.path
                setData(response)
            }
        } catch (error) {
            if (generation === listGeneration.current) {
                toast({
                    title: t("pages.fileManager.error"),
                    description: describeError(error),
                    variant: "destructive",
                })
            }
        } finally {
            if (generation === listGeneration.current) {
                setIsLoading(false)
            }
        }
    }, [connectionId, directoryRequest, requestedPath, page, listFiles, toast, t, describeError])

    useEffect(() => {
        void loadFiles()
    }, [loadFiles])

    // Warm the transfer channel alongside the first listing. Browsing no longer
    // waits for it, but a channel that cannot be established should say so up
    // front rather than surfacing on the first download click.
    useEffect(() => {
        if (!connectionId) return
        prepareTransfers()
    }, [connectionId, prepareTransfers])

    // Ask the host what it is, once per connection. A rejection is expected
    // rather than exceptional — a session holding a capped grant may not query
    // the host's system information at all — so it only leaves the mode unknown.
    useEffect(() => {
        if (!connectionId) return
        let cancelled = false
        void querySystemInfo()
            .then(info => {
                if (!cancelled) setHostStartupMode(info?.startup_mode ?? null)
            })
            .catch(() => {
                if (!cancelled) setHostStartupMode(null)
            })
        return () => { cancelled = true }
    }, [connectionId, querySystemInfo])

    useEffect(() => {
        return () => {
            listGeneration.current++
            closeConnection()
        }
    }, [closeConnection])

    // Writes and the breadcrumb follow the last listing that succeeded, so a
    // failed navigation never sends an upload somewhere the user cannot see.
    const listedPath: string | null = data ? data.path : null
    const canWrite = Boolean(data?.can_write)
    const [newFolderOpen, setNewFolderOpen] = useState(false)
    const [newFolderName, setNewFolderName] = useState("")
    const [pendingWrites, setPendingWrites] = useState(0)
    const files = data?.file_info_list || []
    const totalCount = Number(data?.total_count || 0)
    const totalPages = Math.max(1, Math.ceil(totalCount / pageSize))


    const handleNavigate = (path: string | null) => {
        if (path === null) resolvedRequestPath.current = null
        setDirectoryRequest({ path })
        setPage(1)
    }

    // Navigate into a directory using its path from the backend
    const handleOpen = (file: any) => {
        if (file.can_open) {
            // Use file.path from backend directly (handles Windows paths, ".." entries, etc.)
            handleNavigate(file.path)
        }
    }

    const handleGoUp = () => {
        if (currentPath === "") return
        // Find the ".." entry in the current file list and use its path
        const parentEntry = files.find((f: any) => f.name === "..")
        if (parentEntry) {
            handleNavigate(parentEntry.path)
        } else {
            // Fallback: calculate parent path string if ".." is missing due to permission error etc.
            const normalizedPath = currentPath.replace(/\\/g, '/');
            const parts = normalizedPath.split('/').filter(Boolean);
            if (parts.length <= 1) {
                // Return to root drive list for Windows or root "/" for Unix
                handleNavigate("");
            } else {
                parts.pop();
                // Determine whether it was a Windows path (e.g. C:\...) by looking for :
                if (currentPath.includes(':') && !currentPath.includes('/')) {
                    handleNavigate(parts.join('\\') + '\\');
                } else if (currentPath.startsWith('/')) {
                    handleNavigate('/' + parts.join('/'));
                } else {
                    handleNavigate(parts.join('/'));
                }
            }
        }
    }

    const handleDownload = (e: React.MouseEvent, file: any) => {
        e.stopPropagation()
        if (!file.can_read) return
        // Use file.path from backend directly
        downloadFile(file.path, file.name)
    }

    const handleDeleteClick = (e: React.MouseEvent, file: any) => {
        e.stopPropagation()
        setFileToDelete(file)
        setIsPermanentDelete(false)
        setDeleteConfirmOpen(true)
    }

    const confirmDelete = () => {
        if (isPermanentDelete) {
            setDeleteConfirmOpen(false)
            setDeleteDoubleConfirmOpen(true)
        } else {
            executeDelete()
        }
    }

    const executeDelete = async () => {
        if (!fileToDelete || !connectionId || isDeleting) return
        setIsDeleting(true)
        setPendingWrites(n => n + 1)
        try {
            await deleteFile({
                file_path: fileToDelete.path,
                delete_permanently: isPermanentDelete,
            })
            toast({
                title: t("pages.fileManager.deleteSuccess"),
                variant: "default",
            })
            await loadFiles()
            setDeleteConfirmOpen(false)
            setDeleteDoubleConfirmOpen(false)
            setFileToDelete(null)
        } catch (error) {
            // The title states what failed and the description says why. Putting
            // the reason in both (the old `删除失败: {{error}}` template) printed
            // it twice, since the toast renders the two lines separately.
            toast({
                title: t("pages.fileManager.deleteFailed"),
                description: describeError(error),
                variant: "destructive",
            })
        } finally {
            setIsDeleting(false)
            setPendingWrites(n => n - 1)
        }
    }

    const submitNewFolder = async () => {
        const name = newFolderName.trim()
        if (!name || listedPath === null) return
        setNewFolderOpen(false)
        setPendingWrites(n => n + 1)
        try {
            await createDirectory({ parent_path: listedPath, name })
            toast({ title: t("pages.fileManager.createSuccess") })
            await loadFiles()
        } catch (error) {
            toast({
                title: t("pages.fileManager.createFailed"),
                description: describeError(error),
                variant: "destructive",
            })
        } finally {
            setPendingWrites(n => n - 1)
        }
    }

    const handleUploadClick = () => {
        fileInputRef.current?.click()
    }


    const handleFileSelected = (e: React.ChangeEvent<HTMLInputElement>) => {
        const files = e.target.files
        if (!files || files.length === 0 || listedPath === null) return

        for (let i = 0; i < files.length; i++) {
            uploadFile(listedPath, files[i])
        }

        // Reset input
        if (fileInputRef.current) {
            fileInputRef.current.value = ''
        }
    }

    const getTransferIcon = (transfer: TransferProgress) => {
        switch (transfer.status) {
            case 'connecting':
            case 'transferring':
            case 'awaiting_approval':
            case 'confirming':
                return <Loader2 className="h-3 w-3 animate-spin" />
            case 'completed':
                return <CheckCircle2 className="h-3 w-3 text-green-500" />
            case 'error':
            case 'unconfirmed':
            case 'cancelled':
                return <XCircle className="h-3 w-3 text-red-500" />
        }
    }

    return (
        <div className="space-y-4 h-full flex flex-col">
            {preview && <FilePreview cache={previewCache} file={preview} prepare={preparePreview} trigger={preview.trigger}
                close={() => setPreview(null)} download={() => void downloadFile(preview.path, preview.name)} />}
            <SessionTargetDialog
                targets={sessionTargets}
                onSelect={selectSessionTarget}
            />
            <div className="flex items-center justify-between px-4 py-2 border-b">
                <div className="flex items-center gap-2 overflow-hidden">
                    <Button variant="outline" size="icon" onClick={() => navigate(target.basePath)} title={t('pages.fileManager.backToDashboard')}>
                        <ArrowLeft className="h-4 w-4" />
                    </Button>
                    <Button variant="ghost" size="icon" onClick={() => handleNavigate(null)} aria-label={t('pages.fileManager.userHome')} title={t('pages.fileManager.userHome')}>
                        <Home className="h-4 w-4" />
                    </Button>
                    <Button variant="ghost" size="icon" onClick={() => handleNavigate("")} aria-label={t('pages.fileManager.myComputer')} title={t('pages.fileManager.myComputer')}>
                        <HardDrive className="h-4 w-4" />
                    </Button>
                    <Breadcrumb>
                        <BreadcrumbList>
                            <BreadcrumbItem>
                                <BreadcrumbPage className="font-mono text-sm">
                                    {(listedPath ?? currentPath) || t('pages.fileManager.myComputer')}
                                </BreadcrumbPage>
                            </BreadcrumbItem>
                        </BreadcrumbList>
                    </Breadcrumb>
                </div>
                <div className="flex items-center gap-2">
                    <Button variant="outline" size="icon" onClick={handleGoUp} disabled={currentPath === ""}
                        aria-label={t('pages.fileManager.goUp')} title={t('pages.fileManager.goUp')}>
                        <ArrowUp className="h-4 w-4" />
                    </Button>
                    <Button
                        variant="outline"
                        size="icon"
                        disabled={isLoading}
                        aria-busy={isLoading || undefined}
                        aria-label={t('common.refresh')}
                        onClick={() => void loadFiles()}
                    >
                        <RefreshCw className={`h-4 w-4 ${isLoading ? 'animate-spin' : ''}`} />
                    </Button>
                    {pendingWrites > 0 && (
                        <span className="flex items-center gap-1 text-xs text-muted-foreground">
                            <Loader2 className="h-3 w-3 animate-spin" />
                            {t('pages.fileManager.awaitingHost')}
                        </span>
                    )}
                    {canWrite && (
                        <Button
                            variant="outline"
                            size="sm"
                            className="max-sm:size-9 max-sm:p-0"
                            onClick={() => { setNewFolderName(""); setNewFolderOpen(true) }}
                            disabled={isLoading}
                        >
                            <FolderPlus className="h-4 w-4 sm:mr-1" />
                            <span className="sr-only sm:not-sr-only">{t('pages.fileManager.newFolder')}</span>
                        </Button>
                    )}
                    {canWrite && (
                        <Button
                            variant="outline"
                            size="sm"
                            className="max-sm:size-9 max-sm:p-0"
                            onClick={handleUploadClick}
                            disabled={transfersUnavailable || isLoading}
                            title={transfersUnavailable ? t('pages.fileManager.transferUnavailable.title') : undefined}
                        >
                            <Upload className="h-4 w-4 sm:mr-1" />
                            <span className="sr-only sm:not-sr-only">{t('pages.fileManager.upload')}</span>
                        </Button>
                    )}
                    <input
                        ref={fileInputRef}
                        type="file"
                        className="hidden"
                        multiple
                        onChange={handleFileSelected}
                    />
                </div>
            </div>

            {/* Transfer progress panel */}
            {transfers.length > 0 && (
                <div className="mx-4 space-y-2">
                    {transfers.map((transfer) => (
                        <div key={transfer.transferId} className="flex items-center gap-3 px-3 py-2 rounded-md border bg-muted/30 text-sm">
                            {getTransferIcon(transfer)}
                            <div className="flex-1 min-w-0">
                                <div className="flex items-center gap-2">
                                    <span className="truncate font-medium" title={transfer.fileName}>{transfer.resolvedFileName ?? transfer.fileName}</span>
                                    <span className="text-xs text-muted-foreground shrink-0">
                                        {transfer.direction === 'download' ? '↓' : '↑'}
                                        {' '}
                                        {transfer.status === 'transferring' && `${transfer.progress}%`}
                                        {transfer.status === 'connecting' && t('pages.fileManager.connecting')}
                                        {transfer.status === 'completed' && t('pages.fileManager.completed')}
                                        {['awaiting_approval', 'confirming', 'unconfirmed', 'cancelled'].includes(transfer.status) && t(`pages.desk.fileUpload.${transfer.status}`)}
                                        {transfer.status === 'error' && deskErrorMessage(
                                            t,
                                            TRANSFER_ERROR_CODE_TO_KEY,
                                            transfer.errorCode,
                                            transfer.errorMessage,
                                            t('pages.fileManager.error'),
                                        )}
                                    </span>
                                </div>
                                {(transfer.status === 'transferring' || transfer.status === 'connecting') && (
                                    <Progress value={transfer.progress} className="h-1 mt-1" />
                                )}
                                {transfer.status === 'transferring' && transfer.speed > 0 && (
                                    <div className="flex items-center gap-2 mt-0.5 text-xs text-muted-foreground">
                                        <span>{formatBytes(transfer.speed)}/s</span>
                                        <span>
                                            {t('pages.fileManager.remaining')}{' '}
                                            {formatRemainingTime(Math.max(0, transfer.remainingSeconds))}
                                        </span>
                                    </div>
                                )}
                            </div>
                            {transfer.fileSize > 0 && (
                                <span className="text-xs text-muted-foreground shrink-0">
                                    {formatBytes(transfer.transferredBytes)} / {formatBytes(transfer.fileSize)}
                                </span>
                            )}
                            <Button
                                variant="ghost"
                                size="icon"
                                className="h-6 w-6 shrink-0"
                                onClick={() => {
                                    if (['completed', 'error', 'unconfirmed', 'cancelled'].includes(transfer.status)) {
                                        removeTransfer(transfer.transferId);
                                    } else {
                                        cancelTransfer(transfer.transferId);
                                    }
                                }}
                                disabled={transfer.status === 'confirming'}
                                title={t('pages.fileManager.cancel')}
                            >
                                <X className="h-3 w-3" />
                            </Button>
                        </div>
                    ))}
                </div>
            )}

            {channelStatus === 'failed' && channelFailure && (
                <TransferUnavailableAlert
                    failure={channelFailure}
                    onRetry={prepareTransfers}
                />
            )}

            {showDaemonMappedDriveHint && (
                <Alert className="mx-4">
                    <Info className="h-4 w-4" />
                    <AlertTitle>{t('pages.fileManager.daemonMappedDriveHint.title')}</AlertTitle>
                    <AlertDescription>
                        {t('pages.fileManager.daemonMappedDriveHint.description')}
                    </AlertDescription>
                </Alert>
            )}

            <div className="flex-1 overflow-auto">
                {isLoading ? (
                    <div className="space-y-2 p-4">
                        {[...Array(5)].map((_, i) => (
                            <Skeleton key={i} className="h-10 w-full" />
                        ))}
                    </div>
                ) : (
                    <Table>
                        <TableHeader>
                            <TableRow>
                                <TableHead className="w-[50px]"></TableHead>
                                <TableHead>{t('common.name')}</TableHead>
                                <TableHead className="w-[100px]">{t('common.size')}</TableHead>
                                <TableHead className="w-[150px]">{t('common.modified')}</TableHead>
                                <TableHead className="w-[120px]">{t('common.actions')}</TableHead>
                            </TableRow>
                        </TableHeader>
                        <TableBody>
                            {files.length === 0 && (
                                <TableRow>
                                    <TableCell colSpan={5} className="text-center h-24 text-muted-foreground">
                                        {t('common.empty')}
                                    </TableCell>
                                </TableRow>
                            )}
                            {files.map((file: any, index: number) => {
                                const format = file.is_file && file.can_read ? previewFormat(file.name) : null
                                return (
                                    <TableRow
                                        key={`${index}:${file.path}`}
                                        className={file.can_open ? "cursor-pointer hover:bg-muted/50" : "hover:bg-muted/50"}
                                        onClick={() => handleOpen(file)}
                                    >
                                        <TableCell>
                                            {file.is_dir ? (
                                                <FolderIcon className="h-4 w-4 text-blue-500" />
                                            ) : (
                                                <FileIcon className="h-4 w-4 text-gray-500" />
                                            )}
                                        </TableCell>
                                        <TableCell className="font-medium">{format ? (
                                            <button type="button" disabled={transfersUnavailable}
                                                className="text-left text-primary underline-offset-4 hover:underline focus-visible:underline"
                                                onClick={event => {
                                                    event.stopPropagation()
                                                    setPreview({ name: file.name, path: file.path, size: file.size, format, trigger: event.currentTarget })
                                                }}>{file.name}</button>
                                        ) : file.name}</TableCell>
                                        <TableCell>{file.is_dir ? '-' : formatBytes(file.size)}</TableCell>
                                        <TableCell>{new Date(file.modified).toLocaleString()}</TableCell>
                                        <TableCell>
                                            {file.can_read && (
                                                <Button
                                                    variant="ghost"
                                                    size="icon"
                                                    className="h-7 w-7"
                                                    onClick={(e) => handleDownload(e, file)}
                                                    disabled={transfersUnavailable}
                                                    title={transfersUnavailable
                                                        ? t('pages.fileManager.transferUnavailable.title')
                                                        : t('pages.fileManager.download')}
                                                >
                                                    <Download className="h-3.5 w-3.5" />
                                                </Button>
                                            )}
                                            {file.can_delete && (
                                                <Button
                                                    variant="ghost"
                                                    size="icon"
                                                    className="h-7 w-7 text-red-500 hover:text-red-700 hover:bg-red-50"
                                                    onClick={(e) => handleDeleteClick(e, file)}
                                                    title={t('pages.fileManager.delete')}
                                                    disabled={isDeleting}
                                                >
                                                    {isDeleting && fileToDelete?.path === file.path ? (
                                                        <Loader2 className="h-3.5 w-3.5 animate-spin" />
                                                    ) : (
                                                        <Trash2 className="h-3.5 w-3.5" />
                                                    )}
                                                </Button>
                                            )}
                                        </TableCell>
                                    </TableRow>
                                )
                            })}
                        </TableBody>
                    </Table>
                )}
            </div>
            {/* Pagination */}
            {totalPages > 1 && (
                <div className="flex items-center justify-between px-4 py-2 border-t">
                    <span className="text-sm text-muted-foreground">
                        {t('pages.fileManager.totalItems', { count: totalCount })}
                    </span>
                    <div className="flex items-center gap-2">
                        <Button
                            variant="outline"
                            size="icon"
                            className="h-7 w-7"
                            disabled={page <= 1}
                            onClick={() => setPage(p => p - 1)}
                        >
                            <ChevronLeft className="h-4 w-4" />
                        </Button>
                        <span className="text-sm">
                            {page} / {totalPages}
                        </span>
                        <Button
                            variant="outline"
                            size="icon"
                            className="h-7 w-7"
                            disabled={page >= totalPages}
                            onClick={() => setPage(p => p + 1)}
                        >
                            <ChevronRight className="h-4 w-4" />
                        </Button>
                    </div>
                </div>
            )}

            <AlertDialog open={deleteConfirmOpen} onOpenChange={setDeleteConfirmOpen}>
                <AlertDialogContent>
                    <AlertDialogHeader>
                        <AlertDialogTitle>{t('pages.fileManager.deleteConfirm.title')}</AlertDialogTitle>
                        <AlertDialogDescription>
                            {t('pages.fileManager.deleteConfirm.description')}
                            <br />
                            <span className="font-mono text-xs break-all mt-2 block p-2 bg-muted rounded">
                                {fileToDelete?.path}
                            </span>
                        </AlertDialogDescription>
                    </AlertDialogHeader>
                    <div className="flex items-center space-x-2 py-4">
                        <Checkbox
                            id="permanent-delete"
                            checked={isPermanentDelete}
                            onCheckedChange={(checked) => setIsPermanentDelete(!!checked)}
                        />
                        <Label htmlFor="permanent-delete" className="text-sm font-medium leading-none cursor-pointer">
                            {t('pages.fileManager.deletePermanently')}
                        </Label>
                        {data && !data.trash_available && (
                            <Popover>
                                <PopoverTrigger asChild>
                                    <Button
                                        variant="ghost"
                                        size="icon"
                                        className="h-6 w-6 text-amber-500"
                                        aria-label={t('pages.fileManager.trashUnavailable')}
                                    >
                                        <AlertCircle className="h-4 w-4" />
                                    </Button>
                                </PopoverTrigger>
                                <PopoverContent className="text-sm w-64">
                                    {t('pages.fileManager.trashUnavailable')}
                                </PopoverContent>
                            </Popover>
                        )}
                    </div>
                    <AlertDialogFooter>
                        <AlertDialogCancel>{t('common.cancel')}</AlertDialogCancel>
                        <AlertDialogAction onClick={confirmDelete} className={isPermanentDelete ? "bg-red-600 hover:bg-red-700" : ""}>
                            {t('common.confirm')}
                        </AlertDialogAction>
                    </AlertDialogFooter>
                </AlertDialogContent>
            </AlertDialog>

            <Dialog open={newFolderOpen} onOpenChange={setNewFolderOpen}>
                <DialogContent>
                    <DialogHeader>
                        <DialogTitle>{t('pages.fileManager.newFolder')}</DialogTitle>
                    </DialogHeader>
                    <form
                        onSubmit={(e) => { e.preventDefault(); void submitNewFolder() }}
                        className="space-y-4"
                    >
                        <Input
                            autoFocus
                            value={newFolderName}
                            onChange={(e) => setNewFolderName(e.target.value)}
                            placeholder={t('pages.fileManager.newFolderName')}
                            aria-label={t('pages.fileManager.newFolderName')}
                        />
                        <DialogFooter>
                            <Button type="button" variant="outline" onClick={() => setNewFolderOpen(false)}>
                                {t('common.cancel')}
                            </Button>
                            <Button type="submit" disabled={!newFolderName.trim()}>
                                {t('common.confirm')}
                            </Button>
                        </DialogFooter>
                    </form>
                </DialogContent>
            </Dialog>

            <AlertDialog open={deleteDoubleConfirmOpen} onOpenChange={setDeleteDoubleConfirmOpen}>
                <AlertDialogContent>
                    <AlertDialogHeader>
                        <AlertDialogTitle className="text-red-600 text-lg font-bold">
                            {t('pages.fileManager.deleteDoubleConfirm.title')}
                        </AlertDialogTitle>
                        <AlertDialogDescription>
                            {t('pages.fileManager.deleteDoubleConfirm.description')}
                        </AlertDialogDescription>
                    </AlertDialogHeader>
                    <AlertDialogFooter>
                        <AlertDialogCancel>{t('common.cancel')}</AlertDialogCancel>
                        <AlertDialogAction onClick={executeDelete} className="bg-red-600 hover:bg-red-700">
                            {t('common.confirm')}
                        </AlertDialogAction>
                    </AlertDialogFooter>
                </AlertDialogContent>
            </AlertDialog>
        </div>
    )
}
