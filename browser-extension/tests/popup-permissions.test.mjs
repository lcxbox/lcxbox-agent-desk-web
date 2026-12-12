import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { permissionPatternForUrl } from '../src/host-permissions.js';

const source = readFileSync(new URL('../src/popup.js', import.meta.url), 'utf8')
    .replace(/^import .*;\r?\n/gm, '');

function popup(request, { sessionState = {}, sendMessage = async () => ({ ok: true }) } = {}) {
    const elements = new Map();
    const document = {
        documentElement: {},
        querySelectorAll: () => [],
        querySelector(selector) {
            if (!elements.has(selector)) elements.set(selector, {
                textContent: '', value: '', hidden: true, handlers: {},
                addEventListener(event, callback) { this.handlers[event] = callback; },
            });
            return elements.get(selector);
        },
    };
    const chrome = {
        i18n: {
            getMessage: key => (key === 'connectionHint_host_not_registered' ? 'Host not registered hint' : key),
            getUILanguage: () => 'en',
        },
        runtime: { sendMessage: async (msg) => { return sendMessage(JSON.parse(JSON.stringify(msg))); } },
        storage: {
            session: { get: async () => sessionState },
            onChanged: { addListener() {} },
        },
        permissions: { request },
    };
    runInNewContext(source, { chrome, document, permissionPatternForUrl });
    return {
        click: () => elements.get('#allow-all-web').handlers.click(),
        reconnect: () => elements.get('#reconnect').handlers.click(),
        status: () => elements.get('#status').textContent,
        connectionHint: () => elements.get('#connection-hint'),
    };
}

test('all web access is requested only on click and excludes file URLs', async () => {
    const calls = [];
    const ui = popup(options => { calls.push(JSON.parse(JSON.stringify(options))); return Promise.resolve(true); });
    assert.equal(calls.length, 0);
    const pending = ui.click();
    assert.deepEqual(calls, [{ origins: ['https://*/*', 'http://*/*'] }]);
    await pending;
    assert.equal(ui.status(), 'allWebAllowed');
});

test('declined broad permission is not reported as granted', async () => {
    const ui = popup(async () => false);
    await ui.click();
    assert.equal(ui.status(), 'siteDenied');
});

test('Chrome permission errors are shown without an unhandled rejection', async () => {
    const ui = popup(async () => { throw new Error('not allowed'); });
    await ui.click();
    assert.equal(ui.status(), 'permissionRequestFailed');
});

test('popup reconnect button triggers native reconnect and surfaces host registration hint', async () => {
    const messages = [];
    const ui = popup(async () => true, {
        sessionState: { connectionState: 'disconnected', lastError: 'host_not_registered' },
        sendMessage: async (msg) => { messages.push(msg); return { ok: true }; },
    });
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(ui.connectionHint().hidden, false);
    assert.equal(ui.connectionHint().textContent, 'Host not registered hint');
    await ui.reconnect();
    assert.deepEqual(messages, [{ type: 'lcxbox_reconnect' }]);
    assert.equal(ui.status(), 'reconnectTriggered');
});
