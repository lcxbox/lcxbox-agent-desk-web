# Desktop and browser

## Enable desktop actions on the host

Sign in as owner to the controlled device's own web console (from the device or another computer, for example `http://<device>:8081`) and open **Local AI Policy → Computer Use**. It holds the master switch and the desktop and application capabilities: observing the screen and application interfaces, saved Office and iWork files, open iWork documents (macOS), generic interface actions, and keyboard and mouse fallback (Windows, macOS).

Only the switches that take effect on the device are shown, and the capabilities have no effect while the master switch is off. Generic interface actions, input fallback and Office/iWork document actions also need observation. New devices start with the master switch, the desktop capabilities above, and browser extension control on; each action still needs its own authorization, and the message draft switch below stays off. A device that already saved a switch off keeps it off.

While generic interface actions, input fallback, live iWork control, the browser extension or message drafts (Windows) are on, the device starts watching local keyboard and mouse input when the AI reads the interface or performs an interface action, so the agent yields when you use the device; watching stops once that authorization expires, and with all of these switches off it does not happen. On macOS, watching local input needs the Input Monitoring permission (without it, generic interface actions show a missing permission), and keyboard/mouse fallback and dialog discovery also require macOS Accessibility permission; macOS keyboard and mouse fallback further requires a fresh whole-screen observation from the current conversation.

Saving follows the same rules as the draft permissions below and also invalidates approved device actions that have not run yet, which must then be confirmed again. File operations and undoing a command's file changes do not depend on any of these switches.

Sign in as owner to the controlled device's own web console and open **Local AI Policy → Browser extension and draft permissions**. Read the current policy, explicitly choose the browser extension and draft preparation switches, then save. They take effect only while the Computer Use master switch is on. Saving requires the device worker to acknowledge the same policy revision; capability listings then refresh with the device heartbeat. A conflict or uncertain application requires a new read, without automatic retries.

Only an owner session on the device's own web console can change them; Manager and access-code sessions cannot. Disabling them blocks later undispatched operations; it does not undo actions already submitted to the browser or an app. To automate web apps such as Gmail Web or Slack Web, use the built-in `gmail-web` and `slack-web` platform skills alongside generic browser tools (`browser_navigate`, `browser_snapshot_page`, `browser_wait`, `browser_fill_form`, `browser_upload_file`, and `browser_activate_element`).

The agent suggests Gmail or Slack skills when a selected device can both inspect and interact with web pages. You can also select a skill yourself. Skills provide instructions and grant no device access. When an action needs approval, the system saves it and resumes it after approval. A denied action does not run.

## Wait for a control and check the result

Try “Wait until Save is enabled in this window. Do not click it.” The agent can wait for a control to appear in a window, for a known control to become enabled or for a switch to reach a specific state. Check the scope of repeated observation and the time limit before approving. The default wait is two seconds and the maximum is three. Waiting sends no clicks or keystrokes.

The observation card lists actions the agent can try at that moment. It shows no actions for disabled or protected controls, or when the enabled state could not be read reliably. Some macOS and Windows controls explicitly offer actions without providing an enabled property. The agent can try those actions with authorization. A request to wait until a control is enabled still requires a confirmed enabled state.

A timeout means the requested state was not observed within the time limit. Multiple matches, protected controls and unreadable states can make the result indeterminate. Select the window again or ask for a fresh inspection. A match tells you the state at the time of observation.

If preflight rejects a batch, none of its steps ran. If execution stopped partway through, check which steps completed. A switch already in the desired state needs no change. If a change was submitted but remains unverified, check the current screen before deciding what to do next.

## Select a window or web page

To work with an open document on macOS, choose the device in **Context** and select Numbers, Pages or Keynote. Check which document is in front before the read takes place. If you switch documents, read the intended one again before requesting a change.

If an app is unavailable, check whether it is running, whether macOS allows Automation and whether the app version is supported. On Windows and macOS, explicitly request interaction with a window or visible dialog to use desktop controls or keyboard and mouse fallback (on macOS, visible non-regular single-window dialogs can be inspected—including their window title when permitted—and clicked only when not covered by blocked credential or lock screens). A failed file operation never switches to window control automatically.

Expand a UI observation or tool details in the conversation to view the returned controls by branch. The branch containing the focused control opens automatically on first view. When available, the result shows whether the app is in the foreground, in the background, or hidden. A background app can retain local focus.

A search may also show the focused control within the requested area and containers such as dialogs or lists. These do not count as matches, so a search with no matches can still show focus. A single-control inspection shows only the target and any available container context. Controls with no known parent appear separately.

For complex interfaces, interface inspection supports overview mode, role filtering, and focused-element queries, with compact encoding and concise ancestor paths on returned controls so bounded 32 KiB responses retain more visible controls. Semantic interface actions support up to 20 steps per batch, and background input batches support up to 64 flat steps (accepting standard special-key aliases such as `Return`, `Esc`, `Del`, `Left`, `PgUp`, and `Spacebar`) targeting a window without activating it. Both action paths wait up to 15 seconds for foreground completion before promoting to a background task, and waiting on a background task (`background_wait_task`) sleeps up to 30 seconds while waking immediately on completion or cancellation. When the first model-facing tool output sent to the AI gateway differs from the raw tool result, the tool output viewer defaults to that model view and offers an inline toggle to inspect the raw output.

For a web page on a controlled device, ensure the supported browser extension is installed and connected via Chrome Native Messaging on that device first. The agent can request permission to open the URL on a selected device and then inspect that page. Page and profile references remain tied to the device that returned them. Browser navigation, form input, message drafts and sending retain the corresponding tool’s approval and account scope.

On selected devices with the required platform adapters, the agent can also launch applications, use semantic UI or background input, create and modify files, and modify live documents or generate document copies. Application actions require observations from that device. File actions use its approved directories and original file versions. Each approval, action and result stays bound to the device that executes it.

In portable mode, once the built-in desktop session is ready, **Add directory** works without selecting a separate desktop session. Service mode keeps directory browsing bound to the selected desktop session. In service mode, when several desktop sessions are signed in at once, the AI cannot tell which one to use, so its requests to read device information, screenshots, directories and files, and to change files, fail; keep one desktop session signed in and try again.

See [browser extension setup and permissions](/features/browser-agent-extension).

The extension offers Allow current site and Allow all HTTP and HTTPS websites. The latter requests optional access only after a click and Chrome approval. It excludes local files, and browser internal pages, and does not replace AI action authorization. Manage or revoke site access in Chrome extension settings.

When the browser is disconnected or needs extension setup, a compact notice above the conversation opens a separate setup guide. It covers extension installation, site permissions, and checking readiness, with remote desktop access and troubleshooting. Chrome connects locally via Native Messaging without pairing codes or manual bridge URLs.
Desktop context can be selected manually with **Add context**, or requested by the agent for the current question: desktop session inspection, semantic UI inspection, or current-screen capture. A new conversation with no attached context can request these reads. Approving the permission card automatically continues the original question; rejecting it performs no read. Authorization is bound to the device and current input with usage limits; a new request is required when it is revoked or exhausted.

Screenshots require an image-capable model. Read approval does not authorize mouse or keyboard input, and cannot bypass an offline device, missing OS permissions, or locally disabled capabilities.

## Linux capability boundary

System information, processes, networks, containers, terminal output and `bash` or `sh` commands depend on the Linux host’s capabilities and permissions. For systemd services and journals, the host needs a running systemd environment and `systemctl` or `journalctl` as appropriate. The host process permissions limit log access.

Explicitly selected Linux files and directories can be inspected without sending native paths to the model. Directory traversal and reads are handle-relative, reject symbolic links, revalidate object identity around bounded reads, and never recurse implicitly. Confirmed artifact creation is restricted to an exact device allowlisted directory and publishes a private `0600` staging file with Linux no-replace rename semantics, so an existing target is never overwritten.

Linux desktop integration requires a logged-in, active, unlocked local GNOME Wayland session running as an ordinary user. Linux desktop actions are a trial feature. Verify observation, actions and release in the target environment before use; KDE, X11 fallback, the login screen and unattended graphical sessions are outside the current support scope. Device connectivity alone does not mean desktop actions are available. File and terminal capabilities have their own permissions and readiness checks.

Portable mode attempts automatic Portal restoration only once per host startup. Recycling the media worker does not retry it. If authorization must be established again after recycling, use the local controls on the host.

Screen observation requires an existing local Portal authorization for the selected output, plus the Agent's screen permission. Remote Agent requests do not open the system authorization dialog or restore a Portal session. A screenshot marked `latest_observed` includes its receipt age at return and does not guarantee the current screen state.

Screen-coordinate input also uses best effort: the latest observed frame may be used within 30 seconds of its original receipt, with a separate one-shot exact whole-output grant and an active local input control period. The device checks age using its monotonic clock before each submission. Reusing a cached frame does not renew its age; expiry requires a new observation and approval. The screen may change during that interval, and LatestObserved is never relabeled Fresh.

Browser actions require the Chrome extension installed and connected over Chrome Native Messaging on the controlled device (`com.lcxbox.agent_desk`, automatically registered by desktop startup, which also syncs the bundled extension to the user-local directory; manual commands: `lcxbox-agent-desk-server browser-host register` and `browser-host extension-path`). Browser readiness is independent of Portal screen authorization.

Linux desktop writes require an active locally authorized best-effort input control period, in addition to target checks, action permissions and the original frame age limit. Control attempts to block only the keyboards and pointers present when it starts; it does not provide complete isolation or cover newly attached devices. Missing device permissions produce an explicit failure without adding the user to the input group or elevating the desktop process.

If an application needs accessibility enabled, the device owner must explicitly configure it locally after reviewing its effects.

Device acquisition failures report acquired and failed counts, permission-denied counts, and the first other device error, such as held keys or a busy device. If no acquired keyboard supports the escape shortcut, acquired devices are released and the control period does not start.

Portable Tauri mode provides an “AI Input Control” tray window. Select a duration and confirm temporary blocking before starting; accepting partial coverage is optional. The window shows actual device counts and a stop button. Closing it or losing the host connection cleans up the control connection. Only the worker's Ended acknowledgement is shown as confirmed release; connection errors are not treated as release confirmation.

ServiceDaemon mode requires a registered native session shell and an endpoint published by its corresponding ordinary-user worker. An unregistered session or an invalidated worker is unavailable. Before trial use in service mode, verify that the current desktop can open the entry and reliably release control.

A local command can also establish an input control period. Find `Local AI best-effort input control endpoint` in the current session worker log, then run the command in a local terminal as the same ordinary desktop user (use the actual current worker path):

```bash
lcxbox-agent-desk-server ai-input-control /run/user/1000/lcxbox-ai-input/<worker-id>.sock --seconds 60
```

Read the explanation, type `START`, then release all keys during the three-second delay before blocking is attempted. Partial failure is rejected by default; add `--allow-partial` only if you explicitly accept partial coverage. The command reports actual acquired, failed and skipped counts. Press `Ctrl+Alt+L` to release input. Expiry (at most 300 seconds), device failure, command disconnection, desktop identity loss or worker exit also ends control. Keep the command connected.

After the first desktop action binds a turn, the application checks its state with that central server and releases input control when the turn ends, is cancelled, is superseded, or loses its execution lease. Unavailable queries or network connections do not extend the local deadline; local stop remains available. The period binds to the first admitted desktop action’s upstream, user and complete turn identity. Another turn requires starting a new local control period and cannot reuse the previous one.

An accepted cancellation of the currently bound desktop action also releases control. Ordinary action completion does not end the whole period, and cancellation of another or older action does not close a new period. It does not hide the screen. Browser and file actions do not depend on this control period.

This is local IPC within the same OS account. Terminal confirmation is not proof of physical presence and does not isolate programs already running as that user. The entry grants no additional AI action permissions, changes no device permissions and cannot retract input already submitted. On the target GNOME desktop, check the blocking counts, stop button and exit shortcut before using it for a real task.

A Portal input reply does not prove that input has been processed or that the screen has changed. With only that reply and no effect evidence, the Agent retains an unknown outcome, requires a fresh observation, and does not automatically repeat the action.

::: tip DeskServer-only mode has no local brain
A headless `desk-server` is a pure thin edge: it has **no embedded signaling server**, so it must be attached to a remote central server (signaling server or manager) to use AI features. The portable `default` mode embeds the signaling server in the same process, so it remains self-contained.
:::

## Work with Office and iWork files

In the device’s local AI policy, enable observation and **Allow working with saved Office and iWork files**. Grant access to the directory in the conversation and identify the file. On Windows, macOS and Linux, the agent reads supported files without opening an office application. Only saved content is available.

| File | What to specify | Available copy edits |
|---|---|---|
| DOCX, Pages | The document body | Replace the entire DOCX body with plain text. This replaces the original body formatting, tables and images |
| PPTX, Keynote | A slide number starting at 1 | Change a supported PPTX title or presenter notes |
| XLSX, Numbers | A sheet name and cell address such as B2 | Change one XLSX value or a supported formula |

A Numbers sheet must have a single table. You can read existing text, numbers and Boolean values. Cached formula results can be stale. If recalculation is unreliable, the agent stops before creating a copy. iWork file access is limited to reading. Directory packages, encrypted files and some complex documents may be unavailable.

For example, ask “Read B2 on the Sales sheet in Report.xlsx, set it to the number 100 and save Report-revised.xlsx in the output directory.” Choose an authorized directory and a new name of at most 255 UTF-8 bytes. Existing files are preserved. If the outcome is unknown, check the output directory before trying again.

Waiting for approval or analysis does not by itself invalidate a file or an observed document. The agent checks the original file and version before reuse. If the file was replaced, moved or edited, select or read it again. Permissions and data retention limits still apply. After a browser reconnect, inspect the page and controls again.

The current Windows batch-file path requires local NTFS storage and rejects UNC network paths and reparse points. A drive root can be identity-checked as a directory, never as an input file. Actual reads and writes remain subject to the approved scope and Windows access permissions; the agent does not elevate automatically.

For a manually selected Windows local directory, adding only the `\\?\` prefix to the otherwise identical resolved path no longer requires an extra confirmation. Other resolution changes still require review. This confirms only the directory selection, not permission to read, export, or modify files.

Open-source Signal also revalidates the original input, current grant and readiness around each non-browser read. Grant limits narrow the typed request sent to the host and bound the complete returned payload, including error text and image metadata; oversized content is replaced by a fixed error and is never labeled for model use. A result label is bound to the exact validated bytes and expires no later than the original grant or selected data.

If input or authority changes while a read is in flight, the received Provider outcome remains durably recorded but its content is withheld; a known response is not converted into an automatic-retry `OutcomeUnknown` state.

## Use the agent in remote desktop

Open a remote desktop on a device you own and select **AI Agent**. Continue a regular conversation for that device or start a new one. View-only records cannot be resumed. Send text without attaching an image. Opening the panel does not upload your screen or start recording.

### Attach a frame or select a region

1. Choose **Attach current frame** to ask about the screen. To highlight an area, choose **Select a region**, drag a box on the frozen preview, then choose **Use selection**.
2. Check the entire preview for private information, including pop-ups and notifications. **The selection highlights an area. The model receives the full frame.** Remove or replace the frame before sending without losing your text. Each message can include one remote frame. Choose either that frame or a screenshot taken by the device.
3. Enter your question, such as “What does the highlighted button do?” The frame uploads when you send. The agent may mark locations on the matching screen. Capture a fresh frame after switching displays or reconnecting. Opening an older reply does not draw its annotations on the current screen.

While the agent is busy, you can queue a message with a frame. If it expires, capture another or remove it to send just the text. You can still send text when video or a vision model is unavailable. Privacy mode, a locked screen or sensitive windows may prevent capture. Screenshots taken by the device mask sensitive windows. If the system cannot identify them reliably, it blocks the capture or masks the entire screen.

### Dictation and playback

When speech is configured, switch off the remote microphone and select **Dictate into draft**. Audio goes to the configured speech service. Check the transcript for errors, especially short commands, numbers or possible echoes. Edit it and send it yourself. Select **Read answer aloud** for a completed reply or enable **Read new answers aloud**. Stop playback at any time.

### Control actions

- Select **Explain only** to ask for guidance. After switching back to **Can act**, request the action again. Action scope and approval mode have separate controls.
- Personal conversations on your devices use AI approval by default. To skip individual approvals, you must confirm the risks. Instructions in web pages, pop-ups, files or logs can mislead the agent into taking actions without individual review. Host and device policies still apply.
- Minimize the panel to see progress and use **Pause AI** to pause actions on this remote connection. After **Resume AI**, check the task before continuing. Use the stop button in the conversation to end the current task.
- Choose **Emergency stop** or press `Esc` twice on a computer to interrupt foreground input, background input and cancellable commands associated with the connection. If the stop is unconfirmed, check the device and use its local emergency stop if needed.
- Check the actual result before repeating any action marked **Unverified**, **Partial** or **Unknown**. Answer questions in the original conversation. If the connection has changed, check the current state before making a new request.

See [Speech gateway](/config/config-toml#speech-gateway) for speech settings and browser resources.
