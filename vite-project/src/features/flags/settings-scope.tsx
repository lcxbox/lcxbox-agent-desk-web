import { useCallback, useEffect, useState, type ReactNode } from 'react';
import { useBlocker } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import {
    AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent,
    AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from '@/components/ui/alert-dialog';
import { useBeforeUnloadConfirm } from '@/features/desk/use-before-unload-confirm';
import { SettingsDrafts } from './settings-drafts';

export function SettingsScope({ children, onDirtyChange }: {
    children: ReactNode;
    onDirtyChange?: (dirty: boolean) => void;
}) {
    const { t } = useTranslation();
    const [count, setCount] = useState(0);
    const update = useCallback((delta: number) => setCount(current => current + delta), []);
    const dirty = count > 0;
    useBeforeUnloadConfirm(dirty);
    useEffect(() => {
        if (!dirty || !onDirtyChange) return;
        onDirtyChange(true);
        return () => onDirtyChange(false);
    }, [dirty, onDirtyChange]);
    const blocker = useBlocker(({ currentLocation, nextLocation }) =>
        dirty && currentLocation.pathname !== nextLocation.pathname);
    return <SettingsDrafts.Provider value={update}>
        {children}
        {blocker.state === 'blocked' && <AlertDialog open onOpenChange={open => { if (!open) blocker.reset(); }}>
            <AlertDialogContent>
                <AlertDialogHeader>
                    <AlertDialogTitle>{t('flags.leaveTitle')}</AlertDialogTitle>
                    <AlertDialogDescription>{t('flags.leaveHint')}</AlertDialogDescription>
                </AlertDialogHeader>
                <AlertDialogFooter>
                    <AlertDialogCancel>{t('common.cancel')}</AlertDialogCancel>
                    <AlertDialogAction onClick={blocker.proceed}>{t('flags.discard')}</AlertDialogAction>
                </AlertDialogFooter>
            </AlertDialogContent>
        </AlertDialog>}
    </SettingsDrafts.Provider>;
}
