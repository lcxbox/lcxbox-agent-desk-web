import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const source = fs.readFileSync(path.join(root, 'public/taskpane.js'), 'utf8');
const BOOK = 'file:///C:/Users/owner/Documents/book.xlsx';

function element() {
    const listeners = {};
    return {
        textContent: '',
        value: '',
        disabled: false,
        addEventListener(type, listener) { listeners[type] = listener; },
        fire(type) { return listeners[type](); },
    };
}

function jsonResponse(status, body) {
    return { ok: status < 400, status, json: async () => body };
}

/// Load the task pane with fake Office, Excel, DOM, fetch and timers. Reads of
/// the workbook URL are counted; `actions` lists what the bridge hands out.
function loadTaskPane() {
    const elements = {
        '#status': element(),
        '#pairing-code': element(),
        '#pair': element(),
        '#stop': element(),
    };
    const state = {
        url: BOOK,
        urlReads: 0,
        selectionReads: 0,
        onSelectionRead: () => {},
        actions: [],
        completions: [],
        revokes: 0,
        timers: [],
    };
    let ready;
    const Office = {
        HostType: { Excel: 'Excel' },
        onReady(callback) { ready = callback; },
        context: {
            host: 'Excel',
            platform: 'PC',
            requirements: { isSetSupported: () => true },
            document: {
                get url() {
                    state.urlReads += 1;
                    return state.url;
                },
            },
        },
    };
    const Excel = {
        async run(callback) {
            const range = {
                address: 'Sheet1!A1',
                rowCount: 1,
                columnCount: 1,
                formulas: [['=1+1']],
                values: [[2]],
                numberFormat: [['General']],
                load() {},
            };
            return callback({
                workbook: {
                    getSelectedRange() {
                        state.selectionReads += 1;
                        state.onSelectionRead();
                        return range;
                    },
                },
                sync: async () => {},
            });
        },
    };
    async function fetch(url, options = {}) {
        if (url === '/v1/pair') return jsonResponse(200, { sessionId: 'session-1', secret: 's'.repeat(32) });
        if (url === '/v1/session/revoke') {
            state.revokes += 1;
            return jsonResponse(200, {});
        }
        if (url === '/v1/actions/next') {
            const action = state.actions.shift();
            return action ? jsonResponse(200, action) : jsonResponse(204, {});
        }
        if (url.endsWith('/completed')) {
            state.completions.push(JSON.parse(options.body).result);
            return jsonResponse(200, {});
        }
        throw new Error(`unexpected fetch ${url}`);
    }
    const context = vm.createContext({
        document: { querySelector: (selector) => elements[selector] },
        Office,
        Excel,
        fetch,
        TextEncoder,
        setTimeout: (callback) => { state.timers.push(callback); },
        setInterval: () => { throw new Error('the task pane must not poll on an interval'); },
    });
    vm.runInContext(source, context);
    return { elements, state, start: () => ready() };
}

async function settle() {
    for (let i = 0; i < 20; i += 1) await new Promise((resolve) => setImmediate(resolve));
}

/// Run every pending poll timer `rounds` times, as idle time passing.
async function idle(state, rounds) {
    for (let i = 0; i < rounds; i += 1) {
        const due = state.timers.splice(0);
        for (const callback of due) callback();
        await settle();
    }
}

async function paired() {
    const pane = loadTaskPane();
    pane.start();
    assert.equal(pane.state.urlReads, 0, 'opening the task pane reads no workbook URL');
    pane.elements['#pairing-code'].value = '123456';
    pane.elements['#pair'].fire('click');
    await settle();
    assert.equal(pane.state.urlReads, 1, 'pairing reads the workbook URL once');
    return pane;
}

test('an idle paired task pane never reads the workbook URL', async () => {
    const { state } = await paired();
    await idle(state, 200);
    assert.equal(state.urlReads, 1);
    assert.equal(state.selectionReads, 0);
});

test('a read checks the paired workbook before and after reading the selection', async () => {
    const { state } = await paired();
    state.actions.push({ id: 'inspect-1', kind: 'inspect_selection', generation: 1 });
    await idle(state, 2);
    assert.equal(state.urlReads, 3);
    assert.equal(state.selectionReads, 1);
    assert.equal(state.completions.length, 1);
    assert.equal(state.completions[0].status, 'Verified');
    assert.equal(state.revokes, 0);
});

test('a workbook changed before the read fails it unread and revokes the pairing', async () => {
    const { elements, state } = await paired();
    state.url = 'file:///C:/Users/owner/Documents/other.xlsx';
    state.actions.push({ id: 'inspect-1', kind: 'inspect_selection', generation: 1 });
    await idle(state, 2);
    assert.equal(state.selectionReads, 0);
    assert.deepEqual(state.completions, [{ status: 'Failed', error: { code: 'document_changed' } }]);
    assert.equal(state.revokes, 1);
    assert.equal(elements['#pair'].disabled, false);
    const reads = state.urlReads;
    await idle(state, 20);
    assert.equal(state.urlReads, reads, 'an unpaired pane stops reading');
});

test('a workbook changed during the read fails it and revokes the pairing', async () => {
    const { state } = await paired();
    state.onSelectionRead = () => { state.url = 'file:///C:/Users/owner/Documents/other.xlsx'; };
    state.actions.push({ id: 'inspect-1', kind: 'inspect_selection', generation: 1 });
    await idle(state, 2);
    assert.equal(state.selectionReads, 1);
    assert.deepEqual(state.completions, [{ status: 'Failed', error: { code: 'document_changed' } }]);
    assert.equal(state.revokes, 1);
});
