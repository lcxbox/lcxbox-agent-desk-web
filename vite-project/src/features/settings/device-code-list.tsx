import { AccessCodeProtectionSettingsCard } from './access-code-protection-settings';
import { DeviceCodeSettingsCard } from './device-code-settings';
import { useEffect, useRef, useState } from "react"
import { useTranslation } from "react-i18next"
import { Loader2, Plus, RefreshCw, Trash2, Edit2 } from "lucide-react"

import { Button } from "@/components/ui/button"
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card"
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table"
import { useToast } from "@/hooks/use-toast"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import {
    Dialog,
    DialogContent,
    DialogDescription,
    DialogFooter,
    DialogHeader,
    DialogTitle,
} from "@/components/ui/dialog"
import {
    AlertDialog,
    AlertDialogCancel,
    AlertDialogContent,
    AlertDialogDescription,
    AlertDialogFooter,
    AlertDialogHeader,
    AlertDialogTitle,
} from "@/components/ui/alert-dialog"

import { useListDeviceCodes } from "@/services/hooks/deviceCodeController/useListDeviceCodes"
import { useCreateDeviceCode } from "@/services/hooks/deviceCodeController/useCreateDeviceCode"
import { useUpdateDeviceCode } from "@/services/hooks/deviceCodeController/useUpdateDeviceCode"
import { useDeleteDeviceCode } from "@/services/hooks/deviceCodeController/useDeleteDeviceCode"
import { useBatchDeleteDeviceCodes } from "@/services/hooks/deviceCodeController/useBatchDeleteDeviceCodes"
import type { DeviceCodeItem, SecuritySettings } from "@/services/types"
import { Badge } from "@/components/ui/badge"
import { Checkbox } from "@/components/ui/checkbox"
import { v4 as uuidv4 } from "uuid"
import { CapabilityCeilingEditor } from "@/features/settings/capability-ceiling-editor"
import { AsyncButton } from "@/components/async-button"

import { PageTitle } from "@/features/layout/shell-header"
export function DeviceCodeList() {
    const { t } = useTranslation()
    const { toast } = useToast()

    const [page, setPage] = useState(1)
    const pageSize = 20

    const { data: listResp, isLoading, isFetching, refetch } = useListDeviceCodes({
        page: page as any,
        page_size: pageSize as any
    })

    const { mutateAsync: createDeviceCode, isPending: isCreating } = useCreateDeviceCode()
    const { mutateAsync: updateDeviceCode } = useUpdateDeviceCode()
    const { mutateAsync: deleteDeviceCode } = useDeleteDeviceCode()
    const { mutateAsync: batchDeleteDeviceCodes, isPending: isBatchDeleting } = useBatchDeleteDeviceCodes()

    const list = listResp?.data?.items || []
    const total = listResp?.data?.total ?? 0
    const totalPages = Math.max(1, Math.ceil(total / pageSize))
    const selectableIds = list.filter((c: DeviceCodeItem) => !c.isOnline).map((c: DeviceCodeItem) => c.id)
    const [selectedIds, setSelectedIds] = useState<number[]>([])

    useEffect(() => {
        if (!isLoading && page > totalPages) {
            setPage(totalPages)
            setSelectedIds([])
        }
    }, [isLoading, page, totalPages])

    useEffect(() => {
        const present = new Set(list.filter((c: DeviceCodeItem) => !c.isOnline).map((c: DeviceCodeItem) => c.id))
        setSelectedIds((prev) => {
            const next = prev.filter((id) => present.has(id))
            return next.length === prev.length ? prev : next
        })
    }, [list])

    const [isCreateOpen, setIsCreateOpen] = useState(false)
    const [createForm, setCreateForm] = useState<{ clientId: string; deviceCode: string; capabilities: SecuritySettings | null }>({ clientId: '', deviceCode: '', capabilities: null })

    const [editItem, setEditItem] = useState<DeviceCodeItem | null>(null)
    const [editForm, setEditForm] = useState<{ deviceCode: string; capabilities: SecuritySettings | null }>({ deviceCode: '', capabilities: null })

    // Confirmation dialogs (frontend AlertDialog, not the browser's native confirm()).
    const [deleteId, setDeleteId] = useState<number | null>(null)
    const [batchDeleteOpen, setBatchDeleteOpen] = useState(false)
    const [regenItem, setRegenItem] = useState<DeviceCodeItem | null>(null)
    const [pendingAction, setPendingAction] = useState<string | null>(null)
    const pendingActionRef = useRef<string | null>(null)

    const beginAction = (action: string) => {
        if (pendingActionRef.current !== null) return false
        pendingActionRef.current = action
        setPendingAction(action)
        return true
    }

    const finishAction = (action: string) => {
        if (pendingActionRef.current !== action) return
        pendingActionRef.current = null
        setPendingAction(null)
    }

    const handleOpenCreate = () => {
        setCreateForm({ clientId: uuidv4(), deviceCode: '', capabilities: null })
        setIsCreateOpen(true)
    }

    const submitCreate = async () => {
        if (!createForm.clientId) return;
        const action = "create"
        if (!beginAction(action)) return
        try {
            await createDeviceCode({
                data: {
                    client_id: createForm.clientId,
                    device_code: createForm.deviceCode || undefined,
                    capabilities: createForm.capabilities
                }
            })
            toast({
                title: t('pages.deviceCodeList.generateSuccess')
            })
            await refetch()
            setIsCreateOpen(false)
        } catch (error) {
            toast({
                variant: 'destructive',
                title: t('pages.deviceCodeList.generateFailed'),
                description: (error as Error).message
            })
        } finally {
            finishAction(action)
        }
    }

    const confirmDelete = async () => {
        if (deleteId == null) return
        const action = `delete:${deleteId}`
        if (!beginAction(action)) return
        try {
            await deleteDeviceCode({ id: deleteId })
            toast({
                title: t('pages.deviceCodeList.deleteSuccess')
            })
            setSelectedIds(prev => prev.filter(i => i !== deleteId))
            await refetch()
        } catch (error) {
            toast({
                variant: 'destructive',
                title: t('pages.deviceCodeList.deleteFailed'),
                description: (error as Error).message
            })
        } finally {
            setDeleteId(null)
            finishAction(action)
        }
    }

    const handleOpenEdit = (item: DeviceCodeItem) => {
        setEditItem(item)
        setEditForm({ deviceCode: item.deviceCode, capabilities: item.capabilities ?? null })
    }

    const submitEdit = async () => {
        if (!editItem || !editForm.deviceCode) return;
        const action = `edit:${editItem.id}`
        if (!beginAction(action)) return
        // Always send the update: the code and/or the ceiling may have changed, and the
        // backend only bumps the generation when the code itself rotates.
        try {
            await updateDeviceCode({
                id: editItem.id,
                data: {
                    device_code: editForm.deviceCode,
                    capabilities: editForm.capabilities
                }
            })
            toast({
                title: t('pages.deviceCodeList.updateSuccess')
            })
            await refetch()
            setEditItem(null)
        } catch (error) {
            toast({
                variant: 'destructive',
                title: t('pages.deviceCodeList.updateFailed'),
                description: (error as Error).message
            })
        } finally {
            finishAction(action)
        }
    }

    // Regenerate a code's dial code in place: rotate to a fresh code (which bumps the
    // server-side generation and thereby invalidates every grant minted from the old
    // code) while preserving the configured capability ceiling.
    const confirmRegenerate = async () => {
        if (!regenItem) return
        const action = `regenerate:${regenItem.id}`
        if (!beginAction(action)) return
        try {
            await updateDeviceCode({
                id: regenItem.id,
                data: {
                    device_code: undefined,
                    capabilities: regenItem.capabilities ?? null
                }
            })
            toast({ title: t('pages.deviceCodeList.regenerateSuccess') })
            await refetch()
        } catch (error) {
            toast({
                variant: 'destructive',
                title: t('pages.deviceCodeList.regenerateFailed'),
                description: (error as Error).message
            })
        } finally {
            setRegenItem(null)
            finishAction(action)
        }
    }

    const confirmBatchDelete = async () => {
        if (!selectedIds.length) return
        const action = "batch-delete"
        if (!beginAction(action)) return
        try {
            await batchDeleteDeviceCodes({ data: { ids: selectedIds } })
            toast({
                title: t('pages.deviceCodeList.deleteSuccess')
            })
            setSelectedIds([])
            await refetch()
        } catch (error) {
            toast({
                variant: 'destructive',
                title: t('pages.deviceCodeList.deleteFailed'),
                description: (error as Error).message
            })
        } finally {
            setBatchDeleteOpen(false)
            finishAction(action)
        }
    }

    return (
        <div className="w-full mx-auto max-w-5xl px-6 py-6">
            <div className="mb-8 flex items-center justify-between">
                <div>
                    <PageTitle className="text-3xl font-bold tracking-tight">{t('pages.deviceCodeList.title')}</PageTitle>
                    <p className="text-muted-foreground">
                        {t('pages.deviceCodeList.description')}
                    </p>
                </div>
                <div className="flex gap-2 items-center">
                    {selectedIds.length > 0 && (
                        <Button variant="destructive" onClick={() => setBatchDeleteOpen(true)} disabled={isBatchDeleting}>
                            {isBatchDeleting ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <Trash2 className="mr-2 h-4 w-4" />}
                            {t('pages.deviceCodeList.batchDelete')} ({selectedIds.length})
                        </Button>
                    )}
                    <Button variant="outline" disabled={isFetching} aria-busy={isFetching || undefined} onClick={() => void refetch()}>
                        <RefreshCw className={`mr-2 h-4 w-4 ${isFetching ? 'animate-spin' : ''}`} />
                        {t('common.refresh')}
                    </Button>
                    <Button onClick={handleOpenCreate} disabled={isCreating}>
                        {isCreating ? <Loader2 className="mr-2 h-4 w-4 animate-spin" /> : <Plus className="mr-2 h-4 w-4" />}
                        {t('pages.deviceCodeList.generate')}
                    </Button>
                </div>
            </div>

            <DeviceCodeSettingsCard />
            <AccessCodeProtectionSettingsCard />

            <Card>
                <CardHeader>
                    <CardTitle>{t("pages.deviceCodeList.title")}</CardTitle>
                </CardHeader>
                <CardContent>
                    {isLoading ? (
                        <div className="flex justify-center py-8">
                            <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
                        </div>
                    ) : (
                        <div className="rounded-md border">
                            <Table>
                                <TableHeader>
                                    <TableRow>
                                        <TableHead className="w-[50px]">
                                            <Checkbox
                                                disabled={selectableIds.length === 0}
                                                checked={selectableIds.length > 0 && selectedIds.length === selectableIds.length}
                                                onCheckedChange={(checked) => {
                                                    if (checked) {
                                                        setSelectedIds(selectableIds)
                                                    } else {
                                                        setSelectedIds([])
                                                    }
                                                }}
                                            />
                                        </TableHead>
                                        <TableHead>ID</TableHead>
                                        <TableHead>{t('pages.deviceCodeList.column.clientId')}</TableHead>
                                        <TableHead>{t('pages.deviceCodeList.column.deviceCode')}</TableHead>
                                        <TableHead>{t('pages.deviceCodeList.column.createdAt')}</TableHead>
                                        <TableHead>{t('pages.deviceCodeList.column.updatedAt')}</TableHead>
                                        <TableHead className="text-right">{t('common.actions')}</TableHead>
                                    </TableRow>
                                </TableHeader>
                                <TableBody>
                                    {list.length === 0 ? (
                                        <TableRow>
                                            <TableCell colSpan={7} className="h-24 text-center">
                                                No results.
                                            </TableCell>
                                        </TableRow>
                                    ) : (
                                        list.map((item: DeviceCodeItem) => (
                                            <TableRow key={item.id}>
                                                <TableCell>
                                                    <Checkbox
                                                        checked={selectedIds.includes(item.id)}
                                                        disabled={item.isOnline}
                                                        onCheckedChange={(checked) => {
                                                            if (checked) {
                                                                setSelectedIds(prev => [...prev, item.id])
                                                            } else {
                                                                setSelectedIds(prev => prev.filter(i => i !== item.id))
                                                            }
                                                        }}
                                                    />
                                                </TableCell>
                                                <TableCell>{item.id}</TableCell>
                                                <TableCell className="font-mono">{item.clientId}</TableCell>
                                                <TableCell className="font-mono">
                                                    {item.deviceCode}
                                                    {item.isOnline ? (
                                                        <Badge variant="default" className="ml-2 bg-green-500 hover:bg-green-600">
                                                            {t('pages.deviceCodeList.status.online')}
                                                        </Badge>
                                                    ) : (
                                                        <Badge variant="secondary" className="ml-2">
                                                            {t('pages.deviceCodeList.status.offline')}
                                                        </Badge>
                                                    )}
                                                </TableCell>
                                                <TableCell>{new Date(item.createdAt).toLocaleString()}</TableCell>
                                                <TableCell>{new Date(item.updatedAt).toLocaleString()}</TableCell>
                                                <TableCell className="text-right">
                                                    <Button variant="ghost" size="icon" onClick={() => handleOpenEdit(item)} title={t('pages.deviceCodeList.action.edit')}>
                                                        <Edit2 className="h-4 w-4" />
                                                    </Button>
                                                    <Button variant="ghost" size="icon" className="ml-2" onClick={() => setRegenItem(item)} title={t('pages.deviceCodeList.regenerate')}>
                                                        <RefreshCw className="h-4 w-4" />
                                                    </Button>
                                                    <Button variant="destructive" size="icon" className="ml-2" disabled={item.isOnline} onClick={() => setDeleteId(item.id)} title={t('pages.deviceCodeList.action.delete')}>
                                                        <Trash2 className="h-4 w-4" />
                                                    </Button>
                                                </TableCell>
                                            </TableRow>
                                        ))
                                    )}
                                </TableBody>
                            </Table>
                        </div>
                    )}
                    {totalPages > 1 && (
                        <div className="mt-4 flex items-center justify-end gap-2 text-sm">
                            <span className="text-muted-foreground">
                                {page} / {totalPages}
                            </span>
                            <Button
                                variant="outline"
                                size="sm"
                                disabled={page <= 1 || isFetching}
                                onClick={() => {
                                    setSelectedIds([])
                                    setPage((prev) => Math.max(1, prev - 1))
                                }}
                            >
                                {t('common.previous')}
                            </Button>
                            <Button
                                variant="outline"
                                size="sm"
                                disabled={page >= totalPages || isFetching}
                                onClick={() => {
                                    setSelectedIds([])
                                    setPage((prev) => Math.min(totalPages, prev + 1))
                                }}
                            >
                                {t('common.next')}
                            </Button>
                        </div>
                    )}
                </CardContent>
            </Card>

            <Dialog open={isCreateOpen} onOpenChange={(open) => pendingAction !== "create" && setIsCreateOpen(open)}>
                <DialogContent className="flex max-h-[90dvh] flex-col">
                    <DialogHeader>
                        <DialogTitle>{t('pages.deviceCodeList.createModal.title')}</DialogTitle>
                        <DialogDescription>
                            {t('pages.deviceCodeList.createModal.description')}
                        </DialogDescription>
                    </DialogHeader>
                    <div className="grid min-h-0 flex-1 gap-4 overflow-y-auto py-4">
                        <div className="grid grid-cols-4 items-center gap-4">
                            <Label htmlFor="clientId" className="text-right">
                                {t('pages.deviceCodeList.column.clientId')}
                            </Label>
                            <Input
                                id="clientId"
                                value={createForm.clientId}
                                onChange={(e) => setCreateForm({ ...createForm, clientId: e.target.value })}
                                className="col-span-3"
                            />
                        </div>
                        <div className="grid grid-cols-4 items-center gap-4">
                            <Label htmlFor="deviceCode" className="text-right">
                                {t('pages.deviceCodeList.column.deviceCode')}
                            </Label>
                            <Input
                                id="deviceCode"
                                placeholder={t('pages.deviceCodeSettings.automatic')}
                                value={createForm.deviceCode}
                                onChange={(e) => setCreateForm({ ...createForm, deviceCode: e.target.value })}
                                className="col-span-3"
                            />
                        </div>
                        <div className="space-y-2">
                            <Label>{t('pages.deviceCodeList.capabilitiesLabel')}</Label>
                            <CapabilityCeilingEditor
                                value={createForm.capabilities}
                                onChange={(capabilities) => setCreateForm({ ...createForm, capabilities })}
                            />
                        </div>
                    </div>
                    <DialogFooter>
                        <Button variant="outline" disabled={pendingAction === "create"} onClick={() => setIsCreateOpen(false)}>{t('common.cancel')}</Button>
                        <AsyncButton
                            pending={pendingAction === "create" || isCreating}
                            pendingLabel={t('common.saving')}
                            onClick={() => void submitCreate()}
                            disabled={!createForm.clientId}
                        >
                            {t('common.save')}
                        </AsyncButton>
                    </DialogFooter>
                </DialogContent>
            </Dialog>

            <Dialog open={!!editItem} onOpenChange={(open) => !open && !pendingAction?.startsWith("edit:") && setEditItem(null)}>
                <DialogContent className="flex max-h-[90dvh] flex-col">
                    <DialogHeader>
                        <DialogTitle>{t('pages.deviceCodeList.editModal.title')}</DialogTitle>
                        <DialogDescription>
                            {t('pages.deviceCodeList.editModal.description')}
                        </DialogDescription>
                    </DialogHeader>
                    <div className="grid min-h-0 flex-1 gap-4 overflow-y-auto py-4">
                        <div className="grid grid-cols-4 items-center gap-4">
                            <Label htmlFor="editClientId" className="text-right">
                                {t('pages.deviceCodeList.column.clientId')}
                            </Label>
                            <Input
                                id="editClientId"
                                value={editItem?.clientId || ''}
                                disabled
                                className="col-span-3"
                            />
                        </div>
                        <div className="grid grid-cols-4 items-center gap-4">
                            <Label htmlFor="editDeviceCode" className="text-right">
                                {t('pages.deviceCodeList.column.deviceCode')}
                            </Label>
                            <Input
                                id="editDeviceCode"
                                value={editForm.deviceCode}
                                onChange={(e) => setEditForm({ ...editForm, deviceCode: e.target.value })}
                                className="col-span-3"
                            />
                        </div>
                        <div className="space-y-2">
                            <Label>{t('pages.deviceCodeList.capabilitiesLabel')}</Label>
                            <CapabilityCeilingEditor
                                value={editForm.capabilities}
                                onChange={(capabilities) => setEditForm({ ...editForm, capabilities })}
                            />
                        </div>
                    </div>
                    <DialogFooter>
                        <Button variant="outline" disabled={pendingAction?.startsWith("edit:")} onClick={() => setEditItem(null)}>{t('common.cancel')}</Button>
                        <AsyncButton
                            pending={pendingAction === `edit:${editItem?.id}`}
                            pendingLabel={t('common.saving')}
                            onClick={() => void submitEdit()}
                            disabled={!editForm.deviceCode}
                        >
                            {t('common.save')}
                        </AsyncButton>
                    </DialogFooter>
                </DialogContent>
            </Dialog>

            <AlertDialog open={deleteId != null} onOpenChange={(open) => !open && !pendingAction?.startsWith("delete:") && setDeleteId(null)}>
                <AlertDialogContent>
                    <AlertDialogHeader>
                        <AlertDialogTitle>{t('pages.deviceCodeList.deleteConfirm.title')}</AlertDialogTitle>
                        <AlertDialogDescription>
                            {t('pages.deviceCodeList.deleteConfirm.description')}
                        </AlertDialogDescription>
                    </AlertDialogHeader>
                    <AlertDialogFooter>
                        <AlertDialogCancel disabled={pendingAction?.startsWith("delete:")}>{t('common.cancel')}</AlertDialogCancel>
                        <AsyncButton
                            pending={pendingAction === `delete:${deleteId}`}
                            pendingLabel={t('common.deleting')}
                            onClick={() => void confirmDelete()}
                            className="bg-destructive text-destructive-foreground hover:bg-destructive/90"
                        >
                            {t('pages.deviceCodeList.action.delete')}
                        </AsyncButton>
                    </AlertDialogFooter>
                </AlertDialogContent>
            </AlertDialog>

            <AlertDialog open={batchDeleteOpen} onOpenChange={(open) => pendingAction !== "batch-delete" && setBatchDeleteOpen(open)}>
                <AlertDialogContent>
                    <AlertDialogHeader>
                        <AlertDialogTitle>{t('pages.deviceCodeList.deleteConfirm.title')}</AlertDialogTitle>
                        <AlertDialogDescription>
                            {t('pages.deviceCodeList.batchDeleteConfirm.description')}
                        </AlertDialogDescription>
                    </AlertDialogHeader>
                    <AlertDialogFooter>
                        <AlertDialogCancel disabled={pendingAction === "batch-delete"}>{t('common.cancel')}</AlertDialogCancel>
                        <AsyncButton
                            pending={pendingAction === "batch-delete" || isBatchDeleting}
                            pendingLabel={t('common.deleting')}
                            onClick={() => void confirmBatchDelete()}
                            className="bg-destructive text-destructive-foreground hover:bg-destructive/90"
                        >
                            {t('pages.deviceCodeList.batchDelete')}
                        </AsyncButton>
                    </AlertDialogFooter>
                </AlertDialogContent>
            </AlertDialog>

            <AlertDialog open={!!regenItem} onOpenChange={(open) => !open && !pendingAction?.startsWith("regenerate:") && setRegenItem(null)}>
                <AlertDialogContent>
                    <AlertDialogHeader>
                        <AlertDialogTitle>{t('pages.deviceCodeList.regenerate')}</AlertDialogTitle>
                        <AlertDialogDescription>
                            {t('pages.deviceCodeList.regenerateConfirm')}
                        </AlertDialogDescription>
                    </AlertDialogHeader>
                    <AlertDialogFooter>
                        <AlertDialogCancel disabled={pendingAction?.startsWith("regenerate:")}>{t('common.cancel')}</AlertDialogCancel>
                        <AsyncButton
                            pending={pendingAction === `regenerate:${regenItem?.id}`}
                            pendingLabel={t('pages.deviceCodeList.regenerating')}
                            onClick={() => void confirmRegenerate()}
                        >
                            {t('common.confirm')}
                        </AsyncButton>
                    </AlertDialogFooter>
                </AlertDialogContent>
            </AlertDialog>
        </div>
    )
}
