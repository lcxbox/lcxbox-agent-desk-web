import { useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { formatBytes } from '@/lib/utils';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Textarea } from '@/components/ui/textarea';
import { formText, type DisplayPart as Part, type Interaction } from './openui';

const colors = ['#0284c7', '#d97706', '#059669', '#9333ea', '#e11d48', '#64748b'];
function sampleTitle(field: string, zh: boolean) {
    switch (field) {
        case 'name':
            return zh ? '进程名称' : 'Process';
        case 'pid':
            return 'PID';
        case 'cpuPct':
            return 'CPU';
        case 'memoryBytes':
            return zh ? '内存' : 'Memory';
        case 'usedBytes':
            return zh ? '已用内存' : 'Used memory';
        case 'totalBytes':
            return zh ? '总内存' : 'Total memory';
        case 'Processes':
            return zh ? '进程' : field;
        case 'System':
            return zh ? '系统' : field;
        default:
            return field;
    }
}

function displayValue(p: Part, column: number, raw: string | null, zh: boolean, delta = false) {
    if (raw == null) return '—';
    if (!p.sampled) return raw;
    switch (p.series[column]) {
        case 'cpuPct':
            return Number(raw).toFixed(2) + (delta ? (zh ? ' 个百分点' : ' pp') : '%');
        case 'memoryBytes':
        case 'usedBytes':
        case 'totalBytes': {
            const bytes = Number(raw);
            return (bytes < 0 ? '-' : '') + formatBytes(Math.abs(bytes));
        }
        default:
            return raw;
    }
}

function Plot({ part: p, zh }: { part: Part; zh: boolean }) {
    const { rows, series } = p;
    const [point, highlight] = useState(0);
    const selected = rows[point] ?? rows[0];
    const values = rows.flatMap((r) => r.values.map(Number));
    const min = Math.min(0, ...values),
        max = Math.max(0, ...values);
    const y = (v: number) => 150 - 134 * ((v - min) / (max - min || 1));
    const dx = 420 / Math.max(rows.length, 1);
    const x = (i: number) => 20 + dx * (i + 0.5);
    let offset = 0;
    return (
        <>
            <svg
                viewBox="0 0 460 175"
                role="img"
                aria-label={p.sampled ? sampleTitle(p.text, zh) : p.text}
                className="w-full max-h-64"
            >
                {p.kind === 'pie' ? (
                    rows.map((row, i) => {
                        const size = Number(row.values[1] ?? 0);
                        offset += size;
                        return (
                            <circle
                                key={i}
                                cx={230}
                                cy={86}
                                r={54}
                                pathLength={100}
                                strokeWidth={42}
                                stroke={colors[i % 6]}
                                strokeDasharray={size + ' ' + (100 - size)}
                                strokeDashoffset={size - offset}
                                fill="none"
                                transform="rotate(-90 230 86)"
                                onPointerEnter={() => highlight(i)}
                                onClick={() => highlight(i)}
                            >
                                <title>
                                    {row.label} {size.toFixed(1)}%
                                </title>
                            </circle>
                        );
                    })
                ) : (
                    <>
                        <line x1="20" x2="440" y1={y(0)} y2={y(0)} stroke="currentColor" opacity=".32" />
                        {series.map((name, j) => (
                            <g key={name} stroke={colors[j]} fill={colors[j]}>
                                {p.kind === 'line' && (
                                    <polyline
                                        points={rows.map((r, i) => x(i) + ',' + y(Number(r.values[j]))).join(' ')}
                                        fill="none"
                                        strokeWidth={2}
                                    />
                                )}
                                {rows.map((r, i) =>
                                    p.kind === 'line' ? (
                                        <circle key={i} cx={x(i)} cy={y(Number(r.values[j]))} r={i === point ? 4 : 2} />
                                    ) : (
                                        <rect
                                            key={i}
                                            x={x(i) + dx * (j / series.length - 0.5)}
                                            y={Math.min(y(0), y(Number(r.values[j])))}
                                            width={(dx * 0.82) / series.length}
                                            height={Math.abs(y(0) - y(Number(r.values[j])))}
                                        />
                                    ),
                                )}
                            </g>
                        ))}
                        {rows.map((r, i) => (
                            <rect
                                key={i}
                                onPointerEnter={() => highlight(i)}
                                onClick={() => highlight(i)}
                                x={20 + i * dx}
                                y={0}
                                width={dx}
                                height={165}
                                fill="transparent"
                            >
                                <title>{r.label}</title>
                            </rect>
                        ))}
                    </>
                )}
            </svg>
            {selected && (
                <div className="flex flex-wrap gap-3 text-xs tabular-nums">
                    <strong>{selected.label}</strong>
                    {series.map((name, i) => {
                        const share = p.kind === 'pie' && i === 1;
                        const title = p.sampled ? sampleTitle(name, zh) : name;
                        return (
                            <span key={name}>
                                <span style={{ color: colors[i] }}>● </span>
                                {share ? (zh ? '占比' : 'Share') : title} {displayValue(p, i, selected.values[i], zh)}
                                {share ? '%' : !p.sampled && p.unit && ' ' + p.unit}
                            </span>
                        );
                    })}
                </div>
            )}
        </>
    );
}

function Data({ part: p, zh }: { part: Part; zh: boolean }) {
    const [query, filter] = useState('');
    const [order, sort] = useState(0);
    const processes = p.kind === 'processes';
    const nameIndex = processes ? p.series.indexOf('name') : -1;
    const pidIndex = processes ? p.series.indexOf('pid') : -1;
    const columns = p.series.map((_, i) => i).filter((i) => i !== nameIndex);
    const rows = p.rows.filter((r) => r.label.toLocaleLowerCase().includes(query.toLocaleLowerCase()));
    const index = Math.abs(order) - 1;
    if (order) {
        rows.sort((a, b) => {
            const x = a.values[index],
                y = b.values[index];
            if (x == null || y == null) return Number(x == null) - Number(y == null);
            const result =
                index === nameIndex ? x.localeCompare(y, undefined, { numeric: true }) : Number(x) - Number(y);
            return result * Math.sign(order);
        });
    }

    function rowTitle(row: Part['rows'][number], delta: boolean) {
        if (delta) return zh ? '变化' : 'Change';
        if (pidIndex < 0) return row.label;
        if (nameIndex >= 0) return row.values[nameIndex];
        // A process label includes its PID even when the name field was omitted.
        const suffix = ' (' + row.values[pidIndex] + ')';
        return row.label.endsWith(suffix) ? row.label.slice(0, -suffix.length) : row.label;
    }

    function heading(i: number, title: string) {
        if (!processes || i < 0) return title;
        return (
            <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-7 px-1 text-xs"
                onClick={() => sort(order === i + 1 ? -order : i + 1)}
            >
                {title} {index === i ? (order > 0 ? '↑' : '↓') : ''}
            </Button>
        );
    }

    const processLabels = processes || (p.kind === 'bar' && p.sampled);
    const sampleHeading = processLabels ? sampleTitle('name', zh) : zh ? '采样时间' : 'Sample time';
    const first = p.sampled ? sampleHeading : p.unit;
    return (
        <div className="min-w-0 space-y-2">
            {processes && (
                <Input
                    value={query}
                    onChange={(e) => filter(e.target.value)}
                    placeholder={zh ? '筛选进程' : 'Filter processes'}
                />
            )}
            <div className="max-h-72 overflow-auto [container-type:inline-size]">
                <table className="w-max min-w-full border-separate border-spacing-0 whitespace-nowrap text-right text-xs tabular-nums">
                    <thead>
                        <tr>
                            <th scope="col" className="sticky left-0 top-0 z-20 bg-card p-2 text-left">
                                <div className="w-max min-w-[min(6rem,44cqw)] max-w-[min(15rem,44cqw)] whitespace-normal [overflow-wrap:anywhere]">
                                    {heading(nameIndex, first)}
                                </div>
                            </th>
                            {columns.map((i) => (
                                <th scope="col" className="sticky top-0 z-10 bg-card p-2 text-right" key={i}>
                                    {heading(i, p.sampled ? sampleTitle(p.series[i], zh) : p.series[i])}
                                </th>
                            ))}
                        </tr>
                    </thead>
                    <tbody>
                        {rows.map((row, i) => {
                            // A comparison contains the two samples followed by their difference.
                            const delta = p.kind === 'compare' && i === 2;
                            return (
                                <tr key={i}>
                                    <th
                                        scope="row"
                                        className="sticky left-0 z-[1] border-t bg-card p-2 text-left font-medium"
                                    >
                                        <div className="w-max min-w-[min(6rem,44cqw)] max-w-[min(15rem,44cqw)] whitespace-normal [overflow-wrap:anywhere]">
                                            {rowTitle(row, delta)}
                                        </div>
                                    </th>
                                    {columns.map((j) => (
                                        <td key={j} className="min-w-16 border-t p-2">
                                            {displayValue(p, j, row.values[j], zh, delta)}
                                        </td>
                                    ))}
                                </tr>
                            );
                        })}
                    </tbody>
                </table>
            </div>
        </div>
    );
}
function Control({ part: p, source, action, zh }: { part: Part; source?: Part; action?: Interaction; zh: boolean }) {
    const [values, change] = useState<string[][]>([]);
    const [preview, edit] = useState<string | null>(null);
    const [invalid, showErrors] = useState(false);
    const sample = p.action === 'resample';
    const available =
        !!action && (!sample || (action.targets.length === 1 && action.targets[0] === source?.device_ref));
    const prompt = sample
        ? source?.kind === 'metrics'
            ? zh
                ? '请重新采集当前设备的系统指标'
                : 'Please sample current device metrics again'
            : zh
              ? '请重新采集当前设备的进程列表'
              : 'Please sample the process list again'
        : p.text;
    const form = p.kind === 'form';
    return (
        <div className="space-y-3">
            {form && (
                <fieldset disabled={!available || preview !== null} className="grid gap-3">
                    <legend className="font-medium">{p.text}</legend>
                    <small className="text-muted-foreground">
                        {zh
                            ? 'AI 生成表单，请勿填写密码或密钥。'
                            : 'AI-generated form. Do not enter passwords or keys.'}
                    </small>
                    {p.fields.map((f, i) => {
                        const picked = values[i] ?? [];
                        const update = (v: string[]) =>
                            change((prev) => p.fields.map((_, j) => (i === j ? v : (prev[j] ?? []))));
                        const bad =
                            invalid &&
                            (f.required || !!picked[0]?.trim()) &&
                            !formText({ ...p, fields: [f] }, [picked], zh);
                        return (
                            <div key={i} className="space-y-1.5">
                                <div>
                                    {f.label}
                                    {f.required ? ' *' : ''}
                                </div>
                                {f.options.length ? (
                                    <div className="flex flex-wrap gap-2">
                                        {f.options.map((o) => (
                                            <Button
                                                type="button"
                                                key={o}
                                                aria-pressed={picked.includes(o)}
                                                size="sm"
                                                variant={picked.includes(o) ? 'default' : 'outline'}
                                                onClick={() =>
                                                    update(
                                                        picked.includes(o)
                                                            ? picked.filter((v) => v !== o)
                                                            : f.kind === 'multi'
                                                              ? [...picked, o]
                                                              : [o],
                                                    )
                                                }
                                            >
                                                {o}
                                            </Button>
                                        ))}
                                    </div>
                                ) : (
                                    <Input
                                        disabled={!available || preview !== null}
                                        aria-label={f.label}
                                        value={picked[0] ?? ''}
                                        inputMode={f.kind === 'number' ? 'decimal' : 'text'}
                                        onChange={(e) => update([e.target.value])}
                                    />
                                )}
                                {bad && (
                                    <small role="alert" className="text-destructive">
                                        {zh ? '请检查此项' : 'Check this field'}
                                    </small>
                                )}
                            </div>
                        );
                    })}
                </fieldset>
            )}
            {preview == null ? (
                <Button
                    type="button"
                    variant="outline"
                    disabled={!available}
                    className="h-auto whitespace-normal text-left"
                    onClick={() => {
                        const question = form ? formText(p, values, zh) : prompt;
                        showErrors(!question);
                        if (question) edit(question);
                    }}
                >
                    {form ? (zh ? '预览消息' : 'Preview message') : prompt}
                </Button>
            ) : (
                <>
                    <div className="text-xs text-muted-foreground">
                        {zh
                            ? '核对后将作为新消息发送，可能调用工具。'
                            : 'Review before sending as a new request. Tools may run.'}{' '}
                        {action?.context}
                    </div>
                    <Textarea
                        aria-label={zh ? '消息预览' : 'Message preview'}
                        value={preview}
                        onChange={(e) => edit(e.target.value)}
                    />
                    <div className="flex gap-2">
                        <Button
                            type="button"
                            disabled={!available || !preview.trim()}
                            onClick={() => {
                                if (action?.send(preview.trim())) edit(null);
                            }}
                        >
                            {zh ? '发送' : 'Send'}
                        </Button>
                        <Button type="button" variant="ghost" onClick={() => edit(null)}>
                            {zh ? '取消' : 'Cancel'}
                        </Button>
                    </div>
                </>
            )}
            {invalid && (
                <div role="alert">
                    {zh ? '请至少填写一项并检查输入' : 'Complete at least one field and check your input'}
                </div>
            )}
        </div>
    );
}

export function AgentOpenUI({
    parts,
    action,
    markdown,
    streaming,
}: {
    streaming?: boolean;
    parts: Part[];
    action?: Interaction;
    markdown: (body: string) => ReactNode;
}) {
    const zh = useTranslation().i18n.language.startsWith('zh');
    const [expanded, toggle] = useState<Record<string, boolean>>({});
    const key = (p: Part) => p.segment + '-' + p.position;
    const flip = (p: Part) => toggle((prev) => ({ ...prev, [key(p)]: !prev[key(p)] }));
    return (
        <div className="grid min-w-0 gap-3">
            {parts.map((p) => {
                const id = key(p);
                const source = parts.find((r) => r.segment === p.segment && r.position === p.target);
                if (p.kind === 'markdown') return <div key={id}>{markdown(p.text)}</div>;
                if (p.kind === 'unavailable')
                    return <small key={id}>{zh ? '此内容无法展示' : 'Content unavailable'}</small>;
                if (p.kind === 'button' && ['data', 'details'].includes(p.action))
                    return (
                        <div className="min-w-0" key={id}>
                            <Button
                                aria-expanded={p.action === 'details' ? Boolean(expanded[id]) : undefined}
                                type="button"
                                variant="outline"
                                disabled={!source || !action}
                                onClick={() => source && flip(p.action === 'details' ? p : source)}
                            >
                                {p.action === 'data'
                                    ? zh
                                        ? '切换数据表'
                                        : 'Toggle data table'
                                    : zh
                                      ? '查看设备采样详情'
                                      : 'Device sample details'}
                            </Button>
                            {p.action === 'details' && expanded[id] && source && action && (
                                <div>
                                    <strong>
                                        {source.device} · {source.rows.length} {zh ? '行' : 'rows'}
                                    </strong>
                                    {source.received_at && (
                                        <p>
                                            {zh ? '宿主接收时间' : 'Host receipt time'}{' '}
                                            {new Date(source.received_at).toLocaleString()}
                                        </p>
                                    )}
                                    <Data part={source} zh={zh} />
                                </div>
                            )}
                        </div>
                    );
                if (p.kind === 'form' || p.kind === 'button')
                    return (
                        <Control
                            key={id + JSON.stringify(action && [action.id, action.context])}
                            part={p}
                            action={action}
                            source={source}
                            zh={zh}
                        />
                    );
                const chart = ['line', 'bar', 'pie'].includes(p.kind);
                return (
                    <section key={id} className="rounded-xl border bg-card text-card-foreground p-4 space-y-3 min-w-0">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                            <strong>{p.sampled ? sampleTitle(p.text, zh) : p.text}</strong>
                            <span className="text-xs text-muted-foreground">
                                {p.sampled
                                    ? (zh ? '设备采样' : 'Device sample') + ' · ' + p.device
                                    : zh
                                      ? 'AI 生成数据'
                                      : 'AI-generated data'}
                            </span>
                            {chart && (
                                <Button type="button" size="sm" variant="outline" onClick={() => flip(p)}>
                                    {expanded[id] ? (zh ? '图表' : 'Chart') : zh ? '数据表' : 'Table'}
                                </Button>
                            )}
                        </div>
                        {p.sampled && p.received_at && (
                            <small>
                                {zh ? '宿主接收时间' : 'Host receipt time'} {new Date(p.received_at).toLocaleString()}
                            </small>
                        )}
                        {streaming && p.kind === 'pie' && <small>{zh ? '占比暂定' : 'Provisional shares'}</small>}
                        {chart && !expanded[id] ? <Plot part={p} zh={zh} /> : <Data part={p} zh={zh} />}
                        {p.truncated && <small>{zh ? '仅展示部分结果' : 'Partial results'}</small>}
                    </section>
                );
            })}
        </div>
    );
}
