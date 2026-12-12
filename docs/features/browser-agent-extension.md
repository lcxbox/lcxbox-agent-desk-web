# Browser Agent extension

The LCXBOX Chrome extension is the only supported browser adapter for AI Agent. It runs in Chrome on the controlled device and connects automatically through Chrome Native Messaging (`com.lcxbox.agent_desk`) to the same-user local IPC endpoint owned by the running LCXBOX host. The legacy WebSocket bridge, pairing-code flow, DevTools MCP adapter, configuration switch, and startup path have been removed.

## Setup

1. Ensure LCXBOX is running on the controlled device (desktop startup automatically registers the per-user Native Messaging host manifest `com.lcxbox.agent_desk`; if needed, run `lcxbox-agent-desk-server browser-host register`, or inspect/remove with `status` / `uninstall`).
2. In Chrome on the controlled device, open `chrome://extensions`, enable Developer mode, choose **Load unpacked**, and select the repository's `browser-extension` directory. Because `manifest.json` pins the extension's RSA public key (`"key"`), Chrome derives the fixed Extension ID matching the Native Messaging host manifest `allowed_origins`.
3. Open the extension popup to confirm it displays **Connected to LCXBOX**. If the host started after Chrome, click **Reconnect** in the popup.
4. Gmail and Slack are built in. For another HTTP/HTTPS site, open that site and choose **Allow current site** (or **Allow all HTTP and HTTPS websites**) in the popup. Chrome owns this permission prompt.

## Security boundary

The extension accepts only the versioned typed actions advertised by AI Agent: open or navigate a page, take a bounded accessibility snapshot, wait for an opaque element, fill reviewed fields, upload exact verified artifact bytes, and activate an opaque element under the applicable grant. It does not expose arbitrary JavaScript, raw DOM, cookies, storage, history, network logs, downloads, or native filesystem paths.

Same-user OS isolation protects the Native Messaging transport: Chrome launches `lcxbox-agent-desk-server` under the signed-in user session and connects to a per-user `0700`/`0600` Unix domain socket (verified via `SO_PEERCRED` / `getpeereid`, and bound to the active GNOME Wayland session on Linux) or a Windows named pipe scoped via SDDL to `SY`/`BA`/user SID with a Medium Integrity Level SACL. Host-to-extension messages exceeding 768 KiB are split along raw UTF-8 slices of at most 512 KiB, Base64-encoded inside typed `chunk` envelopes so every frame stays below Chrome's 1 MiB Native Messaging limit, and reassembled strictly before parsing.

Passwords are never projected. Upload bytes are checked against their size and SHA-256 both before crossing the edge bridge and again inside the extension. Page and element references are bound to the Chrome profile, tab, document incarnation, origin, and revision; navigation or reconnection makes stale references fail closed.

Before filling, uploading or activating a referenced control, the extension checks that its role and accessible name still match the observation. If either changed, the old reference is rejected; observe the page again before requesting a new action.

Gmail and Slack draft preparation never activates Send. Exact-send requires a separately sealed `SendExternal` payload and central authorization. The host-local `computer_use.browser_semantic` ceiling defaults on, while `computer_use.communication_send` defaults off and is independent of draft handoff. Sending also requires the master switch, browser semantic control and a connected Chrome extension; browser actions are unavailable while the extension is disconnected. The worker rechecks the local sending ceiling before dispatch.

The exact-send receipt check excludes success notices and matching messages that already existed before activation, including hidden notices. It requires a new visible acknowledgement. If the page reuses an old acknowledgement or the result cannot be confirmed, the outcome remains unknown; it must not be treated as successful delivery or retried automatically.

Concurrent requests can share a send result only when their idempotency key, snapshot ID and snapshot digest all match. Receipt storage updates are serialized so one completed send cannot overwrite another concurrent receipt. This receipt cache does not establish the outcome of a send interrupted by a browser crash.

Exact-send also requires an identifiable signed-in account. Gmail uses the account address; Slack requires both workspace and member IDs from the visible account control, consistent with the current workspace URL. Missing or ambiguous identity prevents sending. The extension checks the same identity immediately before activation and while waiting for acknowledgement; an account switch after activation leaves the result unknown.

After opening or navigating a page, the extension checks the current loading state as well as completion events. A completion event missed during setup does not require waiting for the full navigation timeout; an unresponsive state query cannot extend that timeout.

If a page action loses its response, the extension does not resend that action. Check the page before requesting a new action. Reconnecting resets the session cleanly and prevents pending commands from starting another browser mutation; an operation already submitted to Chrome may still complete.

Bridge commands have a 32-second total deadline. On expiry the native port disconnects and late continuations cannot submit another action. This does not cancel a browser operation already submitted; its outcome may remain unknown.
