import { permissionToolLabel, permissionEffectLabel, permissionResourceLabel, permissionOperationLabel, permissionReasonLabel, isReusableWebHost, distinctOperationScopes } from './agent-permission-labels';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Check, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Checkbox } from '@/components/ui/checkbox';
import { Input } from '@/components/ui/input';
import type { BrowserActionConfirmationDto, PermissionDecisionBody, PermissionRequestDto } from '@/services/types';
import { OutputConfirmationCard, validOutputReview, isOutputInput, outputApprovalBlocked } from './ai-agent-output-confirmation';
import { Disclosure } from '@/components/ui/disclosure';
import { AgentPermissionDisclosure } from './agent-permission-disclosure';
import { BindingFingerprintNote, splitBindingFingerprints } from './agent-permission-fingerprints';
import { CommandConfirmationCard, validCommandReview } from './ai-agent-command';
import { LaunchConfirmationCard, validLaunchReview } from './ai-agent-launch';
import { SkillMaterializeConfirmationCard, validSkillMaterializeReview } from './ai-agent-skill-materialize';
import { TextFileConfirmationCard, validTextFileReview, fileApprovalBlocked } from './ai-agent-file-confirmation';
import { CommandRestoreConfirmationCard, COMMAND_RESTORE_TOOL, validCommandRestoreReview } from './agent-command-changes';
import { AgentInteractiveCommand, interactiveCommandItem, type InteractiveCommandContext } from './agent-interactive-command';
import {
    defaultApprovedItemIds, hasNativeUiAuthority, needsApplicationScope, permissionDecisionItems, permissionDenyItems,
    permissionItemApprovalBlocked, skillMaterializeApprovalBlocked, type PermissionItemEdit,
} from './agent-permission-decision';

function formatByteCount(value: number) {
    if (value < 1024) return `${value} B`;
    if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KiB`;
    return `${(value / (1024 * 1024)).toFixed(1)} MiB`;
}

function BrowserActionConfirmationCard({ value }: { value: BrowserActionConfirmationDto }) {
    const { t } = useTranslation();
    const actionLabel = t(`pages.aiAgent.browserActionConfirmation.action.${value.action}`, { defaultValue: value.action });
    return (
        <div data-testid="browser-action-confirmation" className="mt-3 space-y-2 rounded-md border bg-muted/30 p-3 text-xs">
            <p className="font-semibold">{t('pages.aiAgent.browserActionConfirmation.title')}</p>
            <dl className="grid gap-x-3 gap-y-1 sm:grid-cols-[max-content_1fr]">
                <dt className="font-medium">{t('pages.aiAgent.browserActionConfirmation.origin')}</dt>
                <dd className="break-all">{value.origin}</dd>
                <dt className="font-medium">{t('pages.aiAgent.browserActionConfirmation.actionLabel')}</dt>
                <dd>{actionLabel}</dd>
                {value.targetUrl != null && (
                    <>
                        <dt className="font-medium">{t('pages.aiAgent.browserActionConfirmation.targetUrl')}</dt>
                        <dd className="break-all">{value.targetUrl}</dd>
                    </>
                )}
                {value.fileName != null && (
                    <>
                        <dt className="font-medium">{t('pages.aiAgent.browserActionConfirmation.file')}</dt>
                        <dd className="break-all">
                            {value.fileSizeBytes != null
                                ? `${value.fileName} · ${formatByteCount(value.fileSizeBytes)}`
                                : value.fileName}
                        </dd>
                    </>
                )}
            </dl>
            {value.elements.length > 0 && (
                <div>
                    <p className="font-medium">{t('pages.aiAgent.browserActionConfirmation.elements')}</p>
                    <ul className="list-disc pl-5">
                        {value.elements.map((element, index) => (
                            <li key={`${element.role}:${element.accessibleName}:${index}`} className="break-words">
                                {element.role}{element.accessibleName ? ` · ${element.accessibleName}` : ''}
                            </li>
                        ))}
                    </ul>
                    {value.omittedElementCount > 0 && (
                        <p className="mt-1 text-muted-foreground">
                            {t('pages.aiAgent.browserActionConfirmation.omittedElements', { count: value.omittedElementCount })}
                        </p>
                    )}
                </div>
            )}
        </div>
    );
}

export function AgentPermissionRequest({ request, canDecide, disabled = false, busy = false, waitingForTurn = false, interactive, onDecide }: {
    request: PermissionRequestDto;
    canDecide: boolean;
    disabled?: boolean;
    busy?: boolean;
    waitingForTurn?: boolean;
    /** Where an interactive command's terminal can be opened; absent where it cannot. */
    interactive?: InteractiveCommandContext;
    onDecide: (request: PermissionRequestDto, items: PermissionDecisionBody['items'], carrierId?: string) => Promise<boolean>;
}) {
    const interactiveItem = interactiveCommandItem(request);
    const { t } = useTranslation();
    const decision = request.decision;
    const [permissionSelections, setPermissionSelections] = useState<Record<string, string[]>>({});
    const [permissionEdits, setPermissionEdits] = useState<
        Record<string, Record<string, PermissionItemEdit>>
    >({});
    const updatePermissionItemEdit = (
        requestId: string,
        itemId: string,
        update: (current: PermissionItemEdit) => PermissionItemEdit,
    ) => {
        setPermissionEdits((current) => ({
            ...current,
            [requestId]: {
                ...current[requestId],
                [itemId]: update(current[requestId]?.[itemId] ?? {}),
            },
        }));
    };

    const togglePermissionScope = (
        requestId: string,
        itemId: string,
        field: 'resourceScope' | 'operationScope',
        value: string,
        defaults: string[],
    ) => {
        updatePermissionItemEdit(requestId, itemId, (current) => {
            const values = current[field] ?? defaults;
            return {
                ...current,
                [field]: values.includes(value)
                    ? values.filter((entry) => entry !== value)
                    : [...values, value],
            };
        });
    };

    const togglePermissionItem = (
        requestId: string,
        defaultItemIds: string[],
        itemId: string,
    ) => {
        setPermissionSelections((current) => {
            const selected = current[requestId] ?? defaultItemIds;
            return {
                ...current,
                [requestId]: selected.includes(itemId)
                    ? selected.filter((id) => id !== itemId)
                    : [...selected, itemId],
            };
        });
    };


    // The terminal stays outside the remounting, collapsing and disabled
    // review: unmounting it closes the carrier and stops the command.
    const attached = interactiveItem && (interactive ? (
        <AgentInteractiveCommand request={request} item={interactiveItem} context={interactive}
            canDecide={canDecide} disabled={disabled || busy || waitingForTurn}
            onApprove={(carrierId) => onDecide(request, [{
                itemId: interactiveItem.itemId,
                decision: 'approve',
                resource_scope: interactiveItem.resourceScope,
                operation_scope: interactiveItem.operationScope,
                export_destinations: [],
                ttl_seconds: interactiveItem.suggestedTtlSeconds,
                max_uses: 1,
            }], carrierId)} />
    ) : request.state === 'pending' && (
        <p className="text-xs text-muted-foreground">{t('pages.aiAgent.interactiveCommand.unsupportedHere')}</p>
    ));
    return <AgentPermissionDisclosure state={request.state} tools={request.items.map((item) => item.toolName)}
        attached={attached}>
        <fieldset disabled={disabled || busy || waitingForTurn} className="min-w-0 space-y-3">
            {waitingForTurn && request.state === 'pending' && <p role="status" className="text-xs text-muted-foreground">
                {t('pages.aiAgent.permissionWaitingForTurn')}
            </p>}
            {decision && <p className="text-xs text-muted-foreground">
                {t(`pages.aiAgent.permissionDecisionSource.${decision.source}`)}
            </p>}
            {request.items.some((item) => ['execute_ui_actions', 'send_background_input', 'send_raw_input'].includes(item.toolName))
                && ['inspect_desktop_session', 'inspect_desktop_ui'].every((name) => request.items.some((item) => item.toolName === name)) && (
                <p className="text-xs text-muted-foreground">{t('pages.aiAgent.permissionIncludedDesktopReads')}</p>
            )}
            <div className="space-y-2">
                {request.items.map((item) => {
                    const decidedItem = decision?.items.find((entry) => entry.itemId === item.itemId);
                    const reason = item.itemId === `included-${item.toolName}`
                        && ['inspect_desktop_session', 'inspect_desktop_ui'].includes(item.toolName)
                        ? t('pages.aiAgent.permissionIncludedDesktopReadReason') : permissionReasonLabel(t, item.reason);
                    const defaultItemIds = defaultApprovedItemIds(request);
                    const selected = permissionSelections[request.requestId]
                        ?? defaultItemIds;
                    const approved = selected.includes(item.itemId);
                    const reusableWebHost = isReusableWebHost(item);
                    const commandConfirmation = item.commandConfirmation;
                    const outputBlocked = outputApprovalBlocked(item);
                    const launchBlocked = item.toolName === 'launch_application' && !validLaunchReview(item.launchConfirmation);
                    const skillMaterializeBlocked = skillMaterializeApprovalBlocked(item);
                    const approvalBlocked = permissionItemApprovalBlocked(item);
                    const edit = permissionEdits[request.requestId]?.[item.itemId]
                        ?? {};
                    const resourceScope = edit.resourceScope
                        ?? item.resourceScope;
                    const operationScope = edit.operationScope
                        ?? item.operationScope;
                    const scopes = splitBindingFingerprints(item.resourceScope, item.applicationScope?.application_name);
                    // The tool, its effect and its only operation often name the same
                    // thing (exec_command: "Run command" three times); show it once.
                    // Hidden operations keep no checkbox and are always submitted.
                    const toolLabel = permissionToolLabel(t, item.toolName);
                    const effectLabel = permissionEffectLabel(t, item.expectedEffect, item.toolName);
                    const shownOperations = distinctOperationScopes(t, item);
                    const exportDestinationIndexes = edit.exportDestinationIndexes
                        ?? item.exportDestinations.map((_, index) => index);
                    return (
                        <div key={item.itemId} className="flex items-start gap-3 rounded border bg-background px-3 py-2">
                            {canDecide
                                && request.state === 'pending' && (
                                <Checkbox
                                    className="mt-0.5"
                                    checked={approved}
                                    disabled={approvalBlocked}
                                    aria-label={t('pages.aiAgent.permissionItemToggle', { reason })}
                                    onCheckedChange={() => togglePermissionItem(
                                        request.requestId,
                                        defaultItemIds,
                                        item.itemId,
                                    )}
                                />
                            )}
                            <div>
                                <p className="text-sm font-medium">{reason}</p>
                                {/* What is being approved comes first; scope and limits follow. */}
                                {validOutputReview(item.waylandOutputConfirmation) && <OutputConfirmationCard value={item.waylandOutputConfirmation} />}
                                {validCommandReview(commandConfirmation) && <CommandConfirmationCard value={commandConfirmation} />}
                                {validLaunchReview(item.launchConfirmation) && <LaunchConfirmationCard value={item.launchConfirmation} />}
                                {validSkillMaterializeReview(item.skillMaterializeConfirmation) && <SkillMaterializeConfirmationCard value={item.skillMaterializeConfirmation} />}
                                {item.workDirectoryConfirmation && <div className="mt-2 space-y-2 text-sm">
                                    <code className="whitespace-pre-wrap break-all">{item.workDirectoryConfirmation.path}</code>
                                    <p className="whitespace-pre-wrap break-words">{item.workDirectoryConfirmation.purpose}</p>
                                    <p>{t('pages.aiAgent.artifact.workAccess')}</p>
                                    <p>{t('pages.aiAgent.artifact.workCommands')}</p>
                                </div>}
                                {item.tableConfirmation && <div className="mt-2 space-y-2 text-sm">
                                    <p className="break-all font-medium">{item.tableConfirmation.fileName}</p>
                                    <p>{t('pages.aiAgent.artifact.rows')} {item.tableConfirmation.rows} · {t('pages.aiAgent.artifact.columns')} {item.tableConfirmation.columns}</p>
                                    <table className="w-full table-fixed text-left text-xs">
                                        <caption>{t('pages.aiAgent.artifact.sample')}</caption>
                                        <tbody>{item.tableConfirmation.sample.map((row, i) => <tr key={i}>
                                            {row.map((cell, j) => <td key={j} className="whitespace-pre-wrap break-all border p-1">{cell}</td>)}
                                        </tr>)}</tbody>
                                    </table>
                                    <Disclosure title={t('pages.aiAgent.artifact.input')}>
                                        <pre className="max-h-80 overflow-auto whitespace-pre-wrap break-all text-xs">{item.tableConfirmation.inputJson}</pre>
                                    </Disclosure>
                                </div>}
                                {validTextFileReview(item.textFileConfirmation) && <TextFileConfirmationCard value={item.textFileConfirmation} />}
                                {validCommandRestoreReview(item.restoreChangesConfirmation) && <CommandRestoreConfirmationCard value={item.restoreChangesConfirmation} />}
                                {item.browserActionConfirmation && <BrowserActionConfirmationCard value={item.browserActionConfirmation} />}
                                {decidedItem && <div className="mt-2 space-y-1 text-xs">
                                    <p className={decidedItem.approved ? 'text-emerald-700 dark:text-emerald-300' : 'text-red-700 dark:text-red-300'}>
                                        {t(`pages.aiAgent.permissionItemOutcome.${decidedItem.outcome}`)} · {t(`pages.aiAgent.permissionDecisionSource.${decidedItem.source}`)}
                                    </p>
                                    {decidedItem.reason && <p className="whitespace-pre-wrap break-words text-muted-foreground">
                                        {t('pages.aiAgent.permissionDecisionReason')}: {decidedItem.source === 'system' ? t(`pages.aiAgent.permissionSystemReason.${decidedItem.reasonCode}`, { defaultValue: decidedItem.reason }) : decidedItem.reason}
                                    </p>}
                                </div>}
                                <p className="mt-1 break-all text-xs text-muted-foreground">
                                    {toolLabel}{effectLabel !== toolLabel && <> · {effectLabel}</>}
                                    {item.selectedReadDeviceRef && <> · {t('pages.aiAgent.permissionReadTarget', { target: item.selectedReadDeviceRef })}</>}
                                </p>
                                {item.applicationScope && (
                                    <div data-testid="application-ui-scope" className="mt-3 space-y-1 rounded-md border p-3 text-xs">
                                        <p className="font-medium">{t('pages.aiAgent.applicationUiScopeTitle', { name: item.applicationScope.application_name })}</p>
                                        <p>{t('pages.aiAgent.applicationUiScopeDescription')}</p>
                                        <p>{t('pages.aiAgent.applicationUiScopeLifetime')}</p>
                                        <p>{item.applicationScope.actions.map((action) => t(`pages.aiAgent.uiAction_${action}`)).join(' · ')}</p>
                                    </div>
                                )}
                                {approvalBlocked && (
                                    <p className="mt-2 text-xs font-medium text-red-700 dark:text-red-300">
                                        {t(outputBlocked ? 'pages.aiAgent.outputConfirmMissing' : needsApplicationScope(item.toolName) && !hasNativeUiAuthority(item) ? 'pages.aiAgent.applicationUiScopeMissing' : fileApprovalBlocked(item) ? (item.toolName === COMMAND_RESTORE_TOOL ? 'pages.aiAgent.commandRestore.missing' : 'pages.aiAgent.fileConfirmMissing')
                                            : launchBlocked ? 'pages.aiAgent.launchSummaryMissing' : skillMaterializeBlocked ? 'pages.aiAgent.skillMaterializeSummaryMissing' : 'pages.aiAgent.commandSummaryMissing')}
                                    </p>
                                )}
                                {!item.applicationScope && (scopes.shown.length > 0 || shownOperations.length > 0) && (
                                    <p className="mt-1 break-all text-xs text-muted-foreground">
                                        {[...scopes.shown.map((scope) => permissionResourceLabel(t, scope)), ...shownOperations.map((scope) => permissionOperationLabel(t, scope, item.toolName))].join(' · ')}
                                    </p>
                                )}
                                <BindingFingerprintNote fingerprints={scopes.fingerprints} />
                                {canDecide
                                    && request.state === 'pending'
                                    && approved && (
                                    <div className="mt-3 space-y-3 border-t pt-3">
                                        {/* Fingerprints have no checkbox: they stay selected and are always submitted. */}
                                        {scopes.shown.length > 0 && (
                                            <div className="space-y-1">
                                                <p className="text-xs font-medium">
                                                    {t('pages.aiAgent.permissionResourceScope')}
                                                </p>
                                                {scopes.shown.map((scope) => (
                                                    <label key={scope} className="flex items-center gap-2 text-xs">
                                                        <Checkbox
                                                            checked={resourceScope.includes(scope)}
                                                            onCheckedChange={() => togglePermissionScope(
                                                                request.requestId,
                                                                item.itemId,
                                                                'resourceScope',
                                                                scope,
                                                                item.resourceScope,
                                                            )}
                                                        />
                                                        <span className="break-all">{permissionResourceLabel(t, scope, item.applicationScope?.application_name)}</span>
                                                    </label>
                                                ))}
                                            </div>
                                        )}
                                        {item.applicationScope && <p className="text-xs text-muted-foreground">{t('pages.aiAgent.batchGrantUses')}</p>}
                                        {shownOperations.length > 0 && (
                                            <div className="space-y-1">
                                                <p className="text-xs font-medium">
                                                    {t('pages.aiAgent.permissionOperationScope')}
                                                </p>
                                                {shownOperations.map((scope) => (
                                                    <label key={scope} className="flex items-center gap-2 text-xs">
                                                        <Checkbox
                                                            checked={operationScope.includes(scope)}
                                                            onCheckedChange={() => togglePermissionScope(
                                                                request.requestId,
                                                                item.itemId,
                                                                'operationScope',
                                                                scope,
                                                                item.operationScope,
                                                            )}
                                                        />
                                                        <span className="break-all">{permissionOperationLabel(t, scope, item.toolName)}</span>
                                                    </label>
                                                ))}
                                            </div>
                                        )}
                                        {item.exportDestinations.length > 0 && (
                                            <div className="space-y-1">
                                                <p className="text-xs font-medium">
                                                    {t('pages.aiAgent.permissionDestinations')}
                                                </p>
                                                {item.exportDestinations.map((destination, index) => (
                                                    <label key={JSON.stringify(destination)} className="flex items-center gap-2 text-xs">
                                                        <Checkbox
                                                            checked={exportDestinationIndexes.includes(index)}
                                                            onCheckedChange={() => updatePermissionItemEdit(
                                                                request.requestId,
                                                                item.itemId,
                                                                (current) => {
                                                                    const indexes = current.exportDestinationIndexes
                                                                        ?? item.exportDestinations.map((_, currentIndex) => currentIndex);
                                                                    return {
                                                                        ...current,
                                                                        exportDestinationIndexes: indexes.includes(index)
                                                                            ? indexes.filter((entry) => entry !== index)
                                                                            : [...indexes, index],
                                                                    };
                                                                },
                                                            )}
                                                        />
                                                        <span className="break-all">{JSON.stringify(destination)}</span>
                                                    </label>
                                                ))}
                                            </div>
                                        )}
                                        <div className="grid gap-3 sm:grid-cols-2">
                                            <label className="space-y-1 text-xs">
                                                <span>{t('pages.aiAgent.permissionTtlSeconds')}</span>
                                                <Input
                                                    type="number"
                                                    min={1}
                                                    max={item.suggestedTtlSeconds}
                                                    value={edit.ttlSeconds ?? item.suggestedTtlSeconds}
                                                    onChange={(event) => updatePermissionItemEdit(
                                                        request.requestId,
                                                        item.itemId,
                                                        (current) => ({
                                                            ...current,
                                                            ttlSeconds: Math.max(1, Math.min(
                                                                item.suggestedTtlSeconds,
                                                                Number(event.target.value) || 1,
                                                            )),
                                                        }),
                                                    )}
                                                />
                                            </label>
                                            {reusableWebHost ? <p className="self-center text-xs text-muted-foreground">
                                                {t('pages.aiAgent.webHostReusableUntilExpiry')}
                                            </p> : <label className="space-y-1 text-xs">
                                                <span>{t('pages.aiAgent.permissionMaxUses')}</span>
                                                <Input
                                                    type="number"
                                                    min={1}
                                                    max={item.suggestedMaxUses}
                                                    value={isOutputInput(item) ? 1 : (edit.maxUses ?? item.suggestedMaxUses)}
                                                    disabled={isOutputInput(item)}
                                                    onChange={(event) => updatePermissionItemEdit(
                                                        request.requestId,
                                                        item.itemId,
                                                        (current) => ({
                                                            ...current,
                                                            maxUses: Math.max(1, Math.min(
                                                                item.suggestedMaxUses,
                                                                Number(event.target.value) || 1,
                                                            )),
                                                        }),
                                                    )}
                                                />
                                            </label>}
                                        </div>
                                    </div>
                                )}
                            </div>
                        </div>
                    );
                })}
            </div>
            {canDecide
                && request.state === 'pending' && (
                <div className="space-y-2">
                    {!interactiveItem && <p className="text-xs text-muted-foreground">
                        {t('pages.aiAgent.permissionSelectionDescription')}
                    </p>}
                    <div className="flex flex-wrap gap-2">
                    {!interactiveItem && <Button
                        type="button"
                        size="sm"
                        className="gap-1.5 px-2.5"
                        disabled={disabled || busy || waitingForTurn}
                        onClick={() => void onDecide(request, permissionDecisionItems(
                            request,
                            permissionSelections[request.requestId] ?? defaultApprovedItemIds(request),
                            permissionEdits[request.requestId],
                        ))}
                    >
                        <Check className="h-4 w-4" />
                        {t('pages.aiAgent.permissionSubmitSelection')}
                    </Button>}
                    <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="gap-1.5 px-2.5"
                        disabled={disabled || busy || waitingForTurn}
                        onClick={() => void onDecide(request, permissionDenyItems(request))}
                    >
                        <X className="h-4 w-4" />
                        {t('pages.aiAgent.permissionDeny')}
                    </Button>
                    </div>
                </div>
            )}
            {request.state === 'needs_revalidation' && (
                <p className="text-xs text-amber-700 dark:text-amber-300">
                    {t('pages.aiAgent.permissionNeedsRevalidation')}
                </p>
            )}
        </fieldset>
    </AgentPermissionDisclosure>;
}
