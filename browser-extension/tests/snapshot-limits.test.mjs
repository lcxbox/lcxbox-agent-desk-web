import assert from 'node:assert/strict';
import { webcrypto } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import vm from 'node:vm';

const source = await readFile(new URL('../src/content-script.js', import.meta.url), 'utf8');

async function capture(name, value) {
    class Input {
        tagName = 'INPUT';
        type = 'text';
        isConnected = true;
        constructor() { this.value = value; }
        getAttribute(attribute) { return attribute === 'aria-label' ? name : null; }
        getBoundingClientRect() { return { width: 100, height: 20 }; }
    }
    let listener;
    const context = vm.createContext({
        crypto: webcrypto, TextEncoder, TextDecoder, URL,
        HTMLInputElement: Input, HTMLTextAreaElement: class {}, HTMLSelectElement: class {},
        location: new URL('https://example.test/'),
        document: { querySelectorAll: () => [new Input()] },
        getComputedStyle: () => ({ visibility: 'visible', display: 'block' }),
        chrome: { runtime: { onMessage: { addListener: fn => { listener = fn; } } } },
    });
    vm.runInContext(source, context);
    const response = await new Promise(resolve => listener({
        type: 'lcxbox_browser_action', action: { action: 'take_snapshot', max_elements: 64 },
    }, {}, resolve));
    assert.equal(response.ok, true);
    return response.result.snapshot;
}

test('field clipping marks an otherwise complete single-element snapshot', async () => {
    const exact = await capture('n'.repeat(1024), 'v'.repeat(65536));
    assert.equal(exact.truncated, false);
    for (const [name, value] of [['中'.repeat(400), 'value'], ['name', '中'.repeat(22000)]]) {
        const snapshot = await capture(name, value);
        assert.equal(snapshot.elements.length, 1);
        assert.equal(snapshot.truncated, true);
        assert.ok(new TextEncoder().encode(snapshot.elements[0].accessible_name).length <= 1024);
        assert.ok(new TextEncoder().encode(snapshot.elements[0].value).length <= 65536);
        assert.ok(!snapshot.elements[0].accessible_name.includes('\ufffd'));
        assert.ok(!snapshot.elements[0].value.includes('\ufffd'));
    }
});

function domHarness({ elementsList, styles = new Map() }) {
    class MockElement {
        constructor({ tagName, attributes = {}, rect = { width: 100, height: 24 }, hidden = false, parent = null, dialog = null, value = '' }) {
            this.tagName = tagName;
            this.isConnected = true;
            this.hidden = hidden;
            this.parentElement = parent;
            this.value = value;
            this.type = attributes.type || '';
            this._attrs = attributes;
            this._rect = rect;
            this._dialog = dialog;
            this.events = [];
        }
        getAttribute(name) { return this._attrs[name] ?? null; }
        hasAttribute(name) { return Object.prototype.hasOwnProperty.call(this._attrs, name); }
        getBoundingClientRect() { return this._rect; }
        closest(selector) {
            if (selector.includes('[role=\'dialog\']') || selector.includes('form')) return this._dialog;
            return null;
        }
        focus() {}
        blur() {}
        click() { this.events.push('click'); }
        dispatchEvent(event) {
            this.events.push(event.type === 'keydown' || event.type === 'keyup' ? `${event.type}:${event.key}` : event.type);
            if (event.type === 'keyup' && event.key === 'Enter' && this._clearOnEnter) {
                this.value = '';
            }
            return true;
        }
    }
    class MockInput extends MockElement {}
    class MockTextArea extends MockElement {}
    class MockSelect extends MockElement {}
    class MockKeyboardEvent {
        constructor(type, init = {}) {
            this.type = type;
            Object.assign(this, init);
        }
    }
    class MockInputEvent {
        constructor(type, init = {}) {
            this.type = type;
            Object.assign(this, init);
        }
    }
    class MockEvent {
        constructor(type, init = {}) {
            this.type = type;
            Object.assign(this, init);
        }
    }
    let listener;
    const body = {
        tagName: 'BODY',
        hidden: false,
        parentElement: null,
        hasAttribute: () => false,
        getBoundingClientRect: () => ({ width: 1024, height: 768 }),
    };
    styles.set(body, { display: 'block', visibility: 'visible' });
    const built = elementsList({ MockElement, MockInput, MockTextArea, MockSelect, body });
    const context = vm.createContext({
        crypto: webcrypto, TextEncoder, TextDecoder, URL, atob, btoa, setTimeout, clearTimeout,
        File: class { constructor(parts, name, opts) { this.parts = parts; this.name = name; this.type = opts?.type; } },
        DataTransfer: class { constructor() { this.items = { add: f => this.files.push(f) }; this.files = []; } },
        HTMLInputElement: MockInput, HTMLTextAreaElement: MockTextArea, HTMLSelectElement: MockSelect,
        KeyboardEvent: MockKeyboardEvent, InputEvent: MockInputEvent, Event: MockEvent,
        location: new URL('https://app.example.test/'),
        document: { body, querySelectorAll: () => built.query },
        getComputedStyle: node => styles.get(node) || { display: 'block', visibility: 'visible' },
        chrome: { runtime: { onMessage: { addListener: fn => { listener = fn; } } } },
    });
    vm.runInContext(source, context);
    const send = (action) => new Promise(resolve => listener({ type: 'lcxbox_browser_action', action }, {}, resolve));
    return { send, built };
}

test('hidden file inputs inside visible dialogs/forms or visible parents are discovered, while hidden ancestors are excluded', async () => {
    const styles = new Map();
    const { send } = domHarness({
        styles,
        elementsList: ({ MockInput, MockElement, body }) => {
            const visibleDialog = new MockElement({ tagName: 'DIV', parent: body, rect: { width: 400, height: 300 } });
            const dialogFile = new MockInput({
                tagName: 'INPUT', attributes: { type: 'file', name: 'attachment' },
                rect: { width: 0, height: 0 }, dialog: visibleDialog, parent: visibleDialog
            });
            styles.set(dialogFile, { display: 'none', visibility: 'hidden' });

            const inertAncestor = new MockElement({ tagName: 'DIV', attributes: { inert: '' }, parent: body });
            const hiddenDialog = new MockElement({ tagName: 'DIV', parent: inertAncestor, rect: { width: 400, height: 300 } });
            const inertFile = new MockInput({
                tagName: 'INPUT', attributes: { type: 'file', 'aria-label': 'Hidden inert' },
                rect: { width: 0, height: 0 }, dialog: hiddenDialog, parent: hiddenDialog
            });

            const hiddenWrapper = new MockElement({ tagName: 'DIV', parent: body, rect: { width: 200, height: 40 } });
            styles.set(hiddenWrapper, { display: 'none', visibility: 'visible' });
            const formInsideHidden = new MockElement({ tagName: 'FORM', parent: hiddenWrapper, rect: { width: 200, height: 40 } });
            const ancestorHiddenFile = new MockInput({
                tagName: 'INPUT', attributes: { type: 'file', title: 'Should not appear' },
                rect: { width: 0, height: 0 }, dialog: formInsideHidden, parent: formInsideHidden
            });

            const directParent = new MockElement({ tagName: 'DIV', parent: body, rect: { width: 120, height: 32 } });
            const contentsWrapper = new MockElement({ tagName: 'SPAN', parent: directParent, rect: { width: 0, height: 0 } });
            styles.set(contentsWrapper, { display: 'contents', visibility: 'visible' });
            const acceptFallbackFile = new MockInput({
                tagName: 'INPUT', attributes: { type: 'file', accept: '.pdf' },
                rect: { width: 0, height: 0 }, parent: contentsWrapper
            });

            const bareFile = new MockInput({
                tagName: 'INPUT', attributes: { type: 'file' },
                rect: { width: 0, height: 0 }, parent: directParent
            });

            return { query: [dialogFile, inertFile, ancestorHiddenFile, acceptFallbackFile, bareFile] };
        }
    });

    const snap = await send({ action: 'take_snapshot', max_elements: 64 });
    assert.equal(snap.ok, true);
    assert.deepEqual(
        [...snap.result.snapshot.elements.map(e => e.accessible_name)],
        ['attachment', '.pdf', 'File input']
    );
});

function fullRef(page, el) {
    return {
        ...el,
        page_incarnation: page.page_incarnation,
        document_revision: page.document_revision,
    };
}

test('fill_form supports commit_enter with empty string readback and activate_element clicks Send generically', async () => {
    const styles = new Map();
    const { send, built } = domHarness({
        styles,
        elementsList: ({ MockInput, MockElement, body }) => {
            const toInput = new MockInput({ tagName: 'INPUT', attributes: { type: 'text', 'aria-label': 'To' }, parent: body });
            toInput._clearOnEnter = true;
            const sendBtn = new MockElement({ tagName: 'BUTTON', attributes: { 'aria-label': 'Send' }, parent: body });
            return { query: [toInput, sendBtn], toInput, sendBtn };
        }
    });

    const snap = await send({ action: 'take_snapshot', max_elements: 64 });
    assert.equal(snap.ok, true);
    const [toRef, sendRef] = snap.result.snapshot.elements.map(el => fullRef(snap.result.snapshot.page, el));

    const fillReply = await send({
        action: 'fill_form',
        fields: [{ element: toRef, value: 'alice@example.test', commit_enter: true }]
    });
    assert.equal(fillReply.ok, true);
    assert.ok(built.toInput.events.includes('keydown:Enter'));
    assert.ok(built.toInput.events.includes('keyup:Enter'));
    assert.equal(fillReply.result.form_readback[0].value, '');
    assert.equal('container_element_id' in fillReply.result.form_readback[0], false);

    // Next activation uses latest element reference from fill_form snapshot.
    const latestSend = fillReply.result.snapshot.elements.find(e => e.accessible_name === 'Send') || sendRef;
    const actReply = await send({
        action: 'activate_element',
        element: fullRef(fillReply.result.snapshot.page, latestSend),
    });
    assert.equal(actReply.ok, true);
    assert.equal(actReply.result.activated, true);
    assert.deepEqual(built.sendBtn.events, ['click']);
});

test('upload_file injects File via DataTransfer and rejects digest mismatch', async () => {
    const { send, built } = domHarness({
        elementsList: ({ MockInput, body }) => {
            const fileInput = new MockInput({ tagName: 'INPUT', attributes: { type: 'file', 'aria-label': 'Attachment' }, parent: body });
            return { query: [fileInput], fileInput };
        }
    });
    const snap = await send({ action: 'take_snapshot', max_elements: 64 });
    assert.equal(snap.ok, true);
    const fileRef = fullRef(snap.result.snapshot.page, snap.result.snapshot.elements[0]);
    const payload = Buffer.from('hello attachment', 'utf8');
    const digest = new (await import('node:crypto')).createHash('sha256').update(payload).digest('hex');

    const bad = await send({
        action: 'upload_file',
        element: fileRef,
        file_name: 'hello.txt',
        media_type: 'text/plain',
        size_bytes: payload.length,
        digest_sha256: '0'.repeat(64),
        bytes_base64: payload.toString('base64')
    });
    assert.equal(bad.ok, false);
    assert.equal(bad.error_code, 'upload_digest_mismatch');

    const good = await send({
        action: 'upload_file',
        element: fileRef,
        file_name: 'hello.txt',
        media_type: 'text/plain',
        size_bytes: payload.length,
        digest_sha256: digest,
        bytes_base64: payload.toString('base64')
    });
    assert.equal(good.ok, true);
    assert.equal(good.result.attachment_file_name, 'hello.txt');
    assert.equal(built.fileInput.files.length, 1);
    assert.equal(built.fileInput.files[0].name, 'hello.txt');
});
