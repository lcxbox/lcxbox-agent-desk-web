(() => {
    if (globalThis.__lcxboxBrowserAgentLoaded) {
        return;
    }
    globalThis.__lcxboxBrowserAgentLoaded = true;
    function randomId() {
        const bytes = crypto.getRandomValues(new Uint8Array(16));
        bytes[6] = (bytes[6] & 15) | 64;
        bytes[8] = (bytes[8] & 63) | 128;
        const hex = [...bytes].map(byte => byte.toString(16).padStart(2, "0")).join("");
        return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
    }
    const documentIncarnation = randomId();
    const MAX_ACCESSIBLE_NAME_BYTES = 1024;
    const MAX_FORM_VALUE_BYTES = 64 * 1024;
    const MAX_SNAPSHOT_TOTAL_BYTES = 256 * 1024;
    const textEncoder = new TextEncoder();
    let documentRevision = 1;
    let elements = new Map();
    let elementIds = new WeakMap();

    function boundedText(value, maximum = 1024, onTruncated) {
        const normalized = String(value || "").replace(/\s+/gu, " ").trim();
        const bytes = textEncoder.encode(normalized);
        if (bytes.length <= maximum) return normalized;
        onTruncated?.();
        let end = maximum;
        while (end > 0 && (bytes[end] & 0xc0) === 0x80) end -= 1;
        return new TextDecoder().decode(bytes.slice(0, end));
    }

    function isFileInput(element) {
        if (!element) return false;
        const tag = element.tagName?.toLowerCase();
        const type = (element.type || element.getAttribute?.("type"))?.toLowerCase();
        return tag === "input" && type === "file";
    }

    function roleOf(element) {
        const role = element.getAttribute("role")?.toLowerCase();
        const tag = element.tagName.toLowerCase();
        const type = element.getAttribute("type")?.toLowerCase();
        if (role === "button" || tag === "button") return "button";
        if (role === "link" || tag === "a") return "link";
        if (role === "checkbox" || type === "checkbox") return "checkbox";
        if (role === "combobox" || tag === "select") return "combobox";
        if (role === "option" || tag === "option") return "option";
        if (role === "tab") return "tab";
        if (role === "dialog") return "dialog";
        if (tag === "input" || tag === "textarea" || element.isContentEditable) return "textbox";
        return "generic";
    }

    function accessibleName(element, role, onTruncated) {
        if (isFileInput(element)) {
            const label = boundedText(
                element.getAttribute("aria-label") ||
                element.getAttribute("title") ||
                element.getAttribute("name") ||
                element.getAttribute("accept"),
                MAX_ACCESSIBLE_NAME_BYTES,
                onTruncated
            );
            return label || "File input";
        }
        const explicit = boundedText(
            element.getAttribute("aria-label") ||
            element.getAttribute("title") ||
            element.getAttribute("placeholder") ||
            element.getAttribute("name"),
            MAX_ACCESSIBLE_NAME_BYTES, onTruncated
        );
        if (explicit) return explicit;
        // Container roles can contain an entire inbox or channel. Never turn
        // their descendant text into an accessible name. Only actionable
        // controls may use their own bounded visible text as a fallback.
        if (!["button", "link", "checkbox", "combobox", "option", "tab", "textbox"].includes(role)) {
            return "";
        }
        return boundedText(element.innerText || element.textContent, MAX_ACCESSIBLE_NAME_BYTES, onTruncated);
    }

    function currentValue(element, onTruncated) {
        if (element instanceof HTMLInputElement && element.type === "password") {
            return null;
        }
        if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement || element instanceof HTMLSelectElement) {
            return boundedText(element.value, MAX_FORM_VALUE_BYTES, onTruncated);
        }
        if (element.isContentEditable) {
            return boundedText(element.innerText, MAX_FORM_VALUE_BYTES, onTruncated);
        }
        return null;
    }

    async function sha256(value) {
        const bytes = new TextEncoder().encode(value);
        return digestBytes(bytes);
    }

    async function digestBytes(bytes) {
        if (crypto.subtle) {
            const digest = await crypto.subtle.digest("SHA-256", bytes);
            return [...new Uint8Array(digest)].map(byte => byte.toString(16).padStart(2, "0")).join("");
        }
        let binary = "";
        for (let offset = 0; offset < bytes.length; offset += 32768) {
            binary += String.fromCharCode(...bytes.subarray(offset, offset + 32768));
        }
        const result = await chrome.runtime.sendMessage({ type: "lcxbox_content_digest", base64: btoa(binary) });
        if (!/^[a-f0-9]{64}$/.test(result?.sha256 ?? "")) throw new Error("digest_unavailable");
        return result.sha256;
    }

    async function pageDescriptor() {
        const url = new URL(location.href);
        return {
            page_id: null,
            page_incarnation: documentIncarnation,
            origin: {
                kind: url.protocol === "https:" ? "https"
                    : ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname) ? "http_loopback" : "http",
                host_ascii: url.hostname.toLowerCase().replace(/^\[|\]$/g, ""),
                port: Number(url.port || (url.protocol === "https:" ? 443 : 80))
            },
            document_revision: documentRevision,
            url_sha256: await sha256(url.href)
        };
    }

    function hasHiddenFlag(node) {
        return Boolean(node.hidden || node.hasAttribute?.("hidden") || node.hasAttribute?.("inert"));
    }

    function hasVisibleAncestorChain(node) {
        let current = node;
        while (current) {
            if (hasHiddenFlag(current)) return false;
            const style = getComputedStyle(current);
            if (style.display === "none" || style.visibility === "hidden") {
                return false;
            }
            if (current === document.body || current.tagName?.toLowerCase() === "body") {
                break;
            }
            current = current.parentElement;
        }
        return true;
    }

    function isVisibleElementBox(node) {
        if (!node || hasHiddenFlag(node)) return false;
        const style = getComputedStyle(node);
        const rect = node.getBoundingClientRect();
        return style.visibility !== "hidden" && style.display !== "none" && rect.width > 0 && rect.height > 0;
    }

    function isDiscoverableFileInput(element) {
        if (!element.isConnected) return false;
        const scopedContainer = element.closest?.("form, [role='dialog']");
        let host = scopedContainer || element.parentElement;
        while (!scopedContainer && host && getComputedStyle(host).display === "contents") {
            host = host.parentElement;
        }
        if (!host) return false;
        return isVisibleElementBox(host) && hasVisibleAncestorChain(host);
    }

    async function snapshot(maxElements) {
        documentRevision += 1;
        elements = new Map();
        elementIds = new WeakMap();
        const selectors = "button,a[href],input,textarea,select,[role],[contenteditable='true']";
        const candidates = [...document.querySelectorAll(selectors)].filter((element) => {
            if (isFileInput(element)) {
                return isDiscoverableFileInput(element);
            }
            return isVisibleElementBox(element);
        });
        const limit = Math.min(maxElements || 64, 512);
        const projected = [];
        let projectedBytes = 0;
        let truncated = false;
        for (const element of candidates) {
            const role = roleOf(element);
            // Field caps are source loss too, even when all elements fit.
            const markTruncated = () => { truncated = true; };
            const name = accessibleName(element, role, markTruncated);
            if (!name) continue;
            const value = currentValue(element, markTruncated);
            const elementBytes = textEncoder.encode(name).length + (value ? textEncoder.encode(value).length : 0);
            if (projected.length >= limit || projectedBytes + elementBytes > MAX_SNAPSHOT_TOTAL_BYTES) {
                truncated = true;
                break;
            }
            const elementId = registerElement(element);
            projected.push({
                element_id: elementId,
                role,
                accessible_name: name,
                value,
                element_revision: documentRevision
            });
            projectedBytes += elementBytes;
        }
        return {
            page: await pageDescriptor(),
            elements: projected,
            truncated,
            captured_at_unix_ms: Date.now()
        };
    }

    function registerElement(element) {
        const existing = elementIds.get(element);
        if (existing) return existing;
        const elementId = randomId();
        elementIds.set(element, elementId);
        elements.set(elementId, element);
        return elementId;
    }

    function resolveElement(reference) {
        if (reference.page_incarnation !== documentIncarnation || reference.document_revision !== documentRevision) {
            throw new Error("stale_element_ref");
        }
        const element = elements.get(reference.element_id);
        if (!element || !element.isConnected) {
            throw new Error("stale_element_ref");
        }
        const role = roleOf(element);
        if (role !== reference.role || accessibleName(element, role) !== reference.accessible_name) {
            throw new Error("stale_element_ref");
        }
        return element;
    }

    function setValue(element, value) {
        if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) {
            const prototype = element instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
            const setter = Object.getOwnPropertyDescriptor(prototype, "value")?.set;
            if (setter) setter.call(element, value);
            else element.value = value;
        } else if (element instanceof HTMLSelectElement) {
            element.value = value;
        } else if (element.isContentEditable) {
            element.focus();
            const selection = getSelection();
            const range = document.createRange();
            range.selectNodeContents(element);
            selection?.removeAllRanges();
            selection?.addRange(range);
            if (!document.execCommand("insertText", false, value)) {
                element.textContent = value;
            }
        } else {
            throw new Error("element_not_editable");
        }
        element.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: value }));
        element.dispatchEvent(new Event("change", { bubbles: true }));
    }

    async function commitEnter(element) {
        element.dispatchEvent(new KeyboardEvent("keydown", {
            key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true
        }));
        element.dispatchEvent(new KeyboardEvent("keyup", {
            key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true
        }));
        await new Promise((resolve) => setTimeout(resolve, 100));
    }

    async function fill(fields) {
        const readback = [];
        for (const field of fields) {
            const element = resolveElement(field.element);
            setValue(element, field.value);
            await new Promise((resolve) => setTimeout(resolve, 50));
            if (field.commit_enter === true) {
                await commitEnter(element);
            }
            element.blur();
            readback.push({
                request_element_id: field.element.element_id,
                request_role: field.element.role,
                request_accessible_name: field.element.accessible_name,
                source_element_id: field.element.element_id,
                kind: "control_value",
                value: currentValue(element) ?? ""
            });
        }
        return readback;
    }

    function decodeBase64(value) {
        const binary = atob(value);
        const bytes = new Uint8Array(binary.length);
        for (let index = 0; index < binary.length; index += 1) {
            bytes[index] = binary.charCodeAt(index);
        }
        return bytes;
    }

    async function upload(action, key) {
        const input = resolveElement(action[key]);
        if (!isFileInput(input)) {
            throw new Error("element_not_file_input");
        }
        const bytes = decodeBase64(action.bytes_base64);
        if (bytes.byteLength !== action.size_bytes) {
            throw new Error("upload_size_mismatch");
        }
        const actualDigest = await digestBytes(bytes);
        if (actualDigest !== action.digest_sha256) {
            throw new Error("upload_digest_mismatch");
        }
        const file = new File([bytes], action.file_name, { type: action.media_type });
        const transfer = new DataTransfer();
        transfer.items.add(file);
        input.files = transfer.files;
        input.dispatchEvent(new Event("input", { bubbles: true }));
        input.dispatchEvent(new Event("change", { bubbles: true }));
        return action.file_name;
    }

    async function handle(action) {
        switch (action.action) {
            case "describe_page":
                return { page: await pageDescriptor() };
            case "take_snapshot":
                return { snapshot: await snapshot(action.max_elements) };
            case "fill_form":
                return { form_readback: await fill(action.fields), snapshot: await snapshot(64) };
            case "upload_file":
            {
                const attachmentFileName = await upload(action, "element");
                const captured = await snapshot(64);
                captured.elements.push({
                    element_id: randomId(),
                    role: "generic",
                    accessible_name: attachmentFileName,
                    value: null,
                    element_revision: captured.page.document_revision
                });
                return { attachment_file_name: attachmentFileName, snapshot: captured };
            }
            case "activate_element":
            {
                const element = resolveElement(action.element);
                element.click();
                await new Promise((resolve) => setTimeout(resolve, 200));
                return { activated: true, snapshot: await snapshot(64) };
            }
            case "wait_for": {
                const deadline = Date.now() + action.timeout_ms;
                while (Date.now() < deadline) {
                    const element = elements.get(action.element.element_id);
                    const present = Boolean(element?.isConnected);
                    const enabled = present && !element.disabled && element.getAttribute("aria-disabled") !== "true";
                    if (
                        (action.state === "present" && present) ||
                        (action.state === "absent" && !present) ||
                        (action.state === "enabled" && enabled) ||
                        (action.state === "disabled" && present && !enabled)
                    ) {
                        return { matched: true, snapshot: await snapshot(64) };
                    }
                    await new Promise((resolve) => setTimeout(resolve, 100));
                }
                throw new Error("wait_timeout");
            }
            default:
                throw new Error("unsupported_action");
        }
    }

    chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
        if (message?.type !== "lcxbox_browser_action") {
            return false;
        }
        void handle(message.action)
            .then((result) => sendResponse({ ok: true, result }))
            .catch((error) => sendResponse({ ok: false, error_code: error instanceof Error ? error.message : "content_script_error" }));
        return true;
    });
})();
