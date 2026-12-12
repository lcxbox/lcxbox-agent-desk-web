export function formatJson(text: string, maxLength = Infinity): string | null {
    try {
        JSON.parse(text);
        // Format whitespace only: large integers, numeric notation, duplicate
        // keys and string escapes must retain their original representation.
        const tokens = text.match(/"(?:\\.|[^"\\])*"|[{}\[\],:]|[^\s{}\[\],:]+/g) ?? [];
        let depth = 0;
        const parts: string[] = [];
        const newline = () => '\n' + '  '.repeat(Math.min(depth, 64));
        let length = 0;
        for (const [index, token] of tokens.entries()) {
            if (token === '{' || token === '[') {
                depth++;
                parts.push(token + (tokens[index + 1] === (token === '{' ? '}' : ']') ? '' : newline()));
            } else if (token === '}' || token === ']') {
                depth--;
                parts.push((tokens[index - 1] === (token === '}' ? '{' : '[') ? '' : newline()) + token);
            } else parts.push(token === ',' ? ',' + newline() : token === ':' ? ': ' : token);
            length += parts[index].length;
            if (length > maxLength) return null;
        }
        return parts.join('');
    }
    catch { /* Plain text and incomplete JSON remain readable verbatim. */ }
    return null;
}
