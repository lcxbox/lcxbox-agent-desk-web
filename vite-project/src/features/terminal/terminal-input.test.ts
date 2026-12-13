import { expect, it } from 'vitest';
import { trackTerminalInput } from './terminal-input';

it('records only predictable lines and resumes after a submission or interrupt', () => {
    expect(trackTerminalInput('echo', ' 😁\bok\r下一行')).toEqual({ line: '下一行', submitted: ['echo ok'] });
    expect(trackTerminalInput('git', '\x01test\rabc\x03new')).toEqual({ line: 'new', submitted: [] });
    expect(trackTerminalInput('git', '\x1bOAtext\r')).toEqual({ line: '', submitted: [] });
    expect(trackTerminalInput(null, '\x7ftext')).toEqual({ line: null, submitted: [] });
});

it('does not record bracketed paste markers or commit embedded newlines', () => {
    expect(trackTerminalInput('git ', '\x1b[200~sta\x1b[201~')).toEqual({ line: 'git sta', submitted: [] });
    expect(trackTerminalInput('', '\x1b[200~first\rsecond\x1b[201~')).toEqual({ line: null, submitted: [] });
});
