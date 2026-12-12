import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import { parseHostCommand } from "../src/protocol.js";
import {
    assertHostPermissionForUrl,
    assertTabHostPermission,
    browserOriginMatchesUrl,
    permissionPatternForUrl
} from "../src/host-permissions.js";

function openCommand() {
    return {
        schema_version: 1,
        type: "request",
        request_id: "request-1",
        action: {
            action: "open_page",
            target: {
                url: "https://app.example.test/workspace/0/",
                origin: { kind: "https", host_ascii: "app.example.test", port: 443 }
            }
        }
    };
}

function extensionChrome(overrides = {}) {
    const event = { addListener() {}, removeListener() {} };
    return {
        alarms: {
            clear: async () => true,
            create: async () => undefined,
            onAlarm: event
        },
        permissions: {
            contains: async () => true
        },
        runtime: {
            id: "fixture-extension",
            onMessage: event,
            getManifest: () => ({ version: "0.1.0" }),
            onInstalled: event,
            onStartup: event
        },
        scripting: {
            executeScript: async () => undefined
        },
        storage: {
            local: {
                get: async () => ({}),
                set: async () => undefined
            },
            onChanged: event,
            session: {
                get: async () => ({}),
                set: async () => undefined
            }
        },
        tabs: {
            create: async () => ({ id: 1, status: "complete" }),
            get: async () => ({ id: 1, status: "complete", url: "https://example.com/" }),
            onUpdated: event,
            query: async () => [],
            sendMessage: async () => ({ ok: true, result: {} }),
            update: async () => ({})
        },
        ...overrides
    };
}

test("accepts the closed typed browser command", () => {
    assert.deepEqual(parseHostCommand(JSON.stringify(openCommand())), openCommand());
});

test("rejects arbitrary script and unknown fields", () => {
    const command = openCommand();
    command.action.evaluate_script = "document.cookie";
    assert.throws(() => parseHostCommand(command), /unsupported_action/u);
});

test("rejects credentials and a mismatched origin", () => {
    const command = openCommand();
    command.action.target.url = "https://user:secret@app.example.test/workspace";
    assert.throws(() => parseHostCommand(command), /invalid_navigation_target/u);
    command.action.target.url = "https://app.example.test/workspace";
    command.action.target.origin.host_ascii = "other.example.test";
    assert.throws(() => parseHostCommand(command), /origin_mismatch/u);
});

test("accepts generic activate_element without activation_class", () => {
    const command = {
        schema_version: 1,
        type: "request",
        request_id: "request-2",
        action: {
            action: "activate_element",
            page: {
                page_id: "tab-1",
                page_incarnation: "document-1",
                document_revision: 2
            },
            element: {
                page_id: "tab-1",
                page_incarnation: "document-1",
                document_revision: 2,
                element_id: "button-1"
            }
        }
    };
    assert.deepEqual(parseHostCommand(command), command);
    command.action.activation_class = { kind: "send_external" };
    assert.throws(() => parseHostCommand(command), /unsupported_action/u);
});

test("accepts fill_form with optional boolean commit_enter", () => {
    const ref = {
        page_id: "tab-1",
        page_incarnation: "document-1",
        document_revision: 2,
        element_id: "field-1"
    };
    const base = {
        schema_version: 1,
        type: "request",
        request_id: "request-fill",
        action: {
            action: "fill_form",
            page: { page_id: "tab-1", page_incarnation: "document-1", document_revision: 2 },
            fields: [{ element: ref, value: "alice@example.test", commit_enter: true }]
        }
    };
    assert.deepEqual(parseHostCommand(base), base);
    const minimal = structuredClone(base);
    delete minimal.action.fields[0].commit_enter;
    assert.deepEqual(parseHostCommand(minimal), minimal);

    const badCommit = structuredClone(base);
    badCommit.action.fields[0].commit_enter = "yes";
    assert.throws(() => parseHostCommand(badCommit), /invalid_form_fields/u);
});

test("upload_file enforces the 16 MiB size cap", () => {
    const limit = 16 * 1024 * 1024;
    const base = {
        schema_version: 1,
        type: "request",
        request_id: "request-upload",
        action: {
            action: "upload_file",
            page: { page_id: "tab-1", page_incarnation: "document-1", document_revision: 2 },
            element: {
                page_id: "tab-1",
                page_incarnation: "document-1",
                document_revision: 2,
                element_id: "file-1"
            },
            file_name: "report.pdf",
            media_type: "application/pdf",
            size_bytes: limit,
            digest_sha256: "a".repeat(64),
            bytes_base64: "AAAA"
        }
    };
    assert.deepEqual(parseHostCommand(base), base);
    const oversized = structuredClone(base);
    oversized.action.size_bytes = limit + 1;
    assert.throws(() => parseHostCommand(oversized), /invalid_upload/u);
});

test("manifest keeps tab access user-scoped and excludes privileged browser surfaces", async () => {
    const manifest = JSON.parse(await readFile(new URL("../manifest.json", import.meta.url), "utf8"));
    assert.deepEqual([...manifest.permissions].sort(), ["activeTab", "alarms", "nativeMessaging", "scripting", "storage"]);
    assert.equal(typeof manifest.key, "string");
    assert.ok(Buffer.from(manifest.key, "base64").length > 64);
    for (const forbidden of ["tabs", "debugger", "cookies", "history", "webRequest", "downloads"]) {
        assert.equal(manifest.permissions.includes(forbidden), false);
    }
    assert.equal(manifest.host_permissions.includes("<all_urls>"), false);
    assert.deepEqual([...manifest.host_permissions].sort(), ["http://127.0.0.1/*", "http://localhost/*"]);
    assert.deepEqual(manifest.optional_host_permissions, ["https://*/*", "http://*/*"]);
});

test("MV3 reconnect uses an alarm that survives service-worker suspension", async () => {
    const worker = await readFile(new URL("../src/service-worker.js", import.meta.url), "utf8");
    assert.match(worker, /chrome\.alarms\.create\(RECONNECT_ALARM/u);
    assert.match(worker, /chrome\.alarms\.onAlarm\.addListener/u);
    assert.ok(worker.includes("await withTimeout(chrome.alarms.clear(RECONNECT_ALARM),"));
});

test("host permission patterns stay least-privilege while exact ports remain runtime-bound", () => {
    assert.equal(permissionPatternForUrl("https://Example.com:8443/path"), "https://example.com/*");
    assert.equal(
        browserOriginMatchesUrl(
            { kind: "https", host_ascii: "example.com", port: 8443 },
            "https://example.com:8443/path"
        ),
        true
    );
    assert.equal(
        browserOriginMatchesUrl(
            { kind: "https", host_ascii: "example.com", port: 443 },
            "https://example.com:8443/path"
        ),
        false
    );
    assert.equal(permissionPatternForUrl("http://[::1]:8091/path"), "http://[::1]/*");
    assert.equal(
        browserOriginMatchesUrl(
            { kind: "http_loopback", host_ascii: "::1", port: 8091 },
            "http://[::1]:8091/path"
        ),
        true
    );
});

test("popup requests the same port-independent least-privilege match pattern", async () => {
    const popup = await readFile(new URL("../src/popup.js", import.meta.url), "utf8");
    const html = await readFile(new URL("../src/popup.html", import.meta.url), "utf8");
    assert.match(popup, /permissionPatternForUrl\(tab\.url\)/u);
    assert.doesNotMatch(popup, /`\$\{url\.origin\}\/\*`/u);
    assert.match(html, /<script type="module" src="popup\.js"><\/script>/u);
});

test("revoked host permission rejects before any browser action is dispatched", async () => {
    let permissionChecks = 0;
    const chromeApi = {
        permissions: {
            contains: async ({ origins }) => {
                permissionChecks += 1;
                assert.deepEqual(origins, ["https://example.com/*"]);
                return false;
            }
        }
    };

    await assert.rejects(
        () => assertHostPermissionForUrl(chromeApi, "https://example.com/report"),
        /host_permission_revoked/u
    );
    assert.equal(permissionChecks, 1);
});

test("service worker consults live permission before opening a target tab", async () => {
    let createdTabs = 0;
    globalThis.chrome = extensionChrome({
        permissions: { contains: async () => false },
        tabs: {
            ...extensionChrome().tabs,
            create: async () => {
                createdTabs += 1;
                return { id: 1, status: "complete" };
            }
        }
    });
    const workerUrl = new URL("../src/service-worker.js?permission-revoke-test", import.meta.url);
    const { execute } = await import(workerUrl);

    await assert.rejects(() => execute(openCommand().action), /host_permission_revoked/u);
    assert.equal(createdTabs, 0);
    await Promise.resolve();
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("open retries only the read-only descriptor on one newly created tab", async () => {
    let createdTabs = 0;
    let injectedScripts = 0;
    let messageAttempts = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            create: async () => {
                createdTabs += 1;
                return { id: 9, status: "complete" };
            },
            get: async () => ({
                id: 9,
                status: "complete",
                url: "https://app.example.test/workspace/0/#inbox"
            }),
            sendMessage: async (_tabId, message) => {
                messageAttempts += 1;
                assert.equal(message.action.action, "describe_page");
                if (messageAttempts <= 2) {
                    throw new Error("Receiving end does not exist");
                }
                return {
                    ok: true,
                    result: {
                        page: {
                            page_id: null,
                            page_incarnation: "example-document",
                            origin: { kind: "https", host_ascii: "app.example.test", port: 443 },
                            document_revision: 1,
                            url_sha256: "c".repeat(64)
                        }
                    }
                };
            }
        },
        scripting: {
            executeScript: async () => {
                injectedScripts += 1;
            }
        }
    });
    const workerUrl = new URL("../src/service-worker.js?descriptor-retry-test", import.meta.url);
    const { execute } = await import(workerUrl);

    const result = await execute(openCommand().action);

    assert.equal(createdTabs, 1);
    assert.equal(injectedScripts, 1);
    assert.equal(messageAttempts, 3);
    assert.equal(result.page.page_id, "tab-9");
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("descriptor retry shares one deadline across message and injection fallback", async () => {
    let messageAttempts = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            get: async () => ({ id: 12, status: "loading", url: "https://chat.example.test/" }),
            sendMessage: async () => {
                messageAttempts += 1;
                return new Promise(() => {});
            }
        }
    });
    const workerUrl = new URL("../src/service-worker.js?descriptor-deadline-test", import.meta.url);
    const { describeTabWithRetry } = await import(workerUrl);
    const startedAt = Date.now();

    await assert.rejects(
        () => describeTabWithRetry(12, 40, 1),
        /content_script_timeout/u
    );

    assert.ok(Date.now() - startedAt < 150);
    assert.ok(messageAttempts >= 1);
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("an unresponsive status lookup cannot extend the navigation settle deadline", async () => {
    let tabLookups = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            get: async () => {
                tabLookups += 1;
                return new Promise(() => {});
            }
        }
    });
    const workerUrl = new URL("../src/service-worker.js?navigation-settle-budget-test", import.meta.url);
    const { waitForComplete } = await import(workerUrl);
    const startedAt = Date.now();

    const tabId = await waitForComplete({ id: 14, status: "loading" }, 20);

    assert.equal(tabId, 14);
    assert.equal(tabLookups, 1);
    assert.ok(Date.now() - startedAt < 150);
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("open_page reuses the exact existing target after an unknown prior open", async () => {
    let createdTabs = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            create: async () => {
                createdTabs += 1;
                return { id: 23, status: "complete" };
            },
            query: async () => [{
                id: 22,
                status: "complete",
                url: "https://app.example.test/workspace/0/#inbox"
            }],
            sendMessage: async () => ({
                ok: true,
                result: {
                    page: {
                        page_id: null,
                        page_incarnation: "example-document",
                        origin: { kind: "https", host_ascii: "app.example.test", port: 443 },
                        document_revision: 1,
                        url_sha256: "c".repeat(64)
                    }
                }
            })
        }
    });
    const workerUrl = new URL("../src/service-worker.js?reuse-existing-target-test", import.meta.url);
    const { execute } = await import(workerUrl);

    const result = await execute(openCommand().action);

    assert.equal(createdTabs, 0);
    assert.equal(result.page.page_id, "tab-22");
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("open_page reuses the remembered tab after an exact target redirects", async () => {
    let createdTabs = 0;
    const target = "https://portal.example.test/";
    globalThis.chrome = extensionChrome({
        storage: {
            ...extensionChrome().storage,
            session: {
                get: async () => ({
                    openedTargetTabs: {
                        [target]: {
                            tabId: 31,
                            requestId: "request-1",
                            phase: "confirmed",
                            finalUrl: "https://chat.example.test/client/workspace/channel"
                        }
                    }
                }),
                set: async () => undefined
            }
        },
        tabs: {
            ...extensionChrome().tabs,
            create: async () => {
                createdTabs += 1;
                return { id: 32, status: "complete" };
            },
            get: async () => ({
                id: 31,
                status: "complete",
                url: "https://chat.example.test/client/workspace/channel"
            }),
            query: async () => [],
            sendMessage: async () => ({
                ok: true,
                result: {
                    page: {
                        page_id: null,
                        page_incarnation: "chat-document",
                        origin: { kind: "https", host_ascii: "chat.example.test", port: 443 },
                        document_revision: 1,
                        url_sha256: "d".repeat(64)
                    }
                }
            })
        }
    });
    const workerUrl = new URL("../src/service-worker.js?reuse-redirected-target-test", import.meta.url);
    const { execute } = await import(workerUrl);
    const action = openCommand().action;
    action.target = {
        url: target,
        origin: { kind: "https", host_ascii: "portal.example.test", port: 443 }
    };

    const result = await execute(action, () => {}, "request-1");

    assert.equal(createdTabs, 0);
    assert.equal(result.page.page_id, "tab-31");
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("same-origin user navigation becomes stale before a typed navigate action", async () => {
    let updatedTabs = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            get: async () => ({ id: 7, status: "complete", url: "https://example.com/new-document" }),
            sendMessage: async (_tabId, message) => {
                assert.equal(message.action.action, "describe_page");
                return {
                    ok: true,
                    result: {
                        page: {
                            page_id: null,
                            page_incarnation: "new-document",
                            origin: { kind: "https", host_ascii: "example.com", port: 443 },
                            document_revision: 1,
                            url_sha256: "b".repeat(64)
                        }
                    }
                };
            },
            update: async () => {
                updatedTabs += 1;
                return {};
            }
        }
    });
    const workerUrl = new URL("../src/service-worker.js?permission-revoke-test", import.meta.url);
    const { execute } = await import(workerUrl);
    const action = {
        action: "navigate_page",
        page: {
            page_id: "tab-7",
            page_incarnation: "old-document",
            origin: { kind: "https", host_ascii: "example.com", port: 443 },
            document_revision: 1,
            url_sha256: "a".repeat(64)
        },
        target: {
            url: "https://example.com/next",
            origin: { kind: "https", host_ascii: "example.com", port: 443 }
        }
    };

    await assert.rejects(() => execute(action), /stale_page_ref/u);
    assert.equal(updatedTabs, 0);
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("snapshot rejects a missing observation after refreshing same-origin navigation", async () => {
    let snapshotReads = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            get: async () => ({ id: 7, status: "complete", url: "https://example.com/new-document" }),
            sendMessage: async (_tabId, message) => {
                if (message.action.action === "take_snapshot") {
                    snapshotReads += 1;
                    return { ok: true, result: {} };
                }
                assert.equal(message.action.action, "describe_page");
                return {
                    ok: true,
                    result: {
                        page: {
                            page_id: null,
                            page_incarnation: "new-document",
                            origin: { kind: "https", host_ascii: "example.com", port: 443 },
                            document_revision: 1,
                            url_sha256: "b".repeat(64)
                        }
                    }
                };
            }
        }
    });
    const workerUrl = new URL("../src/service-worker.js?snapshot-stale-page-test", import.meta.url);
    const { execute } = await import(workerUrl);
    const action = {
        action: "take_snapshot",
        page: {
            page_id: "tab-7",
            page_incarnation: "old-document",
            origin: { kind: "https", host_ascii: "example.com", port: 443 },
            document_revision: 1,
            url_sha256: "a".repeat(64)
        },
        max_elements: 16
    };

    await assert.rejects(() => execute(action), /page_scope_changed/u);
    assert.equal(snapshotReads, 1);
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("an injected tab becomes unusable immediately after host permission revocation", async () => {
    let permissionChecks = 0;
    const chromeApi = {
        tabs: {
            get: async (tabId) => {
                assert.equal(tabId, 7);
                return { id: 7, url: "https://example.com/injected-before-revoke" };
            }
        },
        permissions: {
            contains: async () => {
                permissionChecks += 1;
                return false;
            }
        }
    };

    await assert.rejects(
        () => assertTabHostPermission(
            chromeApi,
            7,
            { kind: "https", host_ascii: "example.com", port: 443 }
        ),
        /host_permission_revoked/u
    );
    assert.equal(permissionChecks, 1);
});

test("a tab navigated by the user fails stale before its new origin permission is queried", async () => {
    let permissionChecks = 0;
    const chromeApi = {
        tabs: {
            get: async () => ({ id: 7, url: "https://attacker.example/" })
        },
        permissions: {
            contains: async () => {
                permissionChecks += 1;
                return true;
            }
        }
    };

    await assert.rejects(
        () => assertTabHostPermission(
            chromeApi,
            7,
            { kind: "https", host_ascii: "example.com", port: 443 }
        ),
        /stale_page_ref/u
    );
    assert.equal(permissionChecks, 0);
});

test("page URL hash change invalidates samePageObservation while preserving sameReadScope", async () => {
    globalThis.chrome = extensionChrome();
    try {
        const { samePageObservation } = await import("../src/service-worker.js?url-binding-test");
        const page = {
            page_id: "tab-7",
            page_incarnation: "same-document",
            document_revision: 2,
            url_sha256: "a".repeat(64),
            origin: { kind: "https", host_ascii: "app.example.test", port: 443 }
        };
        assert.equal(samePageObservation(page, { ...page }), true);
        assert.equal(samePageObservation(page, { ...page, url_sha256: "b".repeat(64) }), false);
        assert.equal(samePageObservation(page, { ...page, document_revision: 3 }), false);
    } finally {
        await new Promise(resolve => setImmediate(resolve));
        delete globalThis.chrome;
    }
});

test("navigation already completed before listener registration is detected by a bounded status read", async () => {
    const listeners = new Set();
    let lookups = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            onUpdated: {
                addListener: listener => listeners.add(listener),
                removeListener: listener => listeners.delete(listener)
            },
            get: async id => {
                assert.equal(listeners.size, 1);
                lookups++;
                return { id, status: "complete" };
            }
        }
    });
    try {
        const { waitForComplete } = await import("../src/service-worker.js?completed-before-listener-test");
        assert.equal(await waitForComplete({ id: 14, status: "loading" }, 1000), 14);
        assert.equal(lookups, 1);
        assert.equal(listeners.size, 0);
    } finally {
        await new Promise(resolve => setImmediate(resolve));
        delete globalThis.chrome;
    }
});


test("a missing completion event is recovered by serial status reads", async () => {
    let lookups = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            get: async id => ({ id, status: ++lookups === 1 ? "loading" : "complete" })
        }
    });
    try {
        const { waitForComplete } = await import("../src/service-worker.js?missing-completion-event-test");
        assert.equal(await waitForComplete({ id: 14, status: "loading" }, 1000), 14);
        assert.equal(lookups, 2);
    } finally {
        await new Promise(resolve => setImmediate(resolve));
        delete globalThis.chrome;
    }
});

test("a late loading status cannot restart polling after the navigation deadline", async () => {
    let release;
    let lookups = 0;
    globalThis.chrome = extensionChrome({
        tabs: {
            ...extensionChrome().tabs,
            get: () => {
                lookups++;
                return new Promise(resolve => { release = resolve; });
            }
        }
    });
    try {
        const { waitForComplete } = await import("../src/service-worker.js?late-navigation-status-test");
        assert.equal(await waitForComplete({ id: 14, status: "loading" }, 20), 14);
        release({ id: 14, status: "loading" });
        await new Promise(resolve => setTimeout(resolve, 300));
        assert.equal(lookups, 1);
    } finally {
        delete globalThis.chrome;
    }
});


test("HTTP targets support LAN hosts while preserving origin boundaries", () => {
    const command = openCommand();
    command.action.target = { url: "http://192.168.1.20:8080/app", origin: { kind: "http", host_ascii: "192.168.1.20", port: 8080 } };
    assert.deepEqual(parseHostCommand(command), command);
    assert.equal(permissionPatternForUrl(command.action.target.url), "http://192.168.1.20/*");
    for (const changed of [{ kind: "https" }, { port: 80 }, { host_ascii: "other.test" }]) {
        const invalid = structuredClone(command);
        Object.assign(invalid.action.target.origin, changed);
        assert.throws(() => parseHostCommand(invalid), /origin_mismatch/u);
    }
    command.action.target.url = "file:///tmp/file";
    assert.throws(() => parseHostCommand(command), /invalid_navigation_target/u);
});

function recoveryPage(overrides = {}) {
    return { page_id: 'tab-7', page_incarnation: 'old-document', document_revision: 1,
        origin: { kind: 'https', host_ascii: 'example.com', port: 443 },
        url_sha256: 'a'.repeat(64), ...overrides };
}

test('snapshot refreshes navigation within the approved tab origin', async () => {
    const old = recoveryPage();
    const current = recoveryPage({ page_incarnation: 'new-document', document_revision: 2, url_sha256: 'b'.repeat(64) });
    const actions = [];
    globalThis.chrome = extensionChrome({ tabs: { ...extensionChrome().tabs,
        sendMessage: async (_id, { action }) => {
            actions.push(action);
            return { ok: true, result: action.action === 'describe_page' ? { page: current } : { snapshot: { page: current, elements: [] } } };
        }
    }});
    try {
        const { execute } = await import('../src/service-worker.js?refresh-snapshot');
        const result = await execute({ action: 'take_snapshot', page: old, max_elements: 60 });
        assert.equal(result.snapshot.page.page_incarnation, 'new-document');
        assert.equal(actions[1].page.page_incarnation, 'new-document');
        await assert.rejects(() => execute({ action: 'activate_element', page: old }), /stale_page_ref/);
        assert.equal(actions.filter(a => a.action === 'activate_element').length, 0);
    } finally { delete globalThis.chrome; }
});

test('snapshot refuses cross-origin refresh', async () => {
    const current = recoveryPage({ origin: { kind: 'https', host_ascii: 'private.example', port: 443 } });
    let snapshots = 0;
    globalThis.chrome = extensionChrome({tabs:{...extensionChrome().tabs,
        sendMessage: async (_id,{action}) => { if(action.action === 'take_snapshot') snapshots++; return {ok:true,result:{page:current}}; }
    }});
    const { execute } = await import('../src/service-worker.js?scope-refresh');
    await assert.rejects(() => execute({action:'take_snapshot',page:recoveryPage(),max_elements:60}), /page_scope_changed/);
    assert.equal(snapshots,0);
    delete globalThis.chrome;
});

test('lost click response never injects and replays the mutation', async () => {
    let clicks=0, injections=0;
    globalThis.chrome = extensionChrome({
        scripting:{executeScript:async()=>{injections++;}},
        tabs:{...extensionChrome().tabs, sendMessage:async(_id,{action})=>{
            if(action.action==='describe_page') return {ok:true,result:{page:recoveryPage()}};
            clicks++; throw new Error('message port closed after navigation');
        }}
    });
    try {
        const {execute}=await import('../src/service-worker.js?no-mutation-replay');
        await assert.rejects(()=>execute({action:'activate_element',page:recoveryPage()}),/message port closed/);
        assert.equal(clicks,1); assert.equal(injections,0);
    } finally {delete globalThis.chrome;}
});

function rememberedChrome({ entry, tabUrl, permitted = true, onCreate = () => {} }) {
    const target = "https://portal.example.test/";
    let stored = { openedTargetTabs: { [target]: entry } };
    return {
        target,
        stored: () => stored,
        chrome: extensionChrome({
            permissions: {
                contains: async ({ origins }) => permitted || origins[0] === "https://portal.example.test/*"
            },
            storage: {
                ...extensionChrome().storage,
                session: {
                    get: async () => stored,
                    set: async value => { stored = { ...stored, ...value }; }
                }
            },
            tabs: {
                ...extensionChrome().tabs,
                create: async () => {
                    onCreate();
                    return { id: 40, status: "complete" };
                },
                get: async (id) => ({
                    id,
                    status: "complete",
                    url: id === 31 ? tabUrl : "https://portal.example.test/"
                }),
                query: async () => [],
                sendMessage: async () => ({
                    ok: true,
                    result: {
                        page: {
                            page_id: null,
                            page_incarnation: "document",
                            origin: { kind: "https", host_ascii: "chat.example.test", port: 443 },
                            document_revision: 1,
                            url_sha256: "d".repeat(64)
                        }
                    }
                })
            }
        })
    };
}

function redirectTargetAction(target) {
    const action = openCommand().action;
    action.target = {
        url: target,
        origin: { kind: "https", host_ascii: "portal.example.test", port: 443 }
    };
    return action;
}

test("a remembered tab is never adopted by a different request", async () => {
    let createdTabs = 0;
    const fixture = rememberedChrome({
        entry: {
            tabId: 31,
            requestId: "request-1",
            phase: "confirmed",
            finalUrl: "https://chat.example.test/client/workspace/channel"
        },
        tabUrl: "https://chat.example.test/client/workspace/channel",
        onCreate: () => { createdTabs += 1; }
    });
    globalThis.chrome = fixture.chrome;
    const { execute } = await import(new URL("../src/service-worker.js?other-request-test", import.meta.url));

    const result = await execute(redirectTargetAction(fixture.target), () => {}, "request-2");

    assert.equal(createdTabs, 1);
    assert.equal(result.page.page_id, "tab-40");
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("a remembered tab the user navigated elsewhere is outcome unknown, not a new tab", async () => {
    for (const entry of [
        // Interrupted after a redirect that was never confirmed.
        { tabId: 31, requestId: "request-1", phase: "pending" },
        // Confirmed, then navigated by the user before the retry.
        {
            tabId: 31,
            requestId: "request-1",
            phase: "confirmed",
            finalUrl: "https://chat.example.test/client/workspace/channel"
        }
    ]) {
        let createdTabs = 0;
        const fixture = rememberedChrome({
            entry,
            tabUrl: "https://unrelated.example/inbox",
            onCreate: () => { createdTabs += 1; }
        });
        globalThis.chrome = fixture.chrome;
        const { execute } = await import(new URL(`../src/service-worker.js?navigated-${entry.phase}`, import.meta.url));

        await assert.rejects(
            () => execute(redirectTargetAction(fixture.target), () => {}, "request-1"),
            /open_page_outcome_unknown/u
        );
        assert.equal(createdTabs, 0);
        // The navigated tab is spent: a retry of any request no longer sees it.
        assert.deepEqual(fixture.stored().openedTargetTabs, {});
        await new Promise(resolve => setImmediate(resolve));
        delete globalThis.chrome;
    }
});

test("an interrupted open of the same request resumes on its still-loading target tab", async () => {
    let createdTabs = 0;
    const fixture = rememberedChrome({
        entry: { tabId: 31, requestId: "request-1", phase: "pending" },
        tabUrl: "https://portal.example.test/",
        onCreate: () => { createdTabs += 1; }
    });
    globalThis.chrome = fixture.chrome;
    const { execute } = await import(new URL("../src/service-worker.js?pending-same-request", import.meta.url));

    const result = await execute(redirectTargetAction(fixture.target), () => {}, "request-1");

    assert.equal(createdTabs, 0);
    assert.equal(result.page.page_id, "tab-31");
    const confirmed = fixture.stored().openedTargetTabs[fixture.target];
    assert.equal(confirmed.phase, "confirmed");
    assert.equal(confirmed.finalUrl, "https://portal.example.test/");
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("reusing a remembered tab rechecks host permission for its current origin", async () => {
    const fixture = rememberedChrome({
        entry: {
            tabId: 31,
            requestId: "request-1",
            phase: "confirmed",
            finalUrl: "https://chat.example.test/client/workspace/channel"
        },
        tabUrl: "https://chat.example.test/client/workspace/channel",
        permitted: false
    });
    globalThis.chrome = fixture.chrome;
    const { execute } = await import(new URL("../src/service-worker.js?revoked-remembered", import.meta.url));

    await assert.rejects(
        () => execute(redirectTargetAction(fixture.target), () => {}, "request-1"),
        /host_permission_revoked/u
    );
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});

test("closing a remembered tab forgets it", async () => {
    const fixture = rememberedChrome({
        entry: {
            tabId: 31,
            requestId: "request-1",
            phase: "confirmed",
            finalUrl: "https://chat.example.test/client/workspace/channel"
        },
        tabUrl: "https://chat.example.test/client/workspace/channel"
    });
    globalThis.chrome = fixture.chrome;
    const { forgetRememberedTab } = await import(new URL("../src/service-worker.js?forget-remembered", import.meta.url));

    await forgetRememberedTab(31);

    assert.deepEqual(fixture.stored().openedTargetTabs, {});
    await new Promise(resolve => setImmediate(resolve));
    delete globalThis.chrome;
});
