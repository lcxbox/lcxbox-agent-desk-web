import test from 'node:test';
import assert from 'node:assert/strict';

const flush = () => new Promise(resolve => setImmediate(resolve));

test('native worker completes hello handshake, handles chunked commands, classifies disconnect errors and prevents stale mutations', async () => {
    const originals = new Map(['chrome', 'setTimeout', 'clearTimeout']
        .map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
    const ports = [];
    const sessionWrites = [];
    const timers = new Map();
    let timerId = 0;
    let onRuntimeMessage;
    let rejectProfile = false;
    const passiveEvent = { addListener() {} };

    class NativePort {
        posted = [];
        disconnected = false;
        messageListeners = [];
        disconnectListeners = [];
        constructor(name) {
            this.name = name;
            ports.push(this);
        }
        postMessage(msg) {
            this.posted.push(msg);
        }
        disconnect() {
            this.disconnected = true;
        }
        onMessage = {
            addListener: (cb) => this.messageListeners.push(cb),
        };
        onDisconnect = {
            addListener: (cb) => this.disconnectListeners.push(cb),
        };
        emitMessage(msg) {
            for (const cb of this.messageListeners) cb(msg);
        }
        emitDisconnect(lastErrorMessage = null) {
            chrome.runtime.lastError = lastErrorMessage ? { message: lastErrorMessage } : null;
            for (const cb of this.disconnectListeners) cb();
            chrome.runtime.lastError = null;
        }
    }

    try {
        globalThis.setTimeout = (callback, delay) => { const id = ++timerId; timers.set(id, { callback, delay }); return id; };
        globalThis.clearTimeout = id => timers.delete(id);
        globalThis.chrome = {
            runtime: {
                lastError: null,
                getManifest: () => ({ version: '0.1.0' }),
                connectNative: (name) => new NativePort(name),
                onInstalled: passiveEvent,
                onStartup: passiveEvent,
                onMessage: { addListener(cb) { onRuntimeMessage = cb; } },
            },
            alarms: { clear: async () => true, create: async () => {}, onAlarm: passiveEvent },
            storage: {
                session: {
                    set: async (patch) => { sessionWrites.push(patch); },
                    get: async () => {
                        if (rejectProfile) throw new Error('session storage unavailable');
                        return { profileIncarnation: 'profile-1' };
                    },
                },
            },
        };

        const worker = await import(`../src/service-worker.js?native-lifecycle=${Date.now()}`);
        await flush();

        assert.equal(ports.length, 1);
        assert.equal(ports[0].name, 'com.lcxbox.agent_desk');
        assert.equal(ports[0].posted.length, 1);
        assert.equal(ports[0].posted[0].type, 'hello');
        assert.equal('pairing_token' in ports[0].posted[0], false);

        ports[0].emitMessage({ schema_version: 1, type: 'hello_ack' });
        await flush();
        assert.deepEqual(sessionWrites.at(-1), { connectionState: 'connected', lastError: null });

        // Send a chunked open_page command and verify response.
        chrome.permissions = { contains: async () => true };
        chrome.tabs = {
            query: async () => [{ id: 12, url: 'https://example.test/', status: 'complete' }],
            get: async (id) => ({ id, url: 'https://example.test/', status: 'complete' }),
            sendMessage: async () => ({
                ok: true,
                result: {
                    page: {
                        page_id: 'tab-12',
                        page_incarnation: 'inc-1',
                        origin: { kind: 'https', host_ascii: 'example.test', port: 443 },
                        document_revision: 1,
                        url_sha256: 'a'.repeat(64),
                    },
                },
            }),
        };
        const reqJson = JSON.stringify({
            schema_version: 1,
            type: 'request',
            request_id: 'req-chunked-1',
            action: {
                action: 'open_page',
                target: {
                    url: 'https://example.test/',
                    origin: { kind: 'https', host_ascii: 'example.test', port: 443 },
                },
            },
        });
        const half = Math.floor(reqJson.length / 2);
        ports[0].emitMessage({
            schema_version: 1,
            type: 'chunk',
            stream_id: 's-1',
            index: 0,
            total: 2,
            data_base64: Buffer.from(reqJson.slice(0, half), 'utf8').toString('base64'),
        });
        ports[0].emitMessage({
            schema_version: 1,
            type: 'chunk',
            stream_id: 's-1',
            index: 1,
            total: 2,
            data_base64: Buffer.from(reqJson.slice(half), 'utf8').toString('base64'),
        });
        await flush();
        assert.equal(ports[0].posted.at(-1).request_id, 'req-chunked-1');
        assert.equal(ports[0].posted.at(-1).ok, true);

        // Host not registered error classifies cleanly and schedules reconnect.
        ports[0].emitDisconnect('Specified native messaging host not found.');
        await flush();
        assert.deepEqual(sessionWrites.at(-1), { connectionState: 'disconnected', lastError: 'host_not_registered' });
        assert.ok([...timers.values()].some(timer => timer.delay === 1000));

        // Manual reconnect message creates a new port.
        onRuntimeMessage({ type: 'lcxbox_reconnect' }, {}, () => {});
        await flush();
        assert.equal(ports.length, 2);

        // Lost mutation response never replays.
        let sent = 0;
        let injected = 0;
        chrome.tabs.sendMessage = async () => { sent++; throw new Error('response lost after action'); };
        chrome.scripting = { executeScript: async () => { injected++; } };
        await assert.rejects(worker.sendToTab(7, { action: 'fill_form' }), /response lost/);
        assert.equal(sent, 1);
        assert.equal(injected, 0);
        await assert.rejects(worker.sendToTab(7, { action: 'describe_page' }), /response lost/);
        assert.equal(sent, 3);
        assert.equal(injected, 1);

        // Connection invalidation during read prevents creation.
        let allowed = true;
        chrome.permissions = { contains: async () => { allowed = false; return true; } };
        chrome.tabs.query = async () => [];
        let created = 0;
        chrome.tabs.create = async () => { created++; return { id: 8 }; };
        await assert.rejects(
            worker.execute(
                { action: 'open_page', target: { url: 'https://example.test/' } },
                () => { if (!allowed) throw new Error('bridge_disconnected'); },
            ),
            /bridge_disconnected/,
        );
        assert.equal(created, 0);

        // Profile storage failure during reconnect retries gracefully.
        rejectProfile = true;
        timers.clear();
        onRuntimeMessage({ type: 'lcxbox_reconnect' }, {}, () => {});
        await flush();
        assert.equal(ports.length, 2, 'profile failure must not open port');
        assert.ok([...timers.values()].some(timer => timer.delay === 1000), 'profile failure schedules retry');
    } finally {
        for (const [key, descriptor] of originals) {
            if (descriptor) Object.defineProperty(globalThis, key, descriptor);
            else delete globalThis[key];
        }
    }
});
