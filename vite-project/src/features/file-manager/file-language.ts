import { StreamLanguage } from '@codemirror/language';
import type { Extension } from '@codemirror/state';

export async function fileLanguage(ext: string): Promise<Extension> {
    switch (ext) {
        case 'json': return (await import('@codemirror/lang-json')).jsonLanguage;
        case 'js': case 'jsx': case 'mjs': case 'cjs': case 'ts': case 'tsx':
            return (await import('@codemirror/lang-javascript')).javascript({
                typescript: ext === 'ts' || ext === 'tsx', jsx: ext === 'jsx' || ext === 'tsx',
            }).language;
        case 'py': return (await import('@codemirror/lang-python')).pythonLanguage;
        case 'rs': return (await import('@codemirror/lang-rust')).rustLanguage;
        case 'go': return (await import('@codemirror/lang-go')).goLanguage;
        case 'java': return (await import('@codemirror/lang-java')).javaLanguage;
        case 'cpp': case 'hpp': return (await import('@codemirror/lang-cpp')).cppLanguage;
        case 'c': case 'h': case 'cs': case 'kt': case 'gradle': case 'dart': {
            const modes = await import('@codemirror/legacy-modes/mode/clike');
            const name = ({ c: 'c', h: 'c', cs: 'csharp', kt: 'kotlin', gradle: 'kotlin', dart: 'dart' } as const)[ext];
            return StreamLanguage.define(modes[name]);
        }
        case 'yml': case 'yaml': return (await import('@codemirror/lang-yaml')).yamlLanguage;
        case 'xml': return (await import('@codemirror/lang-xml')).xmlLanguage;
        case 'htm': case 'html': case 'vue': case 'svelte': return (await import('@codemirror/lang-html')).htmlLanguage;
        case 'css': case 'scss': return (await import('@codemirror/lang-css')).cssLanguage;
        case 'sql': return (await import('@codemirror/lang-sql')).StandardSQL.language;
        case 'toml': return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/toml')).toml);
        case 'ini': case 'properties': case 'cfg': case 'conf':
            return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/properties')).properties);
        case 'sh': case 'bash': case 'zsh':
            return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/shell')).shell);
        case 'ps1': return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/powershell')).powerShell);
        case 'swift': return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/swift')).swift);
        case 'lua': return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/lua')).lua);
        case 'rb': return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/ruby')).ruby);
        case 'diff': case 'patch': return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/diff')).diff);
        case 'dockerfile': return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/dockerfile')).dockerFile);
        case 'cmake': return StreamLanguage.define((await import('@codemirror/legacy-modes/mode/cmake')).cmake);
        default: return [];
    }
}
