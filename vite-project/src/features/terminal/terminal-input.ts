// A null line means the shell cursor or buffer is no longer predictable.
// Only track text for suggestions. The PTY always receives the original data.
export function trackTerminalInput(line: string | null, data: string) {
    const submitted: string[] = [];
    if (data.startsWith('\x1b[200~') && data.endsWith('\x1b[201~')) {
        const paste = data.slice(6, -6);
        return { line: line === null || Array.from(paste).some(ch => ch < ' ') ? null : line + paste, submitted };
    }
    for (const ch of data) {
        if (ch === '\r' || ch === '\n' || ch === '\x03') {
            if (ch !== '\x03' && line?.trim()) submitted.push(line.trim());
            line = '';
        } else if (line !== null) {
            if (ch === '\x7f' || ch === '\b') {
                line = Array.from(line).slice(0, -1).join('');
            } else if (ch < ' ') {
                line = null;
            } else {
                line += ch;
            }
        }
    }
    return { line, submitted };
}
