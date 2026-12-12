import { permissionPatternForUrl } from "./host-permissions.js";

const status = document.querySelector("#status");
const connectionState = document.querySelector("#connection-state");
const connectionHint = document.querySelector("#connection-hint");

function message(key, substitutions) {
    return chrome.i18n.getMessage(key, substitutions) || key;
}

for (const element of document.querySelectorAll("[data-i18n]")) {
    element.textContent = message(element.dataset.i18n);
}
document.documentElement.lang = chrome.i18n.getUILanguage();

async function refreshConnectionState() {
    const stored = await chrome.storage.session.get(["connectionState", "lastError"]);
    const state = stored.connectionState || "disconnected";
    connectionState.textContent = message(`connection_${state}`);
    const hintKey = state === "disconnected" && stored.lastError ? `connectionHint_${stored.lastError}` : "";
    const hintText = hintKey ? chrome.i18n.getMessage(hintKey) : "";
    if (hintText) {
        connectionHint.textContent = hintText;
        connectionHint.hidden = false;
    } else {
        connectionHint.textContent = "";
        connectionHint.hidden = true;
    }
}

chrome.storage.onChanged.addListener((_changes, area) => {
    if (area === "session") void refreshConnectionState();
});
void refreshConnectionState();

document.querySelector("#reconnect").addEventListener("click", async () => {
    try {
        await chrome.runtime.sendMessage({ type: "lcxbox_reconnect" });
        status.textContent = message("reconnectTriggered");
    } catch {
        status.textContent = message("reconnectFailed");
    }
});

document.querySelector("#allow-site").addEventListener("click", async () => {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (!tab?.url) {
        status.textContent = message("noActivePage");
        return;
    }
    const url = new URL(tab.url);
    if (url.protocol !== "https:" && url.protocol !== "http:") {
        status.textContent = message("webOnly");
        return;
    }
    const originPattern = permissionPatternForUrl(tab.url);
    const granted = await chrome.permissions.request({ origins: [originPattern] });
    if (!granted) {
        status.textContent = message("siteDenied");
        return;
    }
    await chrome.scripting.executeScript({ target: { tabId: tab.id }, files: ["src/content-script.js"] });
    status.textContent = message("siteAllowed", [url.origin]);
});

document.querySelector("#allow-all-web").addEventListener("click", async () => {
    try {
        // Request directly from the click to preserve Chrome's user gesture.
        const granted = await chrome.permissions.request({ origins: ["https://*/*", "http://*/*"] });
        status.textContent = message(granted ? "allWebAllowed" : "siteDenied");
    } catch {
        status.textContent = message("permissionRequestFailed");
    }
});
