import { useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Checkbox } from '@/components/ui/checkbox';
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Switch } from '@/components/ui/switch';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs';
import { Textarea } from '@/components/ui/textarea';
import type {
    SkillArchiveEntry, SkillPackageInput, SkillPreview, SkillSummary,
} from '@/services/types';
import { fileBase64, isSkillConflict, skillErrorText, useSkillScanAvailable, type SkillApi } from './agent-skills-api';
import { scanNeedsConfirmation, SkillPreviewReport, warningsNeedConfirmation } from './agent-skill-review';

const prefix = 'pages.agentSkills.';

type ArchiveState = { source: SkillPackageInput; entries: SkillArchiveEntry[] };
type CheckedItem = { key: string; preview: SkillPreview; pkg: SkillPackageInput; scan: boolean };

/**
 * Imports one or more skills from a `.zip`/`.skill` archive or pasted `SKILL.md`,
 * or uploads a new version of `base`. Packages are always validated (and
 * optionally AI-scanned) by the preview endpoint before saving.
 */
export function AgentSkillImportDialog({ api, base, remoteEnabled, onClose, onSaved, onConflict }: {
    api: SkillApi;
    base?: SkillSummary;
    remoteEnabled: boolean;
    onClose(): void;
    onSaved(skills: SkillSummary | SkillSummary[], keepOpen?: boolean): void;
    onConflict(): void;
}) {
    const { t } = useTranslation();
    const [mode, setMode] = useState<'zip' | 'text' | 'github'>('zip');
    const [repo, setRepo] = useState({ owner: '', repo: '', ref: '', subdir: '' });
    const [file, setFile] = useState<File | null>(null);
    const [archive, setArchive] = useState<ArchiveState | null>(null);
    const [inspecting, setInspecting] = useState(false);
    const [selectedRoots, setSelectedRoots] = useState<string[]>([]);
    const [skillMd, setSkillMd] = useState('');
    const [scanChoice, setScan] = useState(true);
    const scanAvailable = useSkillScanAvailable(api);
    const scan = scanChoice && scanAvailable;
    const [checked, setChecked] = useState<CheckedItem[] | null>(null);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState<{ text: string; conflict: boolean } | null>(null);
    const fileInput = useRef<HTMLInputElement>(null);
    const inspectEpoch = useRef(0);

    const ready = mode !== 'text'
        ? !!archive && !inspecting && selectedRoots.length > 0
        : !!skillMd.trim();
    const edit = () => { setChecked(null); setError(null); };
    const fail = (cause: unknown) => setError({ text: skillErrorText(t, cause), conflict: isSkillConflict(cause) });

    const pickArchive = async (next: File | null) => {
        const token = ++inspectEpoch.current;
        setFile(next);
        setArchive(null);
        setSelectedRoots([]);
        edit();
        if (!next) return;
        setInspecting(true);
        try {
            const zipBase64 = await fileBase64(next);
            const result = await api.inspectArchive({ zipBase64 });
            if (token !== inspectEpoch.current) return;
            setArchive({ source: { zipBase64 }, entries: result.entries });
            if (result.entries.length === 1) {
                setSelectedRoots([result.entries[0].memberRoot]);
            } else if (base) {
                const matched = result.entries.find(entry => entry.name === base.name) ?? result.entries[0];
                setSelectedRoots(matched ? [matched.memberRoot] : []);
            } else {
                setSelectedRoots(result.entries.map(entry => entry.memberRoot));
            }
        } catch (cause) {
            if (token === inspectEpoch.current) fail(cause);
        } finally {
            if (token === inspectEpoch.current) setInspecting(false);
        }
    };

    const fetchRepository = async () => {
        const token = ++inspectEpoch.current;
        setInspecting(true);
        edit();
        setArchive(null);
        try {
            const result = await api.fetchGithub({
                owner: repo.owner.trim(), repo: repo.repo.trim(),
                ref: repo.ref.trim() || undefined, subdir: repo.subdir.trim() || undefined,
            });
            if (token !== inspectEpoch.current) return;
            const { entries } = result.inspection;
            setArchive({ source: { fetchId: result.fetchId }, entries });
            const target = result.suggestedMember ?? entries.find(entry => entry.name === base?.name)?.memberRoot;
            setSelectedRoots(target ? [target] : entries.length === 1 ? [entries[0].memberRoot] : []);
        } catch (cause) {
            if (token === inspectEpoch.current) fail(cause);
        } finally {
            if (token === inspectEpoch.current) setInspecting(false);
        }
    };

    const toggleMember = (memberRoot: string, nextChecked: boolean) => {
        edit();
        if (base) {
            setSelectedRoots([memberRoot]);
            return;
        }
        setSelectedRoots(previous => nextChecked
            ? (previous.includes(memberRoot) ? previous : [...previous, memberRoot])
            : previous.filter(root => root !== memberRoot));
    };

    const check = async () => {
        if (busy || !ready) return;
        setBusy(true); setError(null);
        try {
            if (mode === 'text') {
                const pkg: SkillPackageInput = { skillMd };
                const preview = await api.preview({ package: pkg, aiScan: scan }, base?.skillId);
                setChecked([{ key: preview.name, preview, pkg, scan }]);
            } else if (archive) {
                const ordered = archive.entries.filter(entry => selectedRoots.includes(entry.memberRoot));
                const results: CheckedItem[] = [];
                for (const entry of ordered) {
                    const pkg: SkillPackageInput = archive.entries.length > 1 || entry.memberRoot !== ''
                        ? { ...archive.source, archiveMember: entry.memberRoot }
                        : archive.source;
                    const preview = await api.preview({ package: pkg, aiScan: scan }, base?.skillId);
                    results.push({ key: entry.memberRoot || entry.name, preview, pkg, scan });
                }
                setChecked(results);
            }
        } catch (cause) { fail(cause); }
        finally { setBusy(false); }
    };

    const save = async () => {
        if (busy || !checked?.length) return;
        setBusy(true); setError(null);
        if (base) {
            try {
                const item = checked[0];
                const scanId = item.preview.scanId ?? undefined;
                const saved = await api.update(base.skillId, {
                    expectedRevision: base.revision, package: item.pkg, origin: 'imported', scanId,
                });
                onSaved(saved.skill);
            } catch (cause) { fail(cause); setBusy(false); }
            return;
        }
        const savedSkills: SkillSummary[] = [];
        for (let index = 0; index < checked.length; index++) {
            const item = checked[index];
            try {
                const saved = await api.create({ package: item.pkg, scanId: item.preview.scanId ?? undefined });
                savedSkills.push(saved.skill);
            } catch (cause) {
                if (savedSkills.length > 0) {
                    onSaved(savedSkills, true);
                }
                setChecked(checked.slice(index));
                fail(cause);
                setBusy(false);
                return;
            }
        }
        onSaved(savedSkills);
    };

    const confirm = checked?.some(item => (item.scan && scanNeedsConfirmation(item.preview.scan))
        || warningsNeedConfirmation(item.preview.warnings));
    const entries = archive?.entries ?? [];
    const allSelected = entries.length > 0 && selectedRoots.length === entries.length;

    return <Dialog open onOpenChange={open => { if (!open && !busy) onClose(); }}>
        <DialogContent aria-describedby={undefined} className="max-h-[90vh] max-w-2xl overflow-y-auto">
            <DialogHeader>
                <DialogTitle>{base ? t(`${prefix}uploadVersionTitle`, { name: base.name }) : t(`${prefix}importTitle`)}</DialogTitle>
            </DialogHeader>
            <Tabs value={mode} onValueChange={value => { if (value === 'zip' || value === 'text' || value === 'github') {
                    ++inspectEpoch.current;
                    setInspecting(false); setArchive(null); setFile(null); setSelectedRoots([]); setMode(value); edit();
                } }}>
                <TabsList>
                    <TabsTrigger value="zip" disabled={busy}>{t(`${prefix}zipTab`)}</TabsTrigger>
                    <TabsTrigger value="text" disabled={busy}>{t(`${prefix}textTab`)}</TabsTrigger>
                    {remoteEnabled && <TabsTrigger value="github" disabled={busy}>{t(`${prefix}github`)}</TabsTrigger>}
                </TabsList>
                <TabsContent value="zip" className="space-y-3">
                    <div className="flex items-center gap-3">
                        <Button type="button" variant="outline" disabled={busy || inspecting} onClick={() => fileInput.current?.click()}>
                            {t(`${prefix}chooseZip`)}
                        </Button>
                        <span className="min-w-0 truncate text-sm text-muted-foreground">{file?.name}</span>
                        <input ref={fileInput} type="file" accept=".zip,.skill,application/zip" className="hidden" data-testid="skill-zip-input"
                            onChange={event => { void pickArchive(event.target.files?.[0] ?? null); event.target.value = ''; }} />
                    </div>
                </TabsContent>
                {remoteEnabled && <TabsContent value="github" className="space-y-3">
                    <div className="grid gap-3 sm:grid-cols-2">
                        {(['owner', 'repo', 'ref', 'subdir'] as const).map(key => <label key={key} className="space-y-1 text-sm">
                            <span>{t(`${prefix}repository.${key}`)}</span>
                            <Input value={repo[key]} disabled={busy || inspecting} onChange={event => {
                                setRepo({ ...repo, [key]: event.target.value }); setArchive(null); setSelectedRoots([]); edit();
                            }} />
                        </label>)}
                    </div>
                    <Button variant="outline" disabled={busy || inspecting || !repo.owner.trim() || !repo.repo.trim()}
                        onClick={() => void fetchRepository()}>{t(inspecting ? `${prefix}loading` : `${prefix}fetchRepository`)}</Button>
                </TabsContent>}
                <TabsContent value="text">
                    <Textarea aria-label="SKILL.md" rows={12} className="font-mono text-xs" disabled={busy} value={skillMd}
                        placeholder={t(`${prefix}skillMdPlaceholder`)} onChange={event => { setSkillMd(event.target.value); edit(); }} />
                </TabsContent>
            </Tabs>
            {(entries.length > 1 || (mode === 'github' && entries.length > 0)) && <section aria-label={t(`${prefix}archiveSkills`)} className="space-y-2 rounded-md border p-3">
                <div className="flex items-center justify-between gap-2">
                    <span className="text-sm font-medium">{t(`${prefix}archiveSkillsCount`, { count: entries.length })}</span>
                    {!base && <Button type="button" variant="ghost" size="sm" disabled={busy}
                        onClick={() => { edit(); setSelectedRoots(allSelected ? [] : entries.map(entry => entry.memberRoot)); }}>
                        {t(allSelected ? `${prefix}deselectAll` : `${prefix}selectAll`)}
                    </Button>}
                </div>
                <ul className="divide-y text-sm">
                    {entries.map(entry => {
                        const isChecked = selectedRoots.includes(entry.memberRoot);
                        const id = `skill-member-${entry.memberRoot || entry.name}`;
                        return <li key={entry.memberRoot || entry.name} className="flex items-start gap-2.5 py-2 first:pt-0 last:pb-0">
                            <Checkbox id={id} checked={isChecked} disabled={busy}
                                aria-label={entry.name}
                                onCheckedChange={value => toggleMember(entry.memberRoot, value === true)} />
                            <label htmlFor={id} className="min-w-0 flex-1 cursor-pointer space-y-0.5">
                                <div className="flex flex-wrap items-center gap-2">
                                    <span className="font-mono text-xs font-medium">{entry.name}</span>
                                    {entry.memberRoot && <Badge variant="outline" className="font-mono text-[11px]">{entry.memberRoot}</Badge>}
                                    <span className="text-xs text-muted-foreground">{t(`${prefix}archiveFilesCount`, { count: entry.fileCount })}</span>
                                </div>
                                <p className="line-clamp-2 text-xs text-muted-foreground">{entry.description}</p>
                            </label>
                        </li>;
                    })}
                </ul>
            </section>}
            <div className="flex items-center gap-3">
                <Switch id="skill-import-scan" checked={scan} disabled={busy || !scanAvailable} aria-describedby={scanAvailable ? undefined : 'skill-import-scan-unavailable'} onCheckedChange={value => { setScan(value); edit(); }} />
                <Label htmlFor="skill-import-scan">{t(`${prefix}aiScan`)}</Label>
                {!scanAvailable && <span id="skill-import-scan-unavailable" className="text-xs text-muted-foreground">{t(`${prefix}scanUnavailableReason`)}</span>}
            </div>
            {checked && <div className="space-y-4">
                {checked.map(item => <div key={item.key} className={checked.length > 1 ? 'space-y-3 rounded-md border p-3' : undefined}>
                    {checked.length > 1 && <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono text-sm font-medium">{item.preview.name}</span>
                        {item.pkg.archiveMember && <Badge variant="outline" className="font-mono text-xs">{item.pkg.archiveMember}</Badge>}
                    </div>}
                    <SkillPreviewReport preview={item.preview} scanRequested={item.scan} showChanges={!!base} />
                </div>)}
            </div>}
            {error && <div role="alert" className="space-y-2 text-sm text-destructive">
                <p>{error.text}</p>
                {error.conflict && <Button variant="outline" size="sm" onClick={onConflict}>{t(`${prefix}reload`)}</Button>}
            </div>}
            <DialogFooter>
                <Button variant="outline" disabled={busy} onClick={onClose}>{t('common.cancel')}</Button>
                {!checked
                    ? <Button disabled={busy || !ready} onClick={() => void check()}>{t(`${prefix}check`)}</Button>
                    : <Button variant={confirm ? 'destructive' : 'default'} disabled={busy} onClick={() => void save()}>
                        {t(confirm ? `${prefix}saveAnyway` : 'common.save')}
                    </Button>}
            </DialogFooter>
        </DialogContent>
    </Dialog>;
}
