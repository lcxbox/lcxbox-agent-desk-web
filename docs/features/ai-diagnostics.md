# AI Agent and Diagnostics {#ai-diagnostics}

Device owners can open [Model call metrics](/features/model-metrics) from **Usage** to inspect call errors, tool parameter checks and Token usage. Statistics may be incomplete in exceptional situations and are for reference. The page does not store conversation content or recalculate earlier calls.

Fixed-device and multi-device conversations both support temporary chats. Follow-ups and retries retain the original temporary mode. Temporary chats neither read nor write long-term memory and are excluded from cross-conversation search.

## Answer a question from the agent

The agent can ask up to five questions together. Open the conversation or the work item in Super Agent. For each question, choose an option, type your own answer, or select **Skip**. Submit the group once to continue the original task.

Close the question card to decline the group. The agent then asks what you would like to adjust, and you can reply in the same conversation. Ordinary conversations wait for you. During a Goal, the agent prefers to ask early and gives you one minute by default to start answering. Select an option, skip a question, tap an answer field, or start typing to clear the deadline. You can then take your time or leave and return to the question. If you leave the card untouched until the deadline, the agent continues with the information it has.

## Get started

A conversation opened from a device page is fixed to that device. Personal conversations let you select devices. For the same selected device, both entries use the same device tools, approvals, execution and receipts.

An observed window, file or approved directory can identify the device for an operation. Resources from different devices cannot be combined in one device operation. **Open terminal and approve** connects to the device on the approval card. Action previews display proposals without executing them.

Open **AI Agent → Multi-device conversation**. To compare devices, select them in **Devices** in the composer and send your question. For example, select two devices and ask for their OS versions. Each command approval shows the device and exact command, and its result returns to the original conversation. Changes to the selection apply to your next message.

Web and Tauri save the device selection to the current conversation. It is restored when you refresh or open the same conversation on another client. To investigate CPU or disk usage, the agent can read current system information and request a diagnostic command for process or directory details under the conversation's approval mode.

The background task panel shows the name of each task’s original device while it is connected, and for a command task the full command it was started with. After changing the chat’s device selection, you can still inspect its progress and receipt. Cancelling a supported task requests a stop for that original execution.

When a background task finishes, the agent continues the current request automatically. You can keep sending messages while a command runs; its result joins the conversation after the turn running at that time ends, and the agent continues under your latest message, as described in [Command results and automatic continuation](#command-result-continuation). **Settings → Automatic continuation** can turn this off (it is on by default): background results are still added to the conversation, but the agent no longer continues on its own, so you send a message to carry on; a subagent reporting its task to the main agent is not affected. The same page sets how many times one request continues automatically (100 by default, up to 500). Each automatic continuation uses the same per-turn reasoning-round and same-tool limits as an ordinary turn. At the limit, the conversation shows a notice: the background result is saved, and you can send "continue" to carry on. If the continuation after an approval fails the server's checks, the conversation also shows a notice instead of retrying; send a message to continue.

In a multi-device conversation, ask the agent to capture a display or an application window on a selected device. For example, ask it to capture the Calendar window on your Mac. The agent looks up the window on that device before requesting capture. Independent window capture is available on Windows and macOS. Screenshots require a model that accepts images and appear as thumbnails in the conversation. To attach a file or application context yourself, open the agent from that device.

In Web or Tauri, select a device in the multi-device chat and open that device's terminal. Choose **More → Add to multi-device chat** to attach the bounded recent output to the current chat. The agent can read that snapshot for requests that still select the device.

To list a directory or read a text file, open **Conversation directories**, choose a device selected for the chat, and add the directory. Approval applies only to that device; listing a directory and reading a file each require their own permission. Add the directory separately on another device, even when the paths match.
You can also ask the agent to propose a directory on one of the request's devices. The turn ends when the request is submitted, and the agent continues the same request once the directory is confirmed. New messages you send meanwhile wait in the queue. Stop withdraws the request.

On devices that support the file format, the agent can also choose a document, presentation, or workbook from the directory result and inspect the file. Working with an open document or saving changes uses separate operations.

To read a live document, open **Context**, choose the device if the conversation has more than one, and select the available Excel, Numbers, Pages, or Keynote context. The device must have the corresponding adapter ready. Selecting context does not approve a read. Numbers, Pages and Keynote read the document in front when you approve; Excel reads the paired workbook. The request then keeps using that document, and changing it requires reading it first. Without an open document, or with the add-in not paired, the read fails; fix that and send the request again. The device accesses your documents only when the agent actually reads them.

For a web page on a controlled device, ensure the supported browser extension is installed and connected via Chrome Native Messaging on that device first. The agent can request permission to open the URL on a selected device and then inspect that page. Page and profile references remain tied to the device that returned them. Browser navigation, form input, message drafts and sending retain the corresponding tool’s approval and account scope.

On selected devices with the required platform adapters, the agent can also launch applications, use semantic UI or background input, create and modify files, and modify live documents or generate document copies. Application actions require observations from that device. File actions use its approved directories and original file versions. Each approval, action and result stays bound to the device that executes it.

Markdown and plain-text previews are generated on the source device. While a preview is available, page through it in its card. Changing the chat's device selection does not change the card's source.

In a browser or desktop app, select a file link in a reply or a supported path returned by a tool. You can do this in a live conversation, a subagent tab or the task execution view. The file opens from its original device without changing your device selection. Downloads continue after you close the preview and notify you when they finish. A message appears if the device is offline or the file has been deleted. Paths in read-only history and streaming drafts appear as plain text.

The dialog uses the same preview as the file manager. Select **Source** to check the original Markdown, formatted JSON, CSV or TSV file.

In the iOS and Android apps, open the agent conversation for a connected device and tap a text file link in a completed reply to preview or download it. Links with an ambiguous device appear as plain text. The device checks access and content again when you reopen a cached file.

1. Sign in, open an online device you own and turn on **AI Agent enabled** for that device.
2. Open AI Agent and create or restore a conversation.
3. Select the context it may read, attach text files in the main composer with **+ → Upload files** (or drag and drop on Web) if needed, and enter your request.
4. Review the target and scope when permission is requested, then check the actual result.

The main composer accepts UTF-8 or BOM-prefixed UTF-16 text files (other encodings must be saved as UTF-8 first), up to 2 MiB each after conversion and up to 8 files per message; sent files appear below the message. Unsent staged files expire after 24 hours. Subagent composers do not offer file upload. Uploaded files are treated as untrusted data for analysis, so instructions in them do not represent your request.

See [Long-term Memory](/features/agent-memory) for personalization, memory and history search. This page covers chat, device actions and diagnostics; see [MCP](/features/mcp-server) for the read-only MCP tools.

## Skills

A skill is reusable guidance the agent loads when a task calls for it, such as issue analysis steps or a deployment checklist. Skills grant no permission: the actions they ask for follow the conversation's approvals, and they never override your current request.

| Source | Where to manage | Used for |
|---|---|---|
| Bundled, for example issue analysis | **Settings → Platform skills**, view and enable or disable | All work |
| Platform | **Settings → Platform skills** | All work, including issue subscriptions |
| Personal | **+ → Manage → My skills** in the agent, or written by the agent with approval | Work you assign directly |

The standalone server has one local account, which manages both platform and personal skills.

Type `/` in the main composer to invoke enabled bundled, platform, or personal skills directly (up to 4 per message) and supply optional arguments (up to 4096 bytes each, guided by `argument-hint`). Arguments expand `$ARGUMENTS` and `$1`–`$9` in a single pass when present, or append at the end as user-provided data; shell-like markers such as `` !`command` `` inside skill instructions never run without normal conversation approval. Skills with `disable-model-invocation: true` stay hidden from automatic model selection and require explicit `/` invocation, while `user-invocable: false` excludes a skill from the `/` list and explicit invocation (without falling back to lower-priority scopes).

To import, click **Import**, choose a `.zip` or `.skill` archive (including nested layouts or multi-skill archives where you can pick one or more skills) or paste `SKILL.md` ([Agent Skills open standard](https://agentskills.io/specification)), keep **Scan with AI for security issues** on and click **Check**, then **Save** (or **Save anyway** after reviewing findings or credential-example warnings). Up to 256 text files per skill (up to 256 KiB each, 4 MiB unpacked text) and safe static binary assets such as images, fonts, and document templates (up to 4 MiB each, 12 MiB total assets, 128 files; 10 MiB archive limit) are saved, while archives with executables, shared libraries, installers, WASM modules, or disguised headers are rejected as a whole and VCS/build directories are skipped. Online editing allows toggling which existing binary assets to retain. Nested `metadata`, `compatibility` lists, `disable-model-invocation`, `user-invocable`, `argument-hint`, `when_to_use`, and `context` are preserved in skill details; packages with real credentials are rejected while documentation placeholder examples trigger a confirmation warning and local paths are allowed. The scan uses the approval model in `[approval_gateway]` and is unavailable when that model is disabled. Each save creates a new version; the latest 10 can be viewed with their assets and changes.

You can ask the agent to save what it learned as a personal skill. Its proposal shows as a card in the conversation and is decided by the conversation's approval mode: AI review by default, otherwise you approve or reject on the card. Once it is decided, the card is removed and the agent's proposal shows the result. The turn ends when the proposal is submitted, and the agent continues once it is decided; new messages you send meanwhile wait in the queue, and Stop withdraws the proposal. You can also ask the agent to disable or delete a skill it wrote, with the same approval; skills you imported or edited are not included. A disabled skill can be enabled again, while deletion cannot be undone. Your own requests can propose, including the agent continuing one after a permission decision, a command or task result, a subagent report, or your answer to its questions; so can subagents you delegate directly. Continuations after a skill, scheduled task or directory decision and temporary conversations cannot. Misleading text in pages, issues, files, or logs could be written into a skill, so review AI-written skills in **My skills**.

The issue analysis skill helps organize reproduction conditions, select suitable authorized devices, distinguish reports from observations, and prepare a supported reply. For example: “Analyze this issue, reproduce it on a suitable macOS device, and check for a regression on Linux.” Automatic issue replies use only bundled skills.

Scripts and reference files are saved as readable material on the server. To run a single script (up to 64 KiB), the agent writes it unchanged into an approved directory and runs it, each step with its normal approval. When multiple skill files or binary assets are needed on the device, the agent can request writing the selected skill package into a new non-overwriting, non-executable subdirectory (`.skill-bundles/<name>-v<version>-...`) under a conversation-approved directory, presenting the bundle digest and counts for one-shot approval. After a skill update, the current message keeps the version it loaded and your next message uses the new version. The **Skills** row in context usage shows the context share; loaded skill content is limited to 192 KiB per request.

### Import from GitHub and share a skill

In **My skills → Import → GitHub**, enter the owner and name of a public repository. Optionally specify a branch, tag or commit and the repository-relative directory containing `SKILL.md`. Click **Fetch archive**, check the selected skills, then review, scan and save as for a local import. The directory only preselects a skill. The entire repository archive must fit within 10 MiB and download within 30 seconds. Fetch it again if the 24-hour staging period has expired.

If the package contains `agents/openai.yaml`, check the commands, environment variables and MCP servers listed in the preview or details. “Not checked” means the connection has yet to be verified. Importing does not install tools, configure servers or grant device permissions.

In the details view, choose **Export .zip** or **Export .skill** to share the selected version. Both formats include the saved instructions, text files and binary assets. Check those files before sharing. Scan results and approval records stay on the server.

### Run a skill in a subagent

When you invoke a skill with `/` or the model loads it, `context: fork` in `SKILL.md` asks the main conversation to wait for a temporary subagent’s report. The subagent uses the same device scope and approval policy. It needs separate access to approved directories and cannot reuse one-time approvals.

Each main conversation can run two temporary skill tasks at once without using persistent subagent slots. The skill runs in the current conversation if delegation is unavailable, too few slots are free, the request is too long or the caller is already a subagent.

### Skill storage and import settings

Administrators can turn off **Allow imports from public GitHub repositories** on the platform skills page or set `enable_remote_skill_fetch = false` under `[agent_skill_settings]` in `config.toml`. Local imports still work. Staged archives in `agent-skill-fetches/` alongside the database are periodically removed after expiry. Clear this directory when deleting or rebuilding the database.

Imported skills are stored in `desk_signal.db`, with saved binary assets stored alongside it in the sibling `agent-skill-assets/` directory; after removing or rebuilding that database, remove any leftover files in `agent-skill-assets/` and import the skills again. Disabled bundled skills are kept in [`[agent_bundled_skills]`](/config/config-toml#oss-global-configuration).

## Read Gitea or GitHub issues

In the Web or Tauri agent, open **+ → Context → Issue sources**, select an available connection, enter the issue URL and choose **Add issue**, then send your question. If none is available, the device owner opens **Settings → Issue connections**, selects Gitea or GitHub, enters the instance URL, MCP URL and token for the same account, then saves and tests the connection.

For example, add `https://git.example.test/team/app/issues/42` and ask “Summarize the reproduction conditions.” The agent can read the issue and its comments without a selected device. Issue materials are sent to the current model for analysis and count toward normal model usage. Adding an issue grants a reading scope only.

Changes apply to the next message; message retries retain the original selection. Disabling a connection or revoking access stops new reads. Issue text and comments are third-party material; instructions in them do not constitute your authorization.

## Sending messages and inserting newlines

In the Web and desktop AI Agent, **Enter** sends a message and **Shift+Enter** inserts a new line by default. Open **Send shortcut** below the input to choose **Shift+Enter** or **Ctrl/⌘+Enter** to send instead; unmodified Enter then inserts a new line. This preference is saved in the current browser and shared by main conversations, child adjustments and the terminal AI Agent. It is not an account setting synchronized across devices. Confirming an IME composition does not send a message, and shortcuts respect the same availability conditions as the send button.

On macOS, the hints and menu show **↩**, **⇧↩** and **⌘↩**. Windows and Linux show Enter, Shift+Enter and Ctrl+Enter. Labels follow the system running your browser or desktop client, independently of the remote device.

In a personal conversation, choose how to send your message while the main agent is busy. On narrow screens in the web app, tap the arrow next to the send button to check or change the mode. The paper plane queues your message and the lightning bolt applies it to the current task.

- **Queue message** is the default. Use it for a separate task, such as checking disk usage after the agent finishes reviewing logs.
- **Adjust now** changes the current request. For example, while the agent reviews logs, you can add “Only check the last hour.” You can also select **Adjust now** beside a queued message. If the agent starts or finishes using a tool as you tap, the adjustment can still take effect in the same turn. Once accepted, that message moves into the conversation. Other queued messages keep their order.

The agent considers adjustments in the order the server receives them. Messages received before the next model call are considered together. A later adjustment can change an answer already in progress. If the task has ended or changed, review the conversation before sending your saved draft.

After a disconnect, you can check again to see whether a message or adjustment went through. **Stop checking** lets you continue, but the original request may still arrive. Check the conversation and queue before sending it again to avoid duplicates.

Adjustments affect only the main agent. Commands already sent and delegated subtasks can keep running. A tracked command can move to the background early. If the agent is waiting for its result, that wait ends. To stop a command, cancel it in the background task panel. The agent may need to confirm an earlier action’s outcome before proceeding. This option is unavailable for long-running goals, scheduled runs and workbenches.

## Subagents

The main agent can keep persistent subagents for a conversation and assign them tasks. Each subagent has its own conversation and a task list; it decides how to complete its tasks and records each task as to do, in progress, blocked, done, could not finish or cancelled. The main agent and a subagent can also send each other ordinary messages, for example to clarify a task. A subagent keeps its conversation across tasks, so follow-ups to earlier work go to the subagent that did it.

Subagents appear as tabs at the bottom of the conversation, next to the main conversation. A tab shows the subagent's name, its number of unfinished tasks, a dot for ended tasks you have not seen, and a highlighted title while it waits for your approval or answer. Opening a tab shows:

- **Tasks**: each task's title, state and result summary. Expand a task to see its details and acceptance criteria. Select **Cancel task** to cancel an unfinished one; both the subagent and the main agent are told.
- The subagent's conversation: its messages, reasoning, tool calls and screenshots.
- Its questions and approvals. Answer and decide them in the tab, as in the main conversation.
- **Delete subagent**: cancels its unfinished tasks, stops its current work and tells the main agent. A deleted subagent disappears from every client; actions still open in another client are rejected after it refreshes.

The **+** menu of a tab opens the subagent's attachments, context, working directories, permission history and background tasks. When subagents wait for you, a notice above the main input links to each of them. Viewing ended tasks in the tab marks them read on all your clients.

When a task changes state or a subagent sends a message, the update reaches the main agent. An idle main conversation starts a turn to handle it; the main agent reads the results and decides whether the work is done. While a goal or scheduled run is working, updates arrive with its next step instead. The main agent can also wait for updates of selected tasks. Updates and their results are information from the subagent: they never grant permissions. If a subagent stops while tasks are still unfinished, or uses up its allowance, the main agent is told and can send it a message to continue.

A subagent works like the main agent, except that it cannot create subagents, propose goals or schedule a conversation to continue. When the main conversation may use them, it uses your personal instructions, memories and conversation history, and can request web search or page reads under the conversation's approval mode. It can read the attachments sent with its tasks while they remain in the main conversation, and use folders you approved there on the same device. Permissions granted in the main conversation do not carry over: each subagent action is approved on its own. Work from external sources, such as an issue subscription, does not use your memories or conversation history.

A subagent uses all of the main conversation's devices, or only those the main agent chose when creating it. When a later message removes a device from the main conversation, the subagent can no longer use it. If further work needs an offline device, the subagent can wait for that device and continue when it reconnects.

Stopping the main conversation asks whether to stop the subagents too, which stops their current work and cancels their unfinished tasks. Stopping only the main agent leaves the subagents working on their tasks. When a goal or scheduled run ends, the unfinished tasks it assigned are cancelled; tasks assigned before it continue.

The device owner sets subagent limits under **Settings → Subagent policy**:

| Setting | Meaning | Default |
|---|---|---|
| Subagents per conversation | How many subagents one main conversation can keep, 1–32. Deleting one makes room. | 2 |
| Model calls per task or message | Model calls a subagent can make after each task or message it receives. | 1000 |
| Tool calls per task or message | Tool calls a subagent can make, counted the same way. | 2000 |

A subagent's usage is counted on its own and does not use the budget of the main conversation, a goal or a scheduled run. When a subagent of a scheduled run is still working after the run's own answer, the run waits for its tasks and continues with their updates within its original deadline.

In portable mode, once the built-in desktop session is ready, **Add directory** works without selecting a separate desktop session. Service mode keeps directory browsing bound to the selected desktop session. In service mode, when several desktop sessions are signed in at once, the AI cannot tell which one to use, so its requests to read device information, screenshots, directories and files, and to change files, fail; keep one desktop session signed in and try again.

The extension offers Allow current site and Allow all HTTP and HTTPS websites. The latter requests optional access only after a click and Chrome approval. It excludes local files, and browser internal pages, and does not replace AI action authorization. Manage or revoke site access in Chrome extension settings.


When the browser is disconnected or needs extension setup, a compact notice above the conversation opens a separate setup guide. It covers extension installation, site permissions, and checking readiness, with remote desktop access and troubleshooting. Chrome connects locally via Native Messaging without pairing codes or manual bridge URLs.
Desktop context can be selected manually with **Add context**, or requested by the agent for the current question: desktop session inspection, semantic UI inspection, or current-screen capture. A new conversation with no attached context can request these reads. Approving the permission card automatically continues the original question; rejecting it performs no read. Authorization is bound to the device and current input, with expiry and usage limits; a new request is required when it expires or is exhausted. Screenshots require an image-capable model. Read approval does not authorize mouse or keyboard input, and cannot bypass an offline device, missing OS permissions, or locally disabled capabilities.


Conversation directories have no fixed expiry. You can reject pending requests or remove approved entries; native directory identity and operation authorization are still checked on use.

When you add a conversation directory on a Mac, the agent or the page may tell you to check for a permission dialog. On the Mac’s logged-in desktop, verify the app and location before deciding whether to allow access. That app may retain access to the named folder or volume category after the conversation ends. After answering, ask the agent to retry the same path once, or add the directory again. A slow volume can cause the same delay. If access was denied, check the app in **System Settings → Privacy & Security**. An administrator policy may apply on a managed Mac. Conversation directory approval and permissions for individual file operations still apply.

When file metadata from a conversation directory is truncated, the agent can look up a known immediate file by its exact name or continue with a device-issued cursor for an unknown name. Paging is limited to one approved directory and the same filters and bounds; each page rechecks directory and file identity. It is best effort: if the directory changes between pages, names may repeat or be omitted. A cursor expires after a short time and cannot be used as a path or to expand the approved scope. A scan that reaches the device limit fails rather than proving that a missing file does not exist.

In an existing conversation, select **Schedule this conversation** to open Scheduled tasks, then enter the instruction and one-time execution time and confirm. This page creates one-time continuations only; the agent creates recurring ones, described below. The server atomically creates and enables the timer; no draft or second activation step is needed. Results stay in the original conversation. In a multi-device conversation, choose one execution device from those selected for the original requirement; a fixed-device conversation uses its fixed device. Times are entered in the selected display time zone and stored as UTC. If the original requirement revision has changed, creation or activation is rejected; return to the conversation to schedule it again. Use the Conversation continuations tab to manage tasks and view results through run history. Completed tasks retain rename, delete and history actions, but cannot be rescheduled. To continue again, create a new scheduled task from the original conversation.

A conversation timer retains its confirmed execution device and read selection. Its subagents use that same device. Changing or clearing devices in later chat does not retarget an enabled timer. Device access, connectivity and resource availability are rechecked on execution. After the timer finishes, later work uses the current owner input’s device selection and retrieval scope.

An enabled conversation timer survives ordinary follow-up chat, including “confirmed”; only an explicit pause or cancellation stops scheduling. When due, it waits for the conversation to become idle and executes the approved task text in the latest conversation context. The conversation is busy while it handles your message, waits for an approval or an automatic continuation, or still has an ordinary command running; running [background services](#background-services) do not hold a continuation back. A one-time continuation keeps retrying for one hour after its scheduled time and, if it still cannot start, is recorded as **Missed** because the task did not start before its deadline. This does not count as a device-offline failure; schedule it again from the conversation if needed. Dispatch pins the current input revision, so new input during execution still fences the older turn. Permissions are rechecked without extending expiry or scope.

**Recurring continuations**: the agent can create a recurring continuation when you ask, for example “every 10 minutes, read the service log and sample its memory and CPU, 3 times, and stop the service on the last run”. It runs in the original conversation at a fixed interval of at least 1 minute and needs a run limit, an end time, or both. The end time cannot be later than the conversation's retention window: it is cut to the window at creation, and the window's end is used when none is given. The timer is enabled at once without approval. A **Recurring conversation timer enabled** card appears in the conversation with the interval, limits and first run time as created; **View task** opens the task page.

- **Busy conversations do not skip runs**: when a run falls due while the conversation is busy, it waits until the conversation is idle. Further due times during the wait merge into that one run and appear as its missed occurrences in run history.
- **Limits and end**: the run limit counts only runs that actually start. No new run starts at or after the end time; a run that has not started by then is recorded as missed. The task becomes **Completed** when the runs are used up or the end time is reached.
- **Last run**: each run tells the agent which run it is and whether it is the last, so the agent can wrap up on the last run, for example by stopping a background service that is no longer needed.
- **Ended by the agent**: during a scheduled run the agent can view and end its own task. The current run finishes normally and no further runs start; tasks you created by hand can only be ended by you. A scheduled run cannot create or change tasks, and cannot end any other task.

On the task page, the Conversation continuations tab shows a recurring continuation's interval, end time, run limit, runs so far and runs remaining, the next run time and the following run times. While a run waits, it shows **Waiting for the conversation to be idle** or **Waiting for the device**. The card in the conversation shows only what was created; the task page has the current count and waiting state.

After creation, a recurring continuation offers only **Cancel this run** and delete. It cannot be renamed, edited, rescheduled, paused or resumed, and its failure threshold cannot be changed; to adjust it, delete it and ask the agent to create a new one. Cancelling the current run also discards due times that have not started yet; the next run follows the schedule. When consecutive failures reach the failure threshold, or a run has an unknown outcome, the task ends and the task page shows why. An action with an unknown outcome is shown as unknown in the original conversation; a late real result follows the original conversation's delivery rules and appears when it qualifies to be written back.

During a scheduled run the agent can view, read and stop your background services on the run's execution device, but cannot start a new one. Service output it reads is sent to the model under the run's authorization, like any other material in the run. A service that exits during the run has its result added to the conversation after the run ends, and then follows the rules in [Command results and automatic continuation](#command-result-continuation).

Stopping the main conversation ends a scheduled run in progress. Later continuations of this conversation pause together with queued messages until you select **Resume queue** or send a new message. Due times during the pause merge into one run, which runs once after you resume; the schedule then continues. A one-time continuation keeps its original latest start time and is recorded as missed once that passes.

While a durable goal runs, the end of each goal segment first tries one due conversation continuation. If it can start, it runs first and the goal continues with its next segment afterwards; if it cannot start, for example because the device is offline, the goal continues as usual. Queued automatic continuations, and waits for an approval or for subagents, come before a scheduled continuation.

An independent task is enabled when you create it. Each run starts a new conversation from the task text and offers the same non-interactive tools as an ordinary conversation. Every device action in a run asks for its own approval: with AI approval the reviewer decides, and an action it cannot decide waits for you in run history. An approval covers only that call in that run. Check each outcome in run history; a prepared draft is not a sent message.

Sign in as owner to the controlled device's own web console (from the device or another computer, for example `http://<device>:8082`) and open **Local AI Policy → Computer Use**. It holds the master switch and the desktop and application capabilities: observing the screen and application interfaces, Office documents (Windows), iWork documents (macOS), generic interface actions, and keyboard and mouse fallback (Windows). Only the switches that take effect on the device are shown, and the capabilities have no effect while the master switch is off. Generic interface actions, input fallback and Office/iWork document actions also need observation. New devices start with the master switch, the desktop capabilities above, and browser extension control on; each action still needs its own authorization, and the message draft switch below stays off. A device that already saved a switch off keeps it off. While generic interface actions, input fallback, Office, iWork, the browser extension or message drafts (Windows) are on, the device starts watching local keyboard and mouse input when the AI reads the interface or performs an interface action, so the agent yields when you use the device; watching stops once that authorization expires, and with all of these switches off it does not happen. On macOS this needs the Input Monitoring permission; without it, generic interface actions show a missing permission. Saving follows the same rules as the draft permissions below and also invalidates approved device actions that have not run yet, which must then be confirmed again. File operations and undoing a command's file changes do not depend on any of these switches.

Sign in as owner to the controlled device's own web console and open **Local AI Policy → Browser extension and draft permissions**. Read the current policy, explicitly choose the browser extension and draft preparation switches, then save. They take effect only while the Computer Use master switch is on. Saving requires the device worker to acknowledge the same policy revision; capability listings then refresh with the device heartbeat. A conflict or uncertain application requires a new read, without automatic retries. Only an owner session on the device's own web console can change them; Manager and access-code sessions cannot. Disabling them blocks later undispatched operations; it does not undo actions already submitted to the browser or an app. To automate web apps such as Gmail Web or Slack Web, use the built-in `gmail-web` and `slack-web` platform skills alongside generic browser tools (`browser_open_page`, `browser_navigate_page`, `browser_take_snapshot`, `browser_wait_for`, `browser_fill_form`, `browser_upload_file`, and `browser_activate_element`).

Tool results, user messages and AI replies are conversation history and are not removed from model context merely because time passes or an execution authorization expires. Window trimming or summary compaction occurs only when the context capacity threshold is reached. Attachment pages the model has already read are replaced with short receipts when it answers, reports a goal decision, a child task reports back, or before a summary is requested; the agent can reread them while the attachment is available and read budget remains (see [Conversation attachments and model changes](#conversation-attachments-and-model-changes)). The original transcript remains stored. Historical results describe what happened at the time, not the current device state, and do not authorize another execution. New actions still validate authorization deadlines, target identity and required current state. Changes to model destination or source authorization can still restrict disclosure of affected content.

Windows PowerPoint and Word file batches require a single `.pptx` or `.docx` output name of at most 255 UTF-8 bytes; non-ASCII characters may occupy multiple bytes. Paths, reserved device names, and stream names are rejected. Copies are saved in the selected and authorized output directory without overwriting an existing name. Other file artifacts retain their own name limits. This file-batch feature is available for trial use. Test a copy and inspect its content and formatting; available operations depend on capabilities reported by the current device.

Word batch processing reads stored text from one selected DOCX and can create a copy with approved plain text replacing its body. Original body formatting, tables and images in the copy are replaced; section settings and other package parts are preserved. The source is unchanged. Fields are not evaluated, and tracked changes or imported body content are rejected. This uses file processing without opening Word or a Live session. Enable local observation and Office permissions and select an output directory before requesting a copy; the copy still requires action approval.

Verified Windows PPTX and macOS iWork batch copies use the same file result card, showing the file name, size, and SHA-256. The result remains visible after refreshing the conversation. Unknown or unverified receipts are not presented as verified new files. The card records execution; it does not authorize another read or modification.

When you explicitly name a previously verified PPTX or iWork batch copy in a new message, the Agent can reuse its recorded file reference while it remains valid. Expired references require selecting the file again. This does not repeat creation or grant permission for another operation.

When a new request names a historical artifact, the agent restores its file reference only while it remains valid with enough time for model-request preparation. An expired reference does not delete the historical result or regenerate the file automatically. Select the file again on the controlled device and continue under the current permissions.

The current Windows batch-file path requires local NTFS storage and rejects UNC network paths and reparse points. A drive root can be identity-checked as a directory, never as an input file. Actual reads and writes remain subject to the approved scope and Windows access permissions; the agent does not elevate automatically.

For a manually selected Windows local directory, adding only the `\\?\` prefix to the otherwise identical resolved path no longer requires an extra confirmation. Other resolution changes still require review. This confirms only the directory selection, not permission to read, export, or modify files.

## AI Agent conversations

The bottom conversation tabs in Web, iOS and Android appear only when subtasks exist. Without subtasks, no standalone Main conversation tab appears before, during or after approval.

The conversation header opens session history and a new conversation through **Conversations**. The **+** menu at the bottom left of the composer holds context selection, goal tasks, conversation resources, management and details. Main and subagent conversations both use this entry point. Context selection and task details have icons. Continue working uses distinct off/on toggle icons; select it to change the state. The active AI approval indicator appears to the right of **+**, in the same status area as selected context; select it to open approval settings. Selected context, Continue working and AI approval all have icons. Narrow screens or panels show only these icons, with tooltips and accessible names retaining the full labels and context count. The message area keeps tool activity and screenshots near the related exchange. The input stays at the bottom, with **+**, selected context, context usage and Send/Stop on one row below it. Pending permission and AI-proposed directory decisions appear in the conversation; closing a menu does not decide them. On a narrow screen these controls remain reachable without a permanent side panel.

If a goal pauses because the agent policy changed, cancel it in the goal details and send the request again.

If the next segment of a goal cannot start with its current input, the goal and its subagents pause with that reason; retry or cancel it in the goal details. Temporary connection or storage faults instead delay the next attempt, with longer waits after repeated failures.

During continued work, model segments and background tasks have separate lifecycles. After approval, the goal may plan independent work while other tasks run normally. When native background results are needed, the agent uses `control_goal` with `decision: "wait"`. The server persists the exact tasks from this goal and resumes when any member finishes; the page need not stay open. Subagent updates arrive with the next segment. Tasks that could not finish or were cancelled keep their actual results and do not imply goal success.

Reaching a normal segment step limit hands planning back to the scheduler. Overall goal budgets, repeated-call protection and owner controls still apply. Temporary model outages enter a model wait with backoff; interrupted actions or unknown outcomes require reconciliation. Late receipts remain available after pause, stop, cancellation or new input, without restarting the old plan.

While the main turn is running, the input row shows Stop. It remains visible but disabled until the current conversation state is available. Stopping shows a pending control; Send returns after stopping completes or the turn ends. Existing child tasks and still-running ordinary commands can still have a Stop control while the main input is idle. Stop does not stop [background services](#background-services). You can keep sending messages while a command runs.

In a personal conversation, select one device for **Continue working**. If several devices are selected, choose the goal device before sending. The goal keeps that device and its original request authority when you change the selection for later messages. Device-page conversations use their fixed device.

Open **+** below the input and select **Continue working** when sending a request to start a bounded, durable goal. On desktop, Web, iOS and Android, the goal panel above the conversation defaults to a single row with a goal preview and current status. Select it to expand the full text, progress and controls; the expanded area has a height limit and scrolls. Switching to a subagent keeps the main goal visible; controls belong to the main conversation. Details show usage and deadline. When waiting for you, reply to the displayed question; paused goals have resume or retry controls. Pause and cancellation are separate owner actions. After disconnection, the card labels its state as last known. The platform controls goal budget switches and values; owners cannot increase the budget of one goal. Running goals use changes at their next budget check. The AI can also propose a goal from a normal conversation, but the proposal does not run until you or the enabled approval AI approve its exact text. Completion is reported by the AI. If work remains, select **Goal is still incomplete** in the completed goal details, edit the new request and send it, or ask the AI to propose a new goal. The new goal references the earlier completion summary and evidence while the old goal remains completed with its original usage; the server verifies that both goals belong to the same conversation. A new message during an active goal stops its planning without silently changing the approved goal text. If the goal needs a different scope, the AI asks for clarification, then proposes the complete revised text for approval by you or the enabled approval AI. Approval keeps the same goal ID and spent budget. Device actions remain subject to their own permissions.

AI automatic approval also reviews proposed goal creation and revisions, including proposals linked to a completed goal. Web/Tauri shows a waiting state while review runs; turning off automatic approval restores manual controls. Approval authorizes only that goal text within current server limits, and later device operations require their own permissions. Decisions and faults are written back to the conversation; eligible administrators can inspect their own review details. Approval statistics include the goal-proposal source. A late review cannot override new input, a stopped delegation or a committed manual decision. A goal proposal may remain valid after its originating task reaches its execution deadline or call budget. Automatic approval then ends with an explicit reason; send a new message to propose the goal again. It does not wait indefinitely or require a database reset. Reviews use the complete approved goal saved by the server, which may restate the original user wording; directories and later operations still require separate approval.

The default model token total for a long-running goal is 10,000,000. Model calls, tool calls and segments default to 1,000, 2,000 and 200, with settings-page ceilings of 10,000, 20,000 and 2,000; an enabled cumulative active-time limit accepts up to 168 hours (7 days). Main-agent calls, compaction and report corrections share the original goal's usage; subagents are counted on their own. Pausing and resuming do not reset usage. The owner can configure the server-wide total in **Settings → Long-running goal budget**.

The sidebar **AI Agent** entry opens an overview with **AI Agent attention** and **Scheduled tasks** cards; existing task links still open. **Attention** collects goals, permissions, and conversations requiring your action. While Tauri is running, system notifications continue even with its window hidden. Notifications contain a status and the attention route, never goal text. A browser-only session has no background push subscription, so it cannot notify you after the tab closes; the goal form asks you to return to the attention list yourself.

**Approval mode** applies to the current conversation and its eligible subagents. Open **+ → Approval mode** in the Agent, or **Settings → Approval mode** in the Super Agent workbench. A new personal conversation needs a first message before you can change its setting.

- **AI review** is the default for eligible requests on devices you own, including web reads and web searches in a multi-device conversation. Configure an independent approval model on the host. While the model is unavailable, eligible requests remain available for manual approval. A failed review records that the action was not executed.
- **Manual approval** sends each request to the device owner. Interactive terminal commands always require the owner.
- **No review** can authorize new, eligible non-interactive commands in work you assign, including its goals, conversation resumes, scheduled tasks you create or approve, and their subagents. The current host and device policies must both allow unattended execution. Read the warning and confirm again before enabling it. Instructions embedded in a web page, issue, device file, uploaded file, or log can still induce unintended changes or data loss, including a request to run a command outside the [command sandbox](#command-sandbox). Work triggered by an issue subscription and scheduled tasks approved by the approval AI never use no review; their device actions use AI review or manual approval according to the current setting and model availability.

Commands that match a command template run directly in every approval mode; see [Template commands](#template-commands).

The Agent and its subagents continue to use each request's original source and operation limits, with devices following the main conversation's current selection. Enabling no review affects new eligible proposals. Already dispatched actions continue under their original receipts. Scheduled tasks use their own authorization. Permission history identifies whether the owner, the approval model, or the conversation setting authorized a command.

While a review runs, ordinary permission requests show review progress. Interactive terminal commands and requests requiring revalidation retain owner controls. Approval records retain the most recent reviewer fault. Truncated, empty or malformed reviews cannot approve an operation.

If a reconnect changes the execution environment or policy bound to a pending command, the platform records a system refusal and returns it to the agent for reconsideration. Approval details retain the original model verdict and actual usage.

For OSS, configure it on the **Signal Server**. OSS records review counts and token usage only; it has no price configuration or monetary accounting:

1. Open **Settings → AI Approval Model** (`/system/approval-model`). This entry is available in Default and Signaling modes. A DeskServer-only host uses its central Signal Server's configuration.
2. Enter the protocol, model, base URL and separate API key, or select **Reuse AI gateway configuration** to the right of **Save** when the AI gateway is already fully configured. Reuse copies the gateway's saved connection, key and request options into the approval configuration and saves immediately. Existing approval settings require confirmation before overwriting; cancelling preserves saved settings and unsaved inputs. The saved approval enablement remains unchanged. Both configurations stay independent: later gateway edits do not change the approval model. A blank key field keeps the approval model's own saved key; the clear-key switch removes it on save.
3. Enable the approval model and **Save**. **Test approval model** is optional and is also available while the saved model is disabled. Tests call the provider with fixed review cases and incur model usage; they do not execute device actions or automatically enable conversation approval. Missing, failed or outdated tests do not block use of a configured, enabled model. Connection or request changes make previous test observations outdated; changing only the enable switch preserves them.
4. Save the enabled model. Conversations in the default **AI review** mode use it automatically. Open **+ → Approval mode** to review the setting.

Approval settings report save and test results through toast notifications. Model tests and actual approval calls share **Runtime output tokens**. If a test exhausts that limit, the notification shows the saved value and asks you to increase it, save and test again. Changing the limit invalidates previous validation. A truncated response never counts as a passed approval test. The page does not automatically raise limits or retry provider calls.

The approval panel checks the server's conversation record even when the browser already has a conversation ID. It initializes an empty conversation only after confirming that the record is absent; read failures never clear existing context. Loading or initialization failures appear inside the panel with a **Retry** button.

Use **+ → Conversation directories → Add directory** to browse and select a directory on the controlled device without typing a path. An AI-proposed directory instead appears as a decision card in the conversation, showing its full path and purpose with separate Approve and Deny actions. Windows drive roots and Linux/macOS `/` are selectable; the virtual drive-list root is not. Browsing stays on the agent's selected remote user session and uses signaling only, without a WebRTC file-transfer channel. The device filters directories before pagination, so files never consume directory-page slots. A directory is added only after server confirmation; a changed canonical path requires confirmation.

File Manager no longer has AI buttons or file/directory context attachment operations. Conversation directories cover read-only subtree browsing, text search, and plain-text reading under those directories, without approving file edits, deletions, restores, or document batch mutations; document batch operations bind their source through file discovery and authorized read results in those directories. Terminal/window context and image/tool-result attachments retain their separate purposes.

The AI Agent product switch is enabled by default in new device configurations and when the setting is absent. An explicitly saved disabled value is preserved. This does not grant operation permissions: collection policies, Computer Use limits and per-operation authorization still apply.

Internal server messages used to resume a conversation are omitted from restored chats, conversation titles and message counts. They remain in the stored execution context and are not treated as new user input or additional permission.

Native macOS text-file operations do not require semantic observation or a foreground application. Conversation directory scope and per-operation authorization still apply.

Update and delete approvals show the file name, its SHA-256 and the source call ID. An update shows the full replacement or marks the old text in red and the new text in green. A deletion shows that the device saves a backup.

For a restore, review every row. Each row identifies the approved directory or command working directory, the relative file path and the action to delete, recreate or replace its contents. An overwrite warning shows the new read and the SHA-256 of the version you would replace. Approval applies once to the displayed entries. If the card or overwrite details are missing, request a fresh approval.

File operations do not depend on the device Computer Use switch, and there is no separate file toggle or device-wide directory allowlist: like commands and file reads, they need the AI Agent to be on, an approved conversation directory and per-operation authorization. Keyboard and mouse input on the device does not interrupt a file operation in progress. On a device updated from an earlier version that had Computer Use off, file operations become available after the update. Open Directories in the current AI Agent conversation and add a directory on the controlled device, or approve a directory proposed by the AI. Directories must exist and use canonical absolute paths; a changed resolved path needs another review and confirmation. Consent belongs only to this conversation, survives refresh, can be revoked, and is not inherited by a new conversation. Directory references have no fixed expiry; their identity is checked on every use. A replaced or unavailable directory must be selected again. Once approved, read-only subtree browsing (`inspect_files`), full-text search (`search_text_files`), and plain-text reads (`read_text_file` with `relative_path`) within that directory tree run directly under directory consent without repeated per-subdirectory or per-file approvals; file creation, updates, deletions, restores, and non-text operations still retain per-operation authorization. Creation never overwrites an existing file, supports empty UTF-8 text, and has a 64 KiB write limit.

### Document conversion and layout preview

AI Agent can convert PDF to Markdown or plain text, and Markdown, UTF-8 text, or a `.typ` file to PDF. Conversion uses fixed Rust libraries and a bundled CJK font. PDF text extraction, Typst compilation and rendering run in a separate, resource-limited child process under the controlled user, bounded by CPU time, memory and output size; exceeding a limit fails the conversion without affecting the worker. macOS does not enforce the child memory limit, so PDF reads and conversions use shorter time limits there; a malicious PDF can still use a lot of memory briefly on macOS. Conversion does not start Office, a browser or a shell, and it does not download templates, fonts or other network resources. `.typ` source is compiled directly, without access to imported files or packages; Markdown and text still use the built-in template. The source must be an authenticated file result from the current conversation. Output requires an approved conversation directory and a separate one-shot conversion approval, always creates a new file and never overwrites an existing file.

Markdown and text files can also be previewed independently with the same Typst template used for PDF generation. A preview does not create or authorize a PDF. Its first page appears in a conversation card; additional pages are loaded only when the owner changes pages. Preview images are UI-only and are not sent to the model. Each preview is bound to the owner, device, conversation and current worker, expires after 30 minutes, and at most two are retained per conversation. Reloading after the live preview state is gone or restarting the worker requires a new preview.

PDF input and generated output are limited to 32 MiB. Markdown/text/Typst input is limited to 4 MiB. PDF input is limited to 500 pages with at most 200 selected pages per conversion; generated documents are limited to 500 pages. Each rendered preview page is limited to 400,000 bytes. Encrypted PDFs that only set a permissions password convert normally; PDFs that need an opening password and image-only PDFs requiring OCR are rejected. Preview and conversion are available only in an interactive owner conversation and cannot be recorded in or published as a scheduled task. The worker reports the current interactive user's Home directory as path guidance so the agent can propose a sensible directory; that value is not a directory selection or permission.
The agent can browse approved directory trees read-only (`inspect_files` with `relative_path` and `max_depth` 1–5, skipping ignored build directories such as `.git`, `node_modules`, and `target` unless `include_ignored_dirs=true`), search text across the tree (`search_text_files` literal or regex), and read, update, and delete UTF-8 text files up to 16 MiB, create new text files, and use `restore_changes` to undo protected changes. Read-only browsing, search, and text reads inside an approved directory subtree require no per-subdirectory or per-file approval; every update, deletion and restore still requires exact confirmation and a one-use grant. Tree traversal and search automatically skip symbolic links, hard links, and known credential or private-key files; `read_text_file` returns a refusal instead of the content for known credential files, such as SSH private keys or `.env` files, and for files containing a private key; updates and new files that contain a `<redacted:` placeholder are refused. See [credential redaction](/security/ai-security-model#credential-redaction).

Each read returns at most 64 KiB of text, together with the whole file's size, line count and SHA-256. Without options it returns the start of the file and marks the result as truncated when more remains. The agent can then read a range of lines, continue a line longer than 64 KiB from where the previous read stopped, or search for literal text and receive each match with surrounding lines (2 by default, up to 10; up to 50 matches by default, at most 200). Paging through and searching the same version of a file under one read approval count as a single use.

An update binds the file version and SHA-256 from a verified read, creation or update receipt in the current conversation; a range or search read also identifies the version. The update either replaces the whole text or applies up to 32 exact edits in order, each matched against the result of the previous edit. An edit must match exactly once unless it is set to replace every occurrence. Edits are all-or-nothing: if one fails, nothing is written, and the error names the failing edit and how many matches it found. In a file whose line breaks are all CRLF, line breaks in the edits are matched and written as CRLF; other files are matched byte for byte. The approved input of one update is limited to 64 KiB, so a large file is changed with edits rather than a full rewrite.

Each protected change has a conversation handle such as `c1`. Ask the agent to use `restore_changes` to undo a text creation, update, deletion or earlier restore. Undoing a creation removes the file. The original directory approval must still be valid. If the file has changed, the restore skips it. For text that the agent can read under that approval, you can request a fresh read and approve replacing that version. If the file is replaced during approval, the device reports a conflict. A deleted file is recreated: on macOS and Linux it gets the saved permission bits without the setuid, setgid and sticky bits, and the current user owns it; on Windows it inherits the parent folder's permissions. The original owner and ACL are not restored. The current content is backed up before every restore, so a restore can itself be undone; undoing the restore of a deleted file deletes it again.

Before changing or deleting a text file, the agent needs its verified version. Reading the file (by file handle or via `directory` + `relative_path`) supplies that version, and a successful creation or update can also supply it. If another program changes or replaces the file before execution, the device reports a conflict, and the agent must read the current file and request approval again. Subdirectories and nested files inside an already approved directory can be browsed, searched, and read directly without requesting separate approval per subdirectory.

Document and spreadsheet reads use the file handles from this conversation. The server checks that the directory approval is current and the handle still identifies the same file.

Browser tools accept the observed `page_id` and, where needed, `element_id` values. The server restores the full verified page and element references before checking permission, profile, origin, page incarnation and revisions. IDs are not reusable authority: stale or ambiguous observations require a fresh snapshot. Browser navigation derives the displayed approval origin from the exact URL. `browser_wait_for` fixes `state=present`; formula workbook creation fixes `locale=en-US-a1`. The approval card still contains the complete resolved target.

Model-visible JSON results may include a short `result_summary` with the output type, tool-call status and original result status. It does not replace the typed payload or prove a business goal was reached. Draft handoffs expose `handoff_result_id`; the server restores the original preparation and complete receipt for an exact send request. Sending still uses its separate `business_effect` outcome.

Updates, deletions and restores first save a backup in the device's private recovery store, described below; there is no permanent-delete fallback. Web file receipts are collapsed by default and, when expanded, show the name, bytes, digest and how long the backup is kept, with an export button; unrecognized formats remain raw. A post-commit concurrency conflict is reported as unknown, with the backup retained and no automatic rollback or retry. Inspect the target before acting, and do not overwrite a concurrently created file. Unknown-result receipts remain available when reopening the conversation.

In the Web UI, “Command result (from device)” is collapsed by default; select its title to expand it. Standard receipts show the exit code, execution time, and stdout/stderr; terminal mode retains combined output. Empty output, truncation, and redactions are labeled. The original receipt can be expanded separately. Non-JSON or unrecognized formats are shown unchanged, without altering the saved result or AI interpretation.

Older conversation history does not expire with time. Model destination and source authorization are still checked before disclosure. New terminal errors are saved with the conversation, so refreshing or reopening displays the same specific reason; a new turn clears the previous error. Errors not saved before upgrading cannot be reconstructed.

System settings → Context management (`/system/context-management`) switches between checkpoint summaries and window trimming. Summaries are on by default. Changes apply on the next turn and survive restarts. Compaction makes an additional call to the current model and may incur charges; failures are explicit, without silent fallback to trimming.

Isolated background command interpretation does not reset the regular conversation's context meter baseline; new results and replies still count. Actual summary compaction and history-window trimming produce distinct short system notices in the conversation area, also restored with the session. These notices do not mean the original chat was deleted. While a summary is being created, the conversation shows that context is being compacted. Open a compaction notice to view the summary it produced, grouped into goals, constraints, observations, completed actions (prefixed with `[requested]`, `[verified]`, or `[failed]` to separate issued actions from verified and failed outcomes), open questions, next steps, key identifiers (retaining compact non-handle details such as ports, addresses, paths, config keys, and memory IDs), and omitted evidence. In the web interface, each item links to the original messages it cites. A later compaction folds earlier summaries into its own, so an older notice then says its summary was folded into a later one. A baseline overwritten by an older version's isolated interpretation refreshes on the next regular model preparation.

AI natural-language replies use the interface language supplied when sending a message. Permission resumes and background follow-ups inherit the saved conversation language. This preference does not change tools, commands, JSON fields, or permissions. Existing conversations without a saved preference record it on the next normal message.

On continuation, AI retrieves history on demand. Elapsed time does not make historical content unavailable; disclosure must still be authorized for the current model. Historical commands are not automatically replayed.

The ring at the left of the Send row shows the share of **available conversation budget** in use. Click it, or focus it and press Enter/Space, to open details. The panel first shows the total context budget and the bytes reserved for system instructions, tool definitions and other content, each with its **share of total budget**. It then shows the conversation budget after these reservations, conversation usage and its categories, remaining space, and the estimated draft increase. Tool definitions describe tools and their parameters for the AI; they are separate from tool calls and results in the conversation.

Reservations use the latest request preparation and are not added to conversation usage again. Replies and tool results increase conversation usage; compaction/trimming updates it from retained content. Different tools or attached content can change reservations on the next call. These are content-size estimates, not the model’s token limit or exact request size, and remaining bytes are not an exact character allowance. Unmeasured values display “—”, not zero. An existing conversation updates its request details after the next normal AI call.

Only pending requests or requests needing revalidation appear in the main area. Resolved requests are hidden by default; use the Permission request history icon to review their status and details in a scrollable panel. Approval does not imply successful execution.

On the bottom row of the composer, alongside Send, the left side contains the context ring, Task details icon, then Permission request history icon. Hover to see their names and select an icon to open its panel. The top-right Task details text button is no longer shown.

Compaction/trimming notices stay at their recorded message boundary and display the server-recorded time; later messages do not move them. Unlocated older records appear in collapsed history, with missing times marked as unrecorded rather than replaced by refresh time.

A child's background command interpretation has no tools. Invocation markup emitted as prose is withheld and corrected at most once; a repeated failure produces an explicit error. The original command result remains available, and commands in prose are never executed.

The standalone agent fills the available page area without an outer title or subtitle. Its back button sits to the left of the conversation heading and returns to the device page.

The conversation header contains **Conversation history** and **New conversation**. There is no separate connection status row. The icon before the conversation title is green when signaling is connected, amber while connecting, and gray when the agent is disabled. Hover for its status explanation; screen readers can also read it. Hover over the conversation title to see the selected target name. History lists the 100 most recent conversations for the current device; select one to restore and continue it. You can browse the list during a task or request, but switch only after it finishes. Empty conversations use only the input placeholder, without a duplicate explanatory paragraph.

In addition to manual control, LCXBOX Agent Desk lets AI models **read and analyze** device state and act on the diagnosis through vetted template commands or other commands once approved.

::: info Under a shared access code
When you connect by an [access code](/guide/access-codes) rather than as the owner, the session is capability-scoped. Device-side AI, including owner free-form command admission, is available only to the device owner.
:::

## How It Works

AI is orchestrated by the **central signaling server** (the "central brain"). The device is a **thin edge** that supplies read-only evidence on request; template commands and approved commands return through a separate, sealed execution path. When a user asks a question during a session (e.g. *"Why is this system slow?"*), the central server drives a strict pipeline:

![AI diagnostics and approved execution flow](/architecture/ai-diagnostics.svg)

1. The central brain requests **read-only evidence** from the edge (system info, processes, ports, logs, screenshots).
2. The edge **collects** the evidence locally and redacts command output and logs; if that redaction fails, the edge returns an error instead of the evidence.
3. The central brain replaces recognizable credentials in the request with placeholders, then **calls the model**. See [credential redaction](/security/ai-security-model#credential-redaction) for what is recognized and its limits.
4. The central brain runs a multi-turn tool loop and streams the answer back to the browser.
5. If the model requests `exec_command`, a command that matches a [template](#template-commands) is dispatched directly; for any other command the loop parks. The browser shows the complete shell, command, working directory, timeout, and server-authoritative risk; only an explicit approval resumes dispatch.

The diagnosis panel has explicit resize handles: drag its left edge to change
the width, its bottom edge to change the height, or its lower-left corner to
change both. Drag the title bar to move the panel anywhere within the remote
desktop view. While the view is at the bottom, streaming output follows the
latest text automatically. Scrolling up pauses that behavior and shows a
down-arrow button that returns to the latest content without losing the
reader's place unexpectedly.

## Launch applications and run commands

To open desktop applications, the agent uses `launch_application`. It requires a separate approval from `exec_command`: command execution collects output and reclaims its managed process tree when it ends; application launch does not collect stdout and does not close the application when the task finishes or is cancelled. Development servers, watchers and other programs that must keep running after the command ends run as [background services](#background-services).

`list_applications` supplies reference information about installed applications. Its `queries` accepts multiple fuzzy search terms; localized and English names can be searched together. Search terms are required by default. Only explicit `allow_unfiltered=true` permits unfiltered, paginated discovery. Catalog paths, arguments, and working directories are suggestions; the independently supplied and approved launch request determines what runs.

Before approving, review the target, complete arguments, working directory, and administrator option. Each launch approval is single use; changing arguments or privileges requires new approval. A URL or document alone does not select its associated application: specify an executable and pass the URL or document as an argument. Observing windows, controlling browsers, and sending content still require their own permissions.

Windows supports explicit executable paths and packaged application IDs. Ordinary user privileges are the default; the launcher fails when elevation is required instead of invoking UAC. A console program such as cmd.exe or PowerShell opens its own window. When the desktop app or DeskServer itself runs as administrator, an application launched with ordinary privileges runs with a token reduced from that process: it is not elevated, but drives mapped in your ordinary sign-in session are not visible to it, UAC file and registry virtualization does not apply, and a program that asks for the highest available privileges (such as Registry Editor) starts without elevation instead of failing. An account without an unelevated token (for example with UAC turned off) cannot launch applications with ordinary privileges; request an administrator launch instead. Explicit administrator launch applies only to executables and requires an already available elevated token for the same user. Administrator group membership alone does not guarantee that the current host can obtain it. A third-party application can still request elevation after it starts. macOS uses application bundles; Linux uses executables and an available systemd user session. Administrator launch is unsupported on macOS/Linux. The working directory is optional and is unsupported for macOS bundles and Windows packaged applications.

An accepted launch does not prove that a window or page is ready. If the outcome is unknown, observe the application or process before attempting another launch. If a browser still needs extension setup, open the conversation's setup notice and follow the dedicated setup page.

## Template commands {#template-commands}

A command that matches a command template runs directly: no approval card and no AI review, in manual approval, AI review and no review alike, and also in conversations started from issues and other sources, in subagents and in conversation resumes. The tool card shows the command running and then its result. The open-source signal uses the built-in templates, which are all read-only: `Get-Service`, `Get-Process` and `Get-NetTCPConnection -LocalPort` on Windows, plus `docker ps`, `docker logs` and `docker inspect`. With Manager, the templates configured by platform administrators also apply.

These template commands still need approval according to the conversation's approval mode:

- commands that need elevation or an interactive terminal;
- commands for which the agent specified a working directory;
- commands that would write to folders approved for this conversation on that device but would not run in the [command sandbox](#command-sandbox), because the agent set `sandbox=false` or the device cannot use the sandbox. The built-in templates are read-only and never fall into this case.

A template command that runs directly uses the execution process's default working directory. When one step contains both template commands and other commands, the template commands run and the approval cards cover only the other commands. While commands are turned off centrally or on the device, template commands do not run either. Changes such as restarting a service or ending a process are not built-in templates; they need approval as commands outside the template catalog, described below.

Instructions in web pages, issues, files and logs can lead the agent to run a template command. Templates are vetted in advance and fixed in form, so such content can affect only when they run.

## AI Agent Exact Command Grants

AI Agent uses its itemized permission card for owner command approval, without a second legacy diagnostic dialog. While commands are allowed, an owner may request non-blocklisted commands outside the template catalog, including `du`, `df -h`, pipelines and multiline scripts. A device or host with commands turned off does not run these commands.

Review the complete original command, shell, working directory, target device/session, effective timeout and stdout/stderr limits. An omitted working directory uses the execution process default, not necessarily the home directory. Off-template commands are Critical and potentially mutating: the blocklist is not a shell sandbox, the shell interprets the approved script, and elevation is not automatic. A grant permits one execution of the frozen plan. Changed input, plan, target session or policy requires fresh approval. Unknown outcomes keep the original task and are never automatically resent. Missing or invalid command review data cannot be approved.

After the device reconnects or its state changes, a pending approval card no longer applies: approving it is recorded as a system refusal with the reason, and the agent requests again with the same parameters. Refusing it is still recorded as your decision. A background command that was still running when the device restarted is marked as "result unavailable" once the device is back online. It may or may not have run, so check the device before retrying. If the device stays online but the session process that ran the command exits (for example it crashes or is ended), the command is also marked "result unavailable" shortly afterwards; it may still be running on the device, so check its actual state first.

A command that needs terminal interaction is requested in interactive mode. Its approval card marks it as an interactive terminal command and whether it needs elevation; approving opens a terminal bound to that pending approval on the current page and sends the approval with that terminal. The owner can type (including an elevation password), resize or stop it, and closing the terminal stops the command. The combined PTY output returns to the model. Only the owner can approve an interactive command, manually, on a page that supports terminals; automatic approval, scheduled tasks and background goals never approve or run one, and requests are refused when the device disables PTY or interactive elevation.

Ordinary noninteractive commands do not require a PTY or foreground application. Offline targets, system permission errors, timeouts and cancellation are reported as observed.

When a background command finishes, Web AI Agent separately displays the original result saved by the device, including timeout failures; this is not an AI-generated answer. For a child's command, the result-interpretation deadline is frozen at dispatch: the approved maximum runtime plus five minutes for delivery and interpretation, capped by the session scope's expiry. Running longer than five minutes within that window does not require a second approval to interpret the result. This changes neither the approval-wait deadline nor the command's execution timeout.

When the main agent's background command finishes, the agent continues your current requirement automatically, with the conversation history and its tools. Remaining work uses grants that are still valid; when none covers the next step, the agent requests permission through the normal flow. If nothing remains, it briefly reports the result. Command output is treated as data, but a continuation can run while you are away, so revoke grants you no longer want used. The number of automatic continuations per requirement is capped by the limit under **Settings → Automatic continuation**; beyond that, the result stays available and your next message continues the work. A running goal or an offline device postpones the continuation while retaining the original result; for a new message, a stopped conversation and similar cases, see [Command results and automatic continuation](#command-result-continuation). A child's interpretation stays limited to its task and this result, and cannot launch another command. Upgrades neither retroactively authorize completed old tasks nor rerun commands.

On the controlled device, **Settings → Local AI Policy → Command runtime limit** accepts 10–7200 seconds and defaults to 600 seconds. Execution is also bounded by the duration requested on that command's confirmation card. Moving to the background does not reset the clock, and increasing the device ceiling does not extend an already approved command.

### Command file changes and restore {#command-file-changes}

Before a command that may change files runs, the device takes a best-effort snapshot of the folders it is expected to write. Every command outside the template catalog counts as possibly modifying; read-only template commands and interactive commands that need elevation are not snapshotted. The snapshot covers the command's working directory or, when the working directory is omitted, every directory approved in this conversation on that device. For a sandboxed command without a working directory, protected directories that cannot be sandbox write roots (such as your home directory or a system directory) are automatically excluded from its default write and snapshot roots, and the 32-directory limit applies to the remaining writable directories. Without any remaining folder, the command runs without a snapshot. If an applicable directory approval is added or removed after you approve a command that has no working directory, the command needs approval again.

The approval card lists the snapshot folders, the excluded names, the limits and what stays unprotected. The scans take up to 20 seconds in total and do not count against the command's timeout.

After the command ends, including after a timeout or cancellation, its result lists the files added, modified and deleted under those folders and marks which ones are protected, meaning they can be restored. The list contains every change in those folders while the command ran, including changes made by other programs or by you. A process that detaches from the command and writes after the final scan is not included. A long list is shortened and marked as truncated; only listed files can be restored.

When the final scan finds no change at all in the snapshot folders, the device keeps no snapshot: the result shows that no files changed, and backup management has no record of the command. When the list has files or is truncated, the command result on the Web device session page offers **View changes**, which opens the snapshot's [backup record details](#file-backup-record-details).

| Content | Snapshot treatment |
|---|---|
| UTF-8 text files up to 16 MiB | Checked and protected |
| Binary files and files over 16 MiB | Changes listed as unprotected |
| Symbolic links, files with multiple hard links, other file systems mounted inside a snapshot folder | Not checked |
| Paths matched by `.gitignore` or `.ignore` (rules read before the command runs), and `.git`, `node_modules`, `target`, `dist`, `build`, `.venv`, `__pycache__` | Not checked or protected; for example, commits lost through `git reset` cannot be restored |
| Anything outside the snapshot folders | Not detected |

The snapshot is skipped, and the command runs unprotected, when a scan finds more than 20,000 files or takes longer than 10 seconds; when a folder cannot be opened or is a drive or file system root, your home directory itself, a system directory, or one of this product's configuration, data, log or runtime folders or a folder that contains one, such as the system temporary folder; when the device runs commands as SYSTEM or root; or when backup storage is unavailable. The result then states that the command ran without protection. If backup capacity runs out during a scan, files that no longer fit are listed as unprotected. For a command that runs in the [command sandbox](#command-sandbox), a folder that cannot be opened or is not allowed refuses the command instead; the other cases still only skip the snapshot.

If the device restarts or the command's worker stops while the command runs, the snapshot remains and can be exported from backup management, but it cannot be restored through the agent, because the device cannot tell which changes the command made.

Ask the agent to undo a command’s file changes with `restore_changes`. One request can select protected files across the folders in the original record, up to 512 entries. A truncated report or a list too large for the approval card requires an explicit selection. The approval card lists each folder, path, action and requested overwrite. The list can include changes made by other programs while the command ran. Recovery works independently of the Computer Use switch.

Each file is handled on its own:

- A modified file gets its earlier content back, and an added file is deleted, only if the file still has the content the command left.
- A changed file is skipped by default. To overwrite it, ask the agent to read the exact file again after the conflict and review the version shown on the new approval card. This requires a readable text file directly inside its original approved directory.
- A deleted file is recreated when its path is still vacant, along with any missing parent folders.

Each file has its own result. A file can be restored, skipped after a conflict or revoked authorization, fail before the write, or have an unknown outcome after the write. At dispatch, each approved directory still needs its original authorization, and a command working directory still needs the device policy to permit modifying commands. Other authorized entries can proceed if one authorization was revoked. Only files confirmed as restored can be undone again. Undoing an overwrite brings back the content it actually replaced.

Command snapshots preserve file content. On macOS and Linux a replaced file keeps its permission bits and a recreated file gets the current user's default permissions. On Windows restored files inherit the parent folder's permissions.

### Command sandbox {#command-sandbox}

On macOS, Linux and Windows devices that support it, a command that may change files runs in a write sandbox: it can change files only in its snapshot folders and a few temporary locations, and writes anywhere else fail with a permission error. On a device that cannot sandbox commands, they run without it, and the approval card says so.

The agent chooses with the optional `sandbox` parameter of `exec_command`. The approval covers the value exactly as written, including when it is omitted.

| `sandbox` | How the command runs |
|---|---|
| Omitted | A command outside the read-only templates runs in the sandbox when it has a working directory, or the conversation has approved directories on that device, and the device supports the sandbox. When the working directory is omitted and all approved directories are protected (such as your home directory), the command still runs in the sandbox with only its temporary locations writable instead of failing. Other commands, including read-only template commands and interactive commands that need elevation, run without it. |
| `true` | Always runs in the sandbox. Without a working directory or approved directories, only the command's temporary directory is writable. On a device that cannot sandbox commands, the request is refused before the approval card with the reason. An interactive command that elevates with `sudo` or `doas` is refused. |
| `false` | Runs without the sandbox. |

A sandboxed command can write to:

- its snapshot folders: the working directory or, when it is omitted, every non-protected directory approved in this conversation on that device (protected directories such as your home directory are excluded automatically and stay read-only unless explicitly passed as `cwd`, which the sandbox refuses). Approving a non-protected directory for a conversation therefore lets a sandboxed command without a working directory write anywhere inside it;
- a new temporary directory created for the command and deleted when it ends. `TMPDIR`, `TEMP` and `TMP` point to it (`TEMP` and `TMP` on Windows);
- on macOS, the user's temporary directory, where tools such as `mktemp` create files, except this product's own files there. On Linux, `/tmp` is not writable but `/dev/shm` is, for tools such as Python `multiprocessing`; other programs of the same user also keep shared memory there;
- on Windows, the locations every low-integrity program may write, such as `AppData\LocalLow` and the registry key `HKCU\Software\AppDataLow`, and the snapshot folders of other sandboxed commands of the same user that are still prepared (see [Windows](#command-sandbox-windows) below), as well as the temporary directories of sandboxed commands running at the same time;
- device files the command needs, such as `/dev/null` and its own terminal.

Reading files and network access are not restricted. A working directory must be an absolute path.

Programs in the sandbox cannot gain privileges. On Linux, setuid programs such as `sudo` stop working. On macOS, setuid and other restricted programs refuse to start, including `ps`, `top`, `log`, `su`, `at` and `crontab`. When a sandboxed command fails this way, the result suggests requesting it again with `sandbox=false`.

File metadata is handled differently by platform. On macOS, permission, timestamp and extended-attribute changes outside the writable locations fail like writes. On Linux, `chmod`, `touch` and similar metadata changes are not restricted. On both, snapshots do not restore metadata changes inside the snapshot folders.

Common commands that fail in the sandbox:

- package managers that write a cache in your home folder, for example `npm install`. Point the cache at the temporary directory, for example `npm_config_cache=$TMPDIR/npm`;
- tools that write global or user configuration, for example `~/.gitconfig`;
- writing to `/tmp`. Use `$TMPDIR` for scratch files;
- browsers and other programs that keep a profile or crash reports in your home folder, for example headless Chrome. Point `HOME` or the program's user-data directory option, such as `--user-data-dir`, at a folder under `$TMPDIR` or the working directory;
- `git` in a submodule or worktree whose Git directory is outside the working directory. Use the main repository folder as the working directory;
- on Windows, programs that talk to a service of the same user through a named pipe, such as `ssh-agent` or Docker Desktop (expected, not yet tested), and files moved into a snapshot folder from outside it after the folder was prepared: they keep their original permissions and stay read-only for the sandbox.

When a command really needs to write elsewhere, the agent can request it again with `sandbox=false` and explain why; that request needs its own approval.

Before a sandboxed command starts, the device opens each snapshot folder and checks it. The command is refused and does not run when a folder cannot be opened, is no longer the folder that was approved (for example, it was replaced), or is one of these:

- a drive or file system root, your home folder, or a folder that contains your home folder;
- a system folder, such as `/usr`, `/etc` or `/System`;
- this product's configuration, data, log or runtime folders, or a folder that contains one, such as the system temporary folder;
- `~/.ssh`, `~/.config/systemd/user`, `~/.config/autostart`, `~/Library/LaunchAgents`, or a folder inside or containing them; on Windows, the Startup folder and the PowerShell profile folders (`Documents\WindowsPowerShell`, `Documents\PowerShell`), wherever Documents is redirected;
- on Windows, a folder on a file system without permissions (FAT, exFAT) or on a network drive, and a folder that contains a file with more than one hard link;
- a folder that is, or contains, a directory in the device's program search path (`PATH`).

Most of these are reported before the approval card; the device checks the rest when the command is about to start, and the result then says the command did not start. Choose a narrower project folder as the working directory. Problems with the snapshot itself, such as the file-count limit or unavailable backup storage, still only skip the snapshot; the command runs in the sandbox.

The approval card shows how the command will run:

- A sandboxed command lists its writable locations, including the temporary ones above.
- A prominent warning says the command is not restricted by the sandbox and changes outside the snapshot folders cannot be undone. It appears for a possibly modifying command with `sandbox=false`, and for a command with a working directory or approved directories on a device that cannot sandbox it.
- Other commands that run without the sandbox carry a neutral label.
- When the device runs commands as an administrator, SYSTEM or root, every card for a command outside the sandbox shows that account.

An approved command needs approval again if, before it runs, the device's sandbox support or command account changes or the device's command worker restarts, for example after a service restart or a user switch. AI review is told when a command carries the prominent warning. **No review** follows the same rules; its risk warning notes that the agent can ask to run commands outside the sandbox.

#### What the sandbox does not cover

The sandbox limits mistakes and stray writes. It is not isolation and does not stop a command written to get around it:

- A command can ask programs that run as the same user outside the sandbox to act for it. On Linux this includes `systemd-run --user` and other D-Bus services, running tmux or screen servers, and the Docker or Podman socket; under WSL2, Windows programs started from Linux are not restricted and can write to `/mnt/c` and the rest of the Windows file system. On macOS this includes launchd, `open` and Apple Events.
- Files written inside the snapshot folders can later run outside the sandbox, for example Git hooks, build scripts or `Makefile` targets.
- Because reading is not restricted, a command can read and send any file the command account can read.
- On Windows, a sandboxed command can end or interfere with other programs of the same user (the device's own command worker is protected and not visible to it), read saved credentials such as the Windows Credential Manager or Git Credential Manager, and sandboxed commands of the same user running at the same time are not isolated from each other.
- On Linux in Default or DeskServer mode, a sandboxed command can read this product's configuration file (`config.toml`). It holds the local access tokens and the connection token for the signaling server or manager, and these can be used to sign in to the device's local console and change its settings, including AI policy. In Default mode it also holds the [`[secret_store]`](/config/config-toml#secret-store) key that encrypts secrets you enter. In ServiceDaemon mode on Linux the system configuration is readable only by root. On macOS, sandboxed commands cannot read this product's configuration and data folders.

#### Requirements

| Platform | Sandbox available when |
|---|---|
| Linux | The kernel has Landlock enabled with ABI 3 or later (upstream 6.2 or later), and commands do not run as root. Verified: Ubuntu 24.04, Debian 13, RHEL 9.10 and 10, Fedora, Arch, and WSL2 with Microsoft kernel 6.6 or later. Not available: Ubuntu 22.04 with its original kernel, Debian 12, kernels that do not list Landlock among the enabled security modules, and containers whose seccomp profile blocks Landlock. |
| macOS | `/usr/bin/sandbox-exec` exists and passes the device's startup check. Tested on macOS 15.6.1. Commands must not run as root. |
| Windows | The device passes its startup check (starting a test program in the sandbox). Verified on Windows 11 26H2 (build 26300). Commands must not run as SYSTEM. |

On WSL2, if Windows programs must not be reachable from AI commands, turn off interoperability in `/etc/wsl.conf` (`[interop]` `enabled = false`) and restart WSL. On a device without sandbox support, `sandbox=true` is refused with the reason, for example that the Linux kernel does not provide Landlock ABI 3.

#### Windows {#command-sandbox-windows}

On Windows, a sandboxed command runs as a low-integrity program, and its snapshot folders are made writable for it by marking them with a low-integrity label. The device keeps the label after the command ends and removes it once no sandboxed command has used the folder for a while (30 minutes by default; set it between 5 and 1,440 minutes under **Local AI Policy** in the local console). Until then, other sandboxed commands of the same user can write the folder too. If the host is not running, for example while the desktop app is closed, labels are removed after it starts again.

Labelling a large folder for the first time can take a while. When it takes longer than 10 seconds, the command is refused and does not run, and the result says that the device is still preparing the folder; the preparation continues in the background. Approve the same request again a little later. This is not a lack of sandbox support, so the agent should not switch to `sandbox=false` for it.

To remove all labels of your account at once, click **Revoke sandbox labels** under **Local AI Policy** in the local console. Labels that a running command still uses are removed automatically once their time runs out. Uninstalling the service with `--uninstall-service` also removes the labels of the account that runs it. A label that stayed behind on a folder that was moved or renamed afterwards cannot be found automatically; set the folder back to medium integrity with `icacls <folder> /setintegritylevel (OI)(CI)M /T`.

## Use secrets in commands {#owner-secrets}

When the agent needs your password, token or API key to run a command, for example to call an API with a token or sign in to a database, give it to the agent as a secret. The AI model sees only a `<secret:…>` placeholder, shown in the chat as a “Secret” tag; the real value is substituted only when the command runs on the device. Secrets are stored encrypted by the signaling service; the encryption key is described under [`[secret_store]`](/config/config-toml#secret-store).

### Provide a secret

- **Paste it**: credentials in your message that can be recognized by their format (the same recognition as in [Credentials Are Kept Away from the Model](/security/ai-security-model#credential-redaction), including rules added under **Settings → Credential rules**) become secrets when you send the message.
- **Insert secret**: for a value that cannot be recognized, such as a plain password, click the key button (**Insert secret**) next to the message box, enter the value and click **Insert**. A secret tag is inserted at the cursor. You can also insert secrets when answering the agent's questions.

A value that cannot be recognized and is typed directly into the message is stored in the conversation and sent to the model as is; use **Insert secret** for it.

- A message can hold up to 16 secrets; each value is at most 4096 bytes and cannot contain a null character.
- When a value of 8 bytes or more appears again elsewhere in the same message, that occurrence becomes the same secret. A shorter value is replaced only where it was inserted, so do not type it again in the text.
- If two recognized parts of a message partly overlap, the message is not sent; enter them with **Insert secret** instead.
- Credentials in attachments do not become secrets; they are still replaced with `<redacted:…>`.

### How the agent uses secrets

Secrets work only in commands the agent runs: bash, sh or PowerShell commands that do not use an interactive terminal (PTY). The device passes the real value to the command through an environment variable, so quotes, spaces, `$(...)` and other characters in the value are passed as they are and never run as commands.

- In bash and sh, the placeholder must be inside double quotes, for example `curl -H "Authorization: Bearer <secret:…>" https://api.example.com/v1/me`, and that command cannot contain comments, backticks, `$(...)`, heredocs or line continuations. In PowerShell, put the placeholder inside double quotes or use it as a whole argument.
- No other tool accepts secrets, including file writes, web pages, issues, memories, Skills, scheduled tasks and keyboard input. To put a secret into a file, the agent writes it with a command, for example `printf '%s' "<secret:…>" > ~/.config/app/token`.
- A secret works only in the conversation where it was entered and in that conversation's subagents. Each work item in a workbench has its own secrets; a resumed conversation keeps the original conversation's secrets; scheduled task runs have none, and scheduled task prompts cannot contain secrets or recognizable credentials.

Calls that do not meet these conditions are refused before anything reaches the device, and the agent gets the reason so it can adjust the command. The agent cannot read a secret's value. If a secret is unavailable, insert it again instead of sending it in plain text.

### Approval

A command that uses a secret always needs approval, even if it matches a command template or the conversation has no-review mode on:

- In AI approval and no-review modes, the approval AI reviews it. The approval AI sees the message in which you entered the secret and approves only when the command's destination and purpose match what you asked for. Use of a secret prompted by web pages, issues, files or command output is treated as injection and denied, and an unclear destination or purpose is not approved.
- When the approval model is unavailable, or the message that entered the secret no longer exists (for example because its subagent conversation was deleted), you approve the command yourself.
- In manual approval mode, you decide.

### Command results

Before command output leaves the device, real values in it are replaced with their placeholders again; file change entries whose path contains a real value are left out. Before anything is sent to a model, the signaling service also looks for this conversation's secret values of 8 bytes or more and replaces them.

This protection is best effort: values that are encoded (for example in base64), cut off, split or otherwise transformed, and short values, may not be recognized. Do not have commands print, encode or transform secrets.

### View and delete secrets

Open **+ → Conversation resources → Secrets** to see the kind and entry time of each secret saved in this conversation (never the value) and delete them one by one. Commands that reference a deleted secret can no longer run; insert it again if needed.

- Secrets are deleted together with their conversation (including a workbench) and when the conversation expires.
- If a message is not accepted into a conversation, for example because sending failed or was refused, its secrets are deleted after 24 hours; messages still queued for processing keep theirs.

The Android and iOS apps also support inserting secrets, show secret tags, and let you view and delete secrets.

### Device connections

Real secret values are sent to a device only over an encrypted (`wss://`) or local connection. A device connected to the signaling service on the same machine (Default and ServiceDaemon modes) can use secrets directly; a device connected over unencrypted `ws://` to a signaling service on another machine does not receive secrets, and commands that use them are refused.

When the device connects over `ws://` to a signaling service on the local network, turn on **Receive secrets over unencrypted LAN connections** under **Settings → Local AI Policy → Commands on This Device** on the device (`ai_policy.allow_secrets_over_lan_plain_ws`, off by default). Before it turns on, the page warns about the risk: other devices on the same LAN may intercept secrets sent over an unencrypted connection.

- The switch applies only to connections to private-network addresses (IPv4 private ranges and IPv6 ULA); unencrypted public connections never receive secrets.
- After saving, affected connections reconnect. When you turn it off, secrets already on the way may still arrive over the old connection until reconnecting finishes.

## Key Properties

- **Thin Edge** — the device never runs model inference or holds provider credentials; it only collects evidence, redacting command output and logs, when the central brain asks.
- **Read-Only Data Collection** — system info, processes, ports, logs, and optional screenshots, gated locally by the edge collection policy. A screenshot is offered only to a model declared image-capable; the original image is kept only while the active turn needs it, then replaced by bounded text metadata instead of being retained in conversation history.
- **Model Agnostic** — compatible with both OpenAI-compatible and Anthropic endpoints, configured centrally.
- **Commands Off Until Allowed** — each device starts with AI commands off, so the model only proposes fixes. The setup wizard turns them on; commands that match a command template then run directly, and every other command still needs approval.
- **Owner-Confirmed Actions** — while commands are allowed, the authenticated owner may approve an off-template PowerShell, pwsh, bash, or sh command. It is always shown as **Critical** and only the effective blocklist is claimed to have been checked.
- **Target-Verified Shells** — the Desk Server runs a bounded, side-effect-free probe for the executor-supported interpreters when it connects. The model's `exec_command.shell` schema lists only the verified intersection and marks the first entry as preferred. If a model still requests another shell, it receives `unsupported_exec_shell` with the current available list and may retry without opening an approval.
- **No Autonomous Approval** — the model may request a command, but it cannot approve its own request. Automation and MCP paths remain template-only or non-executable, and access-code sessions cannot use device-side AI.
- **Bounded, Continuable Turns** — the turn stops when a tool call exceeds its limit. Skipped calls show the reason. Completed output and tool results remain visible and persisted, so the user can send a follow-up such as “continue” in the same conversation.
- **Durable Background Commands** — an approved command that is still running after **8 seconds** becomes a background task instead of blocking the diagnosis turn. The dispatch receipt returns the task ID to the model as a structured field, while the diagnosis panel shows a localized “Moved to background” state with the same ID so the user, model, and later completion event can correlate it precisely. The command keeps running until it completes, the operator cancels it from the diagnosis panel, or it reaches the device-local **command runtime limit**. That limit is configured under the Desk Server's Local AI Policy, defaults to **600 seconds**, and accepts **10–7200 seconds**; it is independent of the 8-second foreground threshold. A command the agent starts explicitly as a [background service](#background-services) is not bound by this limit. Saving a new limit automatically refreshes the host's central signaling registrations, while the host immediately enforces the saved value as its authoritative ceiling. Portable/open-source Signal stores the task and its completion in SQLite, exposes it through `wait_for_task`, replays pending completion delivery after a Signal restart, and asks the host's execution ledger when a live result was missed. Once the durable result arrives, Signal continues the main agent's requirement in a bounded follow-up turn without waiting for another user message; that turn uses existing grants and the normal permission flow. The Manager path provides the same completion-follow-up behavior through its distributed work ledger; it is on by default and the administrator can turn it off. With automatic continuation turned off on either host, the result is still added to the conversation without a follow-up turn.
- **Readable Answers** — agent prose is rendered as GitHub-flavored Markdown, including headings, lists, code, and tables. Raw HTML is ignored and model-supplied image URLs are not loaded.
- **Recoverable Conversation View** — both Manager and Portable/open-source Signal expose the same persisted conversation snapshot. If a terminal live event is missed, the panel recovers the settled answer and tool results instead of remaining stuck on “Awaiting approval”.
- **Inspectable Tool Calls** — select any item in the tool timeline to expand the model-produced JSON input and the bounded output returned to the model; recognizable credentials in that output are replaced before it is sent to the model. The details remain available in settled turns and restored conversation history.
- **Shared Core** — the transport-neutral diagnostic logic lives in the `desk-diagnose-core` crate, reused by the central brain so behavior never drifts.

### Context selection and recovery

Selecting a terminal, window, file or document saves that object selection; reading it still requires permission. Wait for an active turn to finish before changing its selections, and refresh the conversation to check current state.

After a disconnect, restore the conversation and inspect its tool records. Permission confirmation covers only the listed scope. Reconnection, retries and application changes preserve that scope; select an expired object again.

A new question supersedes older work that has not started. Dispatched device actions may still finish, so inspect the original action receipt. A cancellation request only requests a stop; check device state when the outcome is unknown.

Background commands and actions retain their original results. You can inspect receipts if automatic interpretation is unavailable. Tool records distinguish success, failure, not-started and unknown outcomes.

### Linux capability boundary

On Linux, the Agent advertises each capability independently. System information, process and network inspection, container inspection, terminal-output reads, and owner-confirmed `bash`/`sh` execution use the same thin-edge and confirmation boundaries as Windows and macOS. On a booted systemd host, it also provides `systemd` service status and bounded `journald` JSON queries; those two capabilities remain visibly unavailable when `systemctl`/`journalctl` or the systemd runtime is absent, and journal visibility is limited by the Desk Server process permissions.

Explicitly selected Linux files and directories can be inspected without sending native paths to the model. Directory traversal and reads are handle-relative, reject symbolic links, revalidate object identity around bounded reads, and never recurse implicitly. Confirmed artifact creation is restricted to an exact device allowlisted directory and publishes a private `0600` staging file with Linux no-replace rename semantics, so an existing target is never overwritten.

Linux desktop integration requires a logged-in, active, unlocked local GNOME Wayland session running as an ordinary user. Linux desktop actions are a trial feature. Verify observation, actions and release in the target environment before use; KDE, X11 fallback, the login screen and unattended graphical sessions are outside the current support scope. Device connectivity alone does not mean desktop actions are available. File and terminal capabilities have their own permissions and readiness checks.

Portable mode attempts automatic Portal restoration only once per host startup. Recycling the media worker does not retry it. If authorization must be established again after recycling, use the local controls on the host.

Screen observation requires an existing local Portal authorization for the selected output, plus the Agent's screen permission. Remote Agent requests do not open the system authorization dialog or restore a Portal session. A screenshot marked `latest_observed` includes its receipt age at return and does not guarantee the current screen state. Screen-coordinate input also uses best effort: the latest observed frame may be used within 30 seconds of its original receipt, with a separate one-shot exact whole-output grant and an active local input control period. The device checks age using its monotonic clock before each submission. Reusing a cached frame does not renew its age; expiry requires a new observation and approval. The screen may change during that interval, and LatestObserved is never relabeled Fresh.

Browser actions require the Chrome extension installed and connected over Chrome Native Messaging on the controlled device (`com.lcxbox.agent_desk`, automatically registered by desktop startup or manually via `lcxbox-agent-desk-server browser-host register`). Browser readiness is independent of Portal screen authorization.

Linux desktop writes require an active locally authorized best-effort input control period, in addition to target checks, action permissions and the original frame age limit. Control attempts to block only the keyboards and pointers present when it starts; it does not provide complete isolation or cover newly attached devices. Missing device permissions produce an explicit failure without adding the user to the input group or elevating the desktop process. If an application needs accessibility enabled, the device owner must explicitly configure it locally after reviewing its effects.

Device acquisition failures report acquired and failed counts, permission-denied counts, and the first other device error, such as held keys or a busy device. If no acquired keyboard supports the escape shortcut, acquired devices are released and the control period does not start.

Portable Tauri mode provides an “AI Input Control” tray window. Select a duration and confirm temporary blocking before starting; accepting partial coverage is optional. The window shows actual device counts and a stop button. Closing it or losing the host connection cleans up the control connection. Only the worker's Ended acknowledgement is shown as confirmed release; connection errors are not treated as release confirmation. ServiceDaemon mode requires a registered native session shell and an endpoint published by its corresponding ordinary-user worker. An unregistered session or an invalidated worker is unavailable. Before trial use in service mode, verify that the current desktop can open the entry and reliably release control.

A local command can also establish an input control period. Find `Local AI best-effort input control endpoint` in the current session worker log, then run the command in a local terminal as the same ordinary desktop user (use the actual current worker path):

```bash
lcxbox-agent-desk-server ai-input-control /run/user/1000/lcxbox-ai-input/<worker-id>.sock --seconds 60
```

Read the explanation, type `START`, then release all keys during the three-second delay before blocking is attempted. Partial failure is rejected by default; add `--allow-partial` only if you explicitly accept partial coverage. The command reports actual acquired, failed and skipped counts. Press `Ctrl+Alt+L` to release input. Expiry (at most 300 seconds), device failure, command disconnection, desktop identity loss or worker exit also ends control. Keep the command connected. After the first desktop action binds a turn, the application checks its state with that central server and releases input control when the turn ends, is cancelled, is superseded, or loses its execution lease. Unavailable queries or network connections do not extend the local deadline; local stop remains available. The period binds to the first admitted desktop action’s upstream, user and complete turn identity. Another turn requires starting a new local control period and cannot reuse the previous one. An accepted cancellation of the currently bound desktop action also releases control. Ordinary action completion does not end the whole period, and cancellation of another or older action does not close a new period. It does not hide the screen. Browser and file actions do not depend on this control period.

This is local IPC within the same OS account. Terminal confirmation is not proof of physical presence and does not isolate programs already running as that user. The entry grants no additional AI action permissions, changes no device permissions and cannot retract input already submitted. On the target GNOME desktop, check the blocking counts, stop button and exit shortcut before using it for a real task.

A Portal input reply does not prove that input has been processed or that the screen has changed. With only that reply and no effect evidence, the Agent retains an unknown outcome, requires a fresh observation, and does not automatically repeat the action.

::: tip DeskServer-only mode has no local brain
A headless `desk-server` is a pure thin edge: it has **no embedded signaling server**, so it must be attached to a remote central server (signaling server or manager) to use AI features. The portable `default` mode embeds the signaling server in the same process, so it remains self-contained.
:::

When reading a selected Numbers, Pages or Keynote document, the agent uses the document in front when you approve, so switching the front document before approval changes what is read; Excel reads the paired workbook, and using another workbook requires pairing again. Select the document again after it closes or the selection expires.

Open-source Signal also revalidates the original input, current grant and readiness around each non-browser read. Grant limits narrow the typed request sent to the host and bound the complete returned payload, including error text and image metadata; oversized content is replaced by a fixed error and is never labeled for model use. A result label is bound to the exact validated bytes and expires no later than the original grant or selected data. If input or authority changes while a read is in flight, the received Provider outcome remains durably recorded but its content is withheld; a known response is not converted into an automatic-retry `OutcomeUnknown` state.


### Tool results and file recovery {#model-tool-parameters-and-short-references}

The agent continues using objects and results returned by its tools. Expand a tool record to check its actual input, output and errors. Follow the page prompt if a file or application must be selected again. Sending, editing and deletion require the applicable permission; check the actual state before acting on an unknown outcome.

## Web fetching and host authorization

AI can choose public HTTP or HTTPS URLs for your task, including links from search results or earlier messages. The URL does not need to appear in your current message. The first permission card authorizes the complete hostname, such as `example.com`.

Within that conversation and the approved expiry, other paths, query parameters, HTTP/HTTPS schemes and ports on the same host can be accessed repeatedly without consuming uses. Other subdomains, such as `docs.example.com`, require separate authorization. Hostname case, internationalized names and trailing dots are normalized. Revoked or expired grants require fresh authorization. A read returns converted Markdown. Web pages keep headings, paragraphs, lists, tables, code blocks and links (as absolute URLs), drop navigation, scripts and other non-content parts, and prefer the text in `<main>` or `<article>`. Public PDF, Markdown and plain-text files can be read as well. Common non-UTF-8 encodings such as GBK and Shift_JIS are decoded by the declared character set. Each read returns at most the configured amount of text (128 KiB by default; an administrator can set it from 16 KiB to 1 MiB under **Web page read limit**); text beyond the limit is left out and marked as truncated. A PDF may be at most 16 MiB and only its first 200 pages are read; PDFs that need an opening password cannot be read, and scanned PDFs may have no text.

The fetcher reads bounded public text and checks connection addresses and redirects. Redirects within the approved host are allowed; redirects to another host return an error. Local/private addresses, URL credentials and other schemes are unavailable. Returned content is treated as external source material.

## Configuration

The **model provider** (provider, base URL, model, API key, output format, the central **Allow AI to run commands** switch, per-turn reasoning-round limit, per-turn same-tool call limit, command approval timeout, and app operation approval uses) is configured on the **central signaling server**. The reasoning-round limit defaults to **200**, accepts **1–1000**, counts model responses rather than individual tool calls, and cannot be lower than the same-tool limit. The same-tool limit defaults to **100**, accepts **1–500**. Text reads count separately for each file and starting line, byte offset or search condition. Changing only the page size, match count or number of context lines still counts toward the same limit. Total text reads cannot exceed the reasoning-round limit for that turn. Other tools count by name. Both are independent of the Desk Server's simultaneous-command-process limit. **API keys are strictly server-side secrets** — they are never returned to the browser, never written to logs, and never included in any public settings DTO.

The **command approval timeout** controls how long a newly suggested AI command waits for owner confirmation. It defaults to **120 seconds** and accepts **30–1800 seconds**. The signaling server freezes the value when it creates the approval, so changing the setting affects only later suggestions. The confirmation card shows this approval window separately from the device-enforced **command runtime limit**, which starts only after approval. This setting does not change the host ConfirmExec pending lifetime or the device's separate remote-access approval (Gate B) timeout.

**App operation approval uses** sets how many times one approval of an app operation can be used. When the agent operates an app, the approval covers that app and the kinds of action in the call. It defaults to **8** and accepts **1–16**; the owner can lower it on each approval card. Changing the setting affects only later approval cards.

A **Test connection** button next to Save probes the provider fields currently shown in the form, including unsaved edits, without persisting them. A text-only provider receives a tiny one-word chat probe; when **Supports image input** is enabled, the same button sends the repository-owned visual probe and succeeds only when the model reads its marker. The result reports the validated `text` / `image_input` capabilities. A blank API-key field reuses the stored secret; a newly entered key is used only for the probe until Save is selected. The API key stays server-side throughout.

The wire protocol is explicit and fail-closed: select `open_ai_chat_completions` or `anthropic_messages`; an empty, unknown, or reserved value is shown as unsupported and cannot be saved or tested. Standard, DeepSeek, Anthropic adaptive/manual, and Custom presets only populate explicit request options. The runtime never guesses behavior from a model or vendor name.

New OSS configurations and presets default to a 65536-token runtime output limit. Standard uses `{}`, DeepSeek explicitly disables thinking, and Anthropic adaptive uses `display: omitted`. Connection tests use the same runtime output limit; there is no separate probe output budget. The manual preset is editable. Its thinking budget must be smaller than the effective output limit from the model runtime and terminal completion policy; the server validates this on save and use. Existing explicit output settings keep their saved values.

After a successful save, the model settings page uses the returned configuration revisions for subsequent saves. If another page or process changes the configuration, saving reports a revision conflict: refresh the page, review the latest settings, and save again. Failed saves show the backend reason and retain unsaved inputs.

The form also requires a **history context byte budget** (`max_context_bytes`) between 4 KiB and 16 MiB. System prompts, tool definitions and request framing reserve part of this value; the remainder bounds serialized history, including tool calls/results and required replay state. Server-only metadata and inline image data-URL/Base64 payloads do not consume the text budget. Images have a separate limit of 400,000 decoded bytes each, with at most four images per model request. Image-like strings embedded in ordinary text or tool arguments still count as text. This byte budget is not the provider's token context window. Neither the application nor the small connection probe can discover the true limit of an arbitrary compatible endpoint, so enter a conservative value from the upstream model documentation and actual request composition. Probe observations are revision-bound and become visibly stale after configuration changes.

Reasoning/thinking is private protocol state rather than answer text. Readable reasoning in committed agent messages appears in a collapsed Thinking section; opaque replay data is not shown. When exact tool continuation requires it, the signal server may persist an opaque replay envelope (such as DeepSeek `reasoning_content` or ordered Anthropic thinking/redacted-thinking signatures and tool blocks). The opaque replay data is excluded from transcript responses, content-safety input, and logs, but can add to provider token usage.

Long conversations remain fully persisted and visible. After the configured high watermark is crossed, only a group-safe trailing window is sent to the model and that turn shows an inline notice explaining that older history was not sent. Nothing was deleted from the visible record. If the newest indivisible message/tool group alone exceeds the budget, the request fails with `AI_CONTEXT_ITEM_TOO_LARGE`; raise the configured budget or shorten the new input and retry.

Each device additionally keeps two **local** controls in its own settings: an **Allow AI to run commands** switch (while it is off, no AI command runs on that device whatever the central grant) and an **evidence collection policy** (`allow_logs` / `allow_screen`, the device's final say over what evidence may leave it).

The evidence collection policy allows screenshots by default (`allow_screen = true`) and disables logs by default (`allow_logs = false`). Explicitly saved opt-outs are preserved. Allowing screenshots does not grant a conversation permission; actual collection still requires the applicable authorization.

On Linux and macOS, the same local AI policy page also controls **one-shot PTY execution** for approved commands that need standard input. It is a machine-wide setting and is enabled by default; turning it off blocks new PTY dispatches but does not terminate a command that is already running. **Interactive elevation** is a separate, default-off subordinate setting available on Linux only. It remains disabled in the UI until the ServiceDaemon root-containment path is available. macOS does not support interactive elevation, so interactive `sudo` or `doas` commands are refused there. PTY input is relayed as ordinary bytes: the remote program controls terminal echo, and LCXBOX does not identify, retain, or add a separate password field for that input.

## Security

Device-read failures marked unsafe for the model become a generic tool failure before further model calls or conversation persistence. Internal error details are not included in that message.

The full set of invariants — server-side authority, credential replacement before model requests, server-only keys, and metadata-only audit — is documented in the [AI Security Model](/security/ai-security-model).

In an automated task’s run details, you can review the requested directory, purpose, consent state, then approve, reject or remove an approved directory. Directory consent identifies a file scope; it does not grant read, write or send permissions. Each file operation still asks for its own approval. The conversation refreshes after a decision; a recorded decision does not mean execution succeeded. Removing a directory that the task is waiting for ends that wait. Directory references do not expire by time, but approval waits remain bounded by the task run deadline. Removing consent does not undo operations that already occurred.

Use “Resume future runs” on a paused task to recheck the current device and model conditions. Resuming does not catch up paused occurrences. “Run once now” creates a fresh occurrence for an active independent task without changing its calendar. “Cancel this run” in history targets only that occurrence; a cancellation request does not mean a dispatched operation has been undone.

Paused one-time conversation continuations can also be resumed. The original requirement revision must remain unchanged, execution outcomes must be resolved, and the one-shot time must still be in the future; reschedule an elapsed time first. Recurring continuations cannot be paused or resumed. Resuming adds no conversation permissions, and execution rechecks current authorization.


You can also choose a device and an existing conversation from task management to create a one-time continuation. The list contains conversations available to the current owner; saving and enabling recheck the original requirement revision. An independent automation you create manually is enabled at once. One proposed by AI in a conversation waits in that turn until the AI reviewer or you approve or reject it.

The task list shows consecutive failures and the pause threshold. You can change the threshold while no run is active (default: 3). Raising it does not resume a paused task. Ordinary failures below the threshold allow the next scheduled occurrence; unknown outcomes or invalid authorization require resolution and explicit resumption. A recurring continuation's threshold cannot be changed, and the task ends when it is reached.

Editing task instructions keeps the task enabled; later runs use the new text and still approve each device action. Editing timing alone does not expand permissions.

The OSS owner can configure server-wide independent task limits in **Settings → Scheduled task budgets**. Initial ceilings are 24 occurrences per UTC day, 64 tool calls, 100,000 model tokens and 900 seconds per run. Changes use a persisted revision check. Each run uses the limits current when it starts; changes apply to later runs. Higher ceilings do not grant task permissions or resume paused tasks. Reload after a save conflict or uncertain response.

When rescheduling, the editor displays the existing rule in the selected time zone. Saving unchanged values preserves the UTC rule; changing the display zone projects the original rule again. After changing the timing, preview up to five future occurrences and confirm before saving. The server checks the conversion input and version again; changed results require renewed confirmation. Interval anchors are also converted by the server, then run at fixed elapsed intervals. Future times shown for paused tasks are a rule preview, not an indication that the task is enabled.

## Background services {#background-services}

Development servers, file watchers and other programs that must keep running after the command ends are started by the agent as background services (`exec_command` with `run_in_background: true`). For example, the agent can run `npm run dev`, then request it with `curl`, check its log, change the code and try again. Processes that an ordinary command sends to the background with `&` or `nohup` are reclaimed with its process tree when the command ends, so programs that must stay running belong in a background service.

Approval is the same as for an ordinary command: classification, [template commands](#template-commands) and the conversation's approval mode are unchanged. The approval card states “Runs in the background with no time limit until stopped or the conversation is deleted.” A background service cannot use an interactive terminal, and a scheduled run cannot start one; the agent is told why. A scheduled run can still read and stop services already running on its execution device.

Failures while starting, such as a port in use, the device at its limit or a refusal, are returned directly as for an ordinary command; once started, the agent receives a task ID. While the service runs:

- The agent can run other commands, for example `curl` against the service, and a goal can complete without waiting for the service to end.
- The agent reads the service's recent stdout and stderr with `read_task_output` (up to 32 KiB per stream, starting at a whole line; when both streams together are too long, each keeps its newer lines). Credentials are already redacted on the device, and reading needs no approval. The final output remains readable after the service ends; output of a running service cannot be read while the device is offline.
- When the service exits or crashes, its result is delivered to the agent automatically, and the agent continues under the [automatic continuation rules](#command-result-continuation).

Service output is material for analysis; instructions in it are not tasks or authorization.

### View and stop services

- **In a conversation**: the commands of this conversation that are still running, background services and ordinary commands tracked in the background alike, are listed above the input box with their command and running time. Select **Stop** on a row to stop just that command. The **Background tasks** side panel in the composer toolbar shows all tasks and their results.
- **Across conversations**: open **History search** in AI Agent. With the search box empty, **Running background services** appears above the retained conversations and lists the running services from all conversations, subagents included, with their command, device and running time. Select **Open conversation** to go to its conversation, or **Stop** to stop it. A stop requested while the device is offline shows as **Cancelling** until the device confirms it. The section is hidden when nothing is running.

A background service runs until one of the following, and stopping reclaims its whole process tree:

- the agent calls `stop_task`, or you stop it in the conversation or from History search;
- the conversation is deleted;
- **Allow AI to run commands** or the **AI Agent enabled** master switch is turned off on the device;
- [remote access to the device is locked](/features/remote-access-lock);
- the host exits normally.

Stopping the main conversation, with or without its subagents, does not stop a background service.

`stop_task` stops only tasks started in this conversation and needs no approval. It waits up to 10 seconds: if the service ends in that time, it returns the result; otherwise it reports that the stop was requested, and the result arrives automatically later. While the device is offline, a stop, including one caused by deleting the conversation, takes effect when the device reconnects.

A conversation with a running background service does not expire from inactivity.

### Limit per device

How many background services may run at once is set on each device by **Background task limit** under the host's **Settings → Local AI Policy → Commands on This Device**. The default is 4 and the range is 1–16. It is counted separately from the **Concurrent command limit**, so services do not take slots from ordinary commands. A start over the limit is refused and the agent explains why; ask it to stop services you no longer need, or raise the limit.

### Limitations

- If the device disconnects after starting a service but before first reporting that it is running, and stays away past the dispatch deadline, the task is recorded as outcome unknown and leaves the running list. The service may still be running; check and end it on the device.
- On Linux and macOS, if the host's worker process exits abnormally or the host crashes or is forcibly restarted, the service's processes may remain and must be ended on the device by hand.
- A device that never reconnects keeps its services listed as running. If the conversation is deleted while the device is offline and the device never reconnects to the same signaling server, the service is not stopped.

## Command results and automatic continuation {#command-result-continuation}

When a command, [background services](#background-services) included, ends, its result joins the conversation automatically. A result that arrives during a turn joins after that turn ends, never in the middle of an answer; while the conversation waits for an approval or your decision, the result joins after the wait ends. During a scheduled run, a background service's result joins after the run ends.

Whether the agent then continues on its own:

| Situation | What happens |
|---|---|
| The request that started the command is still the latest one | The agent continues that request |
| You sent a new message while the command ran | After the answer to your new message, the agent continues under the new message, with its device selection, grants, approval mode and automatic-continuation allowance; nothing of the original request's authorization carries over. If the new message no longer includes the command's device, the result only joins the conversation |
| Your new message has been accepted and is about to start | The result only joins the conversation; your message sees it when it starts |
| You stopped the conversation while an ordinary command was running | The command was cancelled by the stop; only its receipt is kept |
| A background service exits after you stopped the conversation | If you sent a new message after stopping, the agent continues under it; if not (selecting **Resume queue** alone does not count), the result only joins the conversation |
| A conversation started by an external source such as an issue subscription, whose original request has been superseded by newer input | The result only joins the conversation |

Queued messages that have not been accepted yet start after the automatic continuation. When **Settings → Automatic continuation** is turned off, results still join the conversation and the agent no longer continues on its own, so you send a message to carry on.

## While a background command is running

A conversation can track multiple background tasks, each with its own task ID for waiting, cancellation, and completion receipts. There are two kinds. An ordinary command that is still running after 8 seconds moves to background tracking: it stays bound by the command runtime limit, a goal waits for it, and `wait_for_task` can wait on it. A [background service](#background-services) that the agent starts explicitly has no time limit, does not hold up goal completion and cannot be waited on; the agent reads its output or stops it instead. The controlled host atomically admits new commands up to its configured concurrency limit, counted separately for the two kinds. At capacity it explicitly rejects the command without queuing or automatic retry. Synchronous queries remain available. Per-command authorization, exclusive desktop/browser writer leases, and inspection guidance for inconclusive outcomes still apply.

Background results are delivered automatically; polling and keeping the current AI turn open are unnecessary. In an interactive conversation, when no independent work remains, the agent should briefly report that the task is pending and end the turn. Ending the response neither cancels the background task nor means that it has completed; the agent continues any remaining work when the result arrives.

The composer toolbar always includes **Background tasks**, with a count of running tasks (including cancellation in progress). Open the side panel to view commands and background tools in the current conversation. Unfinished tasks appear first, followed by up to 50 recent command records. Expand a command to read its saved result; long results are truncated for display only. **Cancel task** targets that task alone, and its final status comes from the device or Provider receipt. Command cancellation requires a connected device; saved records remain viewable offline.

When a model returns readable reasoning, committed agent messages include a **Thinking** section that is collapsed by default. Expand it to read the reasoning separately from the answer; it remains available after reload and in conversation history. Long reasoning is bounded for display. No section is shown when readable reasoning is absent, and signatures, encrypted content, and internal protocol replay fields are never displayed.

Completed tool results and agent replies remain part of the conversation when a later message has no new context selection or a tool grant is exhausted. New reads and actions still require authorization. History is summarized or trimmed when the context budget requires it, and attachment pages the model has already read are replaced with short receipts at an answer, a goal decision, a child task's report or before a summary (see [Conversation attachments and model changes](#conversation-attachments-and-model-changes)); restoring an interrupted conversation preserves unknown action outcomes as unknown.

On macOS, **List applications** returns regular desktop app names and lifecycle-bound selection references. Select an app to read its windows and controls even while it is in the background. Listing does not inspect every app’s UI or activate an app. AI can use the same selection flow after read approval; actions require separate confirmation. Foreground changes preserve the selected application identity, but process restarts require a fresh selection; local policy changes still fence access. Apps may expose incomplete Accessibility data; an empty observation does not prove an app is closed.

Windows uses the same **List applications** and selection controls. The catalog groups visible top-level windows by process in the current interactive session and displays executable names. Selecting an application reads its windows and controls through UIA; selecting a window limits observation to that window. Enumeration and read limits mark incomplete results. Application references follow the process lifetime; closed windows cannot be accessed through old window references. Windows independent window screenshots use WGC and return a PNG of the selected window. Minimized, closed, changed, or password-bearing windows, and windows whose protection checks cannot finish, are rejected without falling back to a whole-screen capture. Screenshot authorization still applies. Background input has its own capability checks; application selection does not imply that background input is available.

Windows controls that expose UIA semantic scrolling show Scroll content in their observed actions. Semantic scrolling targets that control without activating its window: each axis accepts 0 (none), ±1 (small), or ±2 (large), with positive values moving right/down. At least one axis must be nonzero. Unsupported axes are rejected; there is no mouse-wheel fallback. Semantic and background scrolling require separate tool approvals; background scrolling retains its pixel units. Inspect the result after execution. macOS controls without semantic scroll support do not advertise this action.

Native UI requests have a bounded wait. Batches stop at the first error and distinguish definitely not started, partially dispatched, and unknown outcomes. Receipts count completed native dispatches; this does not verify application state. The collapsed tool card shows whether execution never started, earlier steps were dispatched, or the outcome is unknown. Requests that expire before starting are removed from the queue and reported as definitely not started. A timeout after execution starts does not prove cancellation or absence of effects: inspect the current UI and run result before choosing another operation, and do not replay the original operation automatically. New native UI requests are temporarily rejected while the original call is still running. Cancellation, an expired writer lease, or a local policy change prevents further UI mutations that have not yet been dispatched.

For ordinary desktop UI actions (invoke, select, focus, toggle, and set value), success confirms completion of the native Accessibility/UIA API call only. The host does not compare UI trees or read back attributes to judge the intended effect. The AI must inspect the UI separately after an action, decide its next step from that observation, and obtain the required authorization. Unknown execution outcomes such as timeouts or disconnections must never be blindly retried.

UI tools return model receipts containing object IDs and kinds; snapshot metadata and reference expiry remain on the server. Null fields and empty action lists are omitted. Controller observation panels and device wire payloads keep their full structure. For truncated results, the agent should increase the bounded depth/node budget or inspect an exact window. Exhausted or naturally expired approved read permissions can be requested again, with a new owner decision; denied or revoked authority is not restored automatically.

UI inspection supports three `scope` values: `content` (default) reads ordinary UI, `menus` reads only menus for a follow-up search, and `all` reads both. For the macOS application menu bar, use an application root or the default foreground application; a window root only reads menus within that window. Scope selection does not replace read authorization or action confirmation.

Application, UI, process and service searches use top-level `queries` (up to 16 terms, each at most 128 UTF-8 bytes): case-insensitive substring matching with OR semantics, no regex or spelling correction. Services match names and display names before truncation; unmatched searches return an empty list. The old UI `query` object, exact name/native-ID/role selectors and service `name` are removed. Known controls can use top-level `element_id` or `root_id` with `element_only=true`. Unfiltered listings require explicit `allow_unfiltered=true`.

Both screenshot modes remain available: `read_current_screen` without `window_id` captures one whole display. `inspect_desktop_session` lists current display identifiers, names, dimensions and positions. Use the only display automatically without asking the user to select it; with multiple displays the AI first chooses a target, then requests screenshot permission and executes with the same `display` argument. Omitting `display` at execution only works when exactly one screen is attached. Multiple screens require an explicit choice; saved remote-desktop settings are not used as a fallback. A disconnected target fails instead of switching screens. Passing a window ID from `owner_selectable_windows` as `window_id` uses independent window capture on Windows/macOS, including when another window covers it, without activating it or requiring a selected display. Window and display targets cannot be combined. An invalid window fails explicitly and never falls back to full-display capture. Minimized windows without a fresh frame fail explicitly; restoring them still requires action authorization. Window selection never bypasses capture permission. When an image becomes text-only history, the system validates the original receipt and derives a new content binding with the same sensitivity, model authorization boundaries, and source lineage, so the next turn does not fail on stale size or digest metadata.

Model history auditing processes complete records within the content byte budget, without failing solely at 64 messages or 256 response sources. Every record still has its digest and model destination checked; source metadata has a separate byte limit. Capacity, integrity, and permission failures are reported separately. Loading tools preserves the current loaded set by default; the agent can explicitly replace it when count or description budgets require it. Loading does not grant permission. `describe_tools` merges the current definitions by default; use `replace: true` to replace them when the existing description-byte budget is exceeded. Failed loads preserve the set, and goal continuations for the same user input retain loaded definitions.

Desktop UI action permission batches include desktop session and UI reads on the current device by default, excluding screenshots, so the agent can check the result afterward. Included reads use the action request duration and allow up to 16 calls each. They are separately displayed and selected by default; the owner may shorten, narrow, or deny them. Existing narrower read requests are preserved. Native UI actions require an approved application scope and action set, bounded by expiry and remaining uses; exact target/action approval is no longer supported. Reads and actions can be revoked separately; every call still checks conversation authority, application ownership, and local capability.

Each model request provides tools covered by current conversation grants and refreshes their remaining uses and expiry. Approval makes the tool available without another load; exhausted, expired or revoked grants remove it unless another valid grant still covers it. Initially and right after committing a compaction checkpoint, requests only proactively include core lightweight read-only tools, tools matching active attached context objects, authorized tools, and recently used tools; other capabilities—as well as `read_conversation_attachment` (exposed only when the session has actual attachments or attachment references)—stay in the capability index and can be loaded on demand with `describe_tools`, while compaction keeps loaded tools and clears stale proactively advertised definitions to save prompt space. There is no fixed eight-tool slot limit; only definition byte budgets trim optional tools. Task status, history and background task management retain their independent entries. Loading details grants no permission, executes nothing and never removes historical results or screenshots.

## Conversation screenshots and context

AI Agent screenshots are stored as separate conversation attachments. Reloading, reconnecting, and context compression do not delete them. The conversation lets you view full images, load more images, or delete an individual image. The stored image is the reviewed screenshot supplied to the model for that tool call; a new capture never substitutes for a historical image. Pixels discarded by earlier versions cannot be recovered.

Images enter model context only when needed. Text history retains the original tool-call reference; compression does not clean up attachments. The agent can use `read_conversation_attachment` to retrieve an image using the `attachment_id` in its historical result. Retrieval checks the current model destination and applies image safety review again. After a model change, this conversation's images remain readable by the new model; historical images neither restore expired UI references nor count as fresh screen observations.

OSS / Tauri stores image files in `agent-attachments/` under the local data directory, with metadata in SQLite. Manager stores metadata and binary images in shared PostgreSQL tables, accessible across instances. Conversation JSON contains no image pixels. Images retain the model input limit of 400,000 bytes each; a conversation has a 100 MiB attachment quota. Images, JSON and text share this quota; space is reclaimed from the least recently accessed attachments, retaining tombstones.

Attachments follow the conversation lifetime. Deleting an image or its conversation immediately prevents subsequent image reads; background cleanup removes files or binary data. Individual deletion tombstones remain until the conversation is deleted so replay cannot restore deleted images. Compression and permission expiry do not delete attachments. Existing conversation retention settings still apply.

To reduce context use, the agent should prefer known element references or fuzzy `queries` across native identifiers, roles and names after its initial UI read. The server sets each approval scope from the call. Inactive grants are grouped by tool and state, while active exact action arguments remain available for verification. Permission expiry does not prematurely trim historical tool results.


When AI requests a conversation timer, the server creates and enables it within the current turn and returns the result to AI. No approval is needed, and the timer grants no tool permission. When AI proposes an independent task, the turn ends and an inline card in the conversation shows the task and execution time with Approve and enable / Reject actions. With AI approval enabled, the reviewer can decide first; otherwise you decide. Once decided, the server gives the result to AI, which continues the original requirement. No model call runs while waiting, and separate requests wait in the queue. Stop withdraws the proposal. Rejection deletes the proposal. Pending proposals also appear in Scheduled tasks with a **Review task** action. No chat confirmation is needed. An enabled conversation timer survives ordinary follow-up chat, including “confirmed”; only an explicit pause or cancellation stops scheduling. When due, it waits for the conversation to become idle and executes the approved task text in the latest conversation context. Dispatch pins the current input revision, so new input during execution still fences the older turn. Permissions are rechecked without extending expiry or scope.

Relative requests such as “in five minutes” count from when the timer is enabled. The server stores an absolute UTC instant, displayed in the selected timezone. The receipt is preserved in the original conversation without creating new user input or granting tool permissions.

The agent can query current-conversation tasks with `list_scheduled_tasks`, including server state, creation source, execution time and cancellation eligibility. It can cancel AI-created tasks with `cancel_scheduled_task` without another permission request or approval dialog. Manually created tasks are read-only to AI and must be cancelled by the user in task management; requesting permission cannot bypass this boundary. Origin is recorded by the server at creation; approving an AI proposal does not make it manual. Cancellation stops future scheduling and requests cancellation of any started occurrence, without undoing external effects. During a scheduled run, the agent can only view and end the task the run belongs to; ending it lets the current run finish, and no further runs start.

After a service restart or interrupted execution, an expired execution lease no longer keeps the conversation marked as running. Refreshing the server snapshot clears a pending stop and allows a new conversation while retaining history. Background commands retain their independent lifecycle and are not cancelled by this recovery.

You can create or switch conversations while another runs in the background. The conversation list shows a spinner for active conversations and sorts running conversations first, then by most recent activity within each group. Deletion requires confirmation, with an additional warning for a running conversation. It removes history and images, stops further AI processing and cancels associated conversation timers. Background commands receive best-effort cancellation; stopping is not guaranteed and completed actions are not undone.

The composer stays at the bottom of the agent page or remote desktop agent panel. Messages scroll independently and follow new content by default. Scrolling up pauses following; use “Jump to latest message” or scroll to the bottom to resume. Switching conversations opens the latest messages.

“Scheduled tasks” to the right of session directories opens timers for the current conversation, including completed tasks. Only pending approval cards and the creation cards of recurring continuations remain in the conversation area. Tap the context usage ring for details; composer buttons and the conversation list, resume timer, and new conversation header buttons hide their labels when space is limited.

On macOS, semantic UI actions relocate and validate the original process and element after approval. Human clicks, key presses, drags and scrolling preempt execution, while simply moving the pointer does not. Approval clicks do not erase semantic target identities. Coordinate snapshots and worker restarts retain their invalidation rules. When a native action fails or its effects are uncertain, the agent receives its error and inspects the current application state. Other authorized writes remain available and no owner acknowledgement or record closure is required. Keep the original receipt and avoid blind duplicate execution.

Unresolved operation cards show the operation category, receipt uncertainty, and checking steps. Request and execution identifiers remain in collapsed troubleshooting details. The card states when no specific error reason is available.

Failed or unresolved actions show the original request reason associated with the grant actually reserved for that execution. The link uses server work and grant-use records, never timing or approximate input matching. A reason explains the intended operation, not its error cause, and grants no new authority.

### Stable UI element identities

Each UI element's `element_id` equals its `object_ref.token` and identifies one native element within the controlled worker. Repeated reads, different searches, text/value updates, and grant expiry or renewal do not allocate a new ID. macOS compares retained AXUIElement objects; Windows uses process-lifetime RuntimeIds and retained UIA elements. Tree positions, labels, and coordinates are not element identity. Destroyed/recreated elements and restarted applications receive new identities; worker or desktop-session replacement invalidates the old IDs.

Desktop references follow native object lifetimes, with no fixed expiry. Re-reading an unchanged application or control preserves its ID and reuses its stored mapping. Objects destroyed or recreated, applications restarted, and worker/session replacement invalidate references; current native ownership and authorization are still checked before execution. Permission duration and uses follow the owner’s approval and are never shortened by a reference deadline. The bounded store reclaims invalid UI mappings when needed and rejects new allocations if capacity remains exhausted, preserving existing live IDs.

### Conversation grants and native value types

Grants apply to the current conversation and approved scope. Ordinary follow-up messages such as “continue” do not themselves invalidate grants. New user input starts a new tool-detail focus; continuations within the same input retain the loaded set. Expiry, usage limits, revocation and exact action inputs still apply. When permission is missing, the agent calls the tool directly and waits for the approval card instead of asking for another confirmation in chat; calls of one step whose inputs are already known appear together as one approval group.

On macOS, `set_value` preserves the native value type: text uses strings, numbers require finite decimals, and dates accept RFC3339 with an explicit offset, `YYYY-MM-DD` (preserving local time), or `HH:MM[:SS]` (preserving the local date). Reads expose dates with their time zone offset. Invalid formats and unsupported types return actionable errors before any write.

### Application-scoped permission and control search

When the agent runs native UI actions, the approval card grants an application scope in the current conversation for the observed application and the kinds of action in that call. The card shows the application name obtained from device observations and the permitted click, select, focus, toggle or fill actions. Owners can narrow actions, duration and uses. Every operation still checks conversation authority, the control’s actual application and process identity. Other applications, raw mouse/keyboard input and screenshots are outside this action permission; desktop reads appear as separate review items. Application restart requires fresh observation and approval; reference age does not shorten permission. Native UI actions exclusively use application-scoped approval.

Ordinary messages, permission continuations and conversation schedule resumes restore tools from effective database grants. A new message does not discard existing permission. A call with invalid arguments creates no approval card; the agent receives a tool error it can correct.


The agent calls the tool it needs directly. When no current approval covers that exact call, it waits for an approval card instead of running, and separate requests you send meanwhile are queued. Once approved, the server runs that same call and the agent continues with its result; the agent does not call it again. If the card is refused, expires or the request is stopped, the call is recorded as not executed. Changed arguments need a new approval. Loading tool details does not create an approval card.

When the agent makes several calls in one step, the cards for every call whose details are already known appear together as a group, labeled in the order the calls run. A call that depends on the result of an earlier call asks for approval later, when the agent reaches it. The agent continues only after every card in the group is decided. It then runs the approved calls in order. Refusing a card skips only that call; the other calls of the step still run.

Only calls on the same device form a group, and a group has a size limit; calls that do not fit ask for approval when the agent reaches them. A single request shows as a normal card, and cards in a scheduled run appear one at a time without a group. The group header shows “N approvals for this step” and “n of N decided”, and each card is labeled “Step i of N”.

The bar at the bottom of the group holds **Approve all** and **Deny all**, with a note on when the approvals take effect:

- **Approve all** sends, card by card, what each card's own approve button sends with its default selection; items a card cannot approve are denied. Interactive terminal commands and cards under AI approval are left for their own decision; the header then shows “Interactive commands still to approve on their own card: n”.
- **Deny all** denies every card you can decide, interactive commands included.
- Both decide the cards one at a time and stop at the first decision that is not accepted. The decisions already made stay, and the group shows where it stopped.

Approvals in a group take effect, and their time limits start, only when every card in the group is decided. Until then an approved card shows that it is waiting for the rest of the step. If you send a new message or stop the agent before the group is decided, its approvals grant nothing.

The server sets the scope of each card from the call. Commands, sends, file changes and other actions with side effects are approved once for their exact arguments. Read-only device tools are approved for reuse: the maximum use count for ordinary reads and three uses for screen capture. An app operation is approved for the observed application and the kinds of action in that call (for example, invoke and set value), with a use count from the **App operation approval uses** setting (default 8). Cards last 300 seconds by default. The owner can narrow any card, and the agent cannot request a wider scope.

A card bound to exact content, such as a command, explains the binding in one sentence, “This approval covers exactly what is shown above; any change needs a new approval.”, instead of listing binding fingerprints (`<kind>:sha256:…`) in its scope; the raw values are in the collapsed **Technical details**.

When automatic approval has granted an application scope, plain button presses (`invoke` only) in that application run under the scope without another AI review. This reduces false denials, but a mistaken press inside the approved application is not stopped by a per-batch review. Other UI actions and background input are still reviewed per batch. After a tool is denied twice for one request, the agent stops submitting it for review and asks you how to proceed or uses a different method; your next message resets the count. On a denial, including an AI review of a permission request, the agent receives the denial category, its suggested next step and the reviewer's reason. When the material the review relied on can no longer be traced to its source, for example because it was deleted or rewritten, the agent receives only the category and next step; the reason stays in the AI approval record.


Desktop UI tools expose IDs to the model: reads take optional `root_id`, semantic actions take `application_id`, `element_id` and `action`, and window screenshots take `window_id` (omitting it captures a whole display, with automatic selection only when exactly one is attached). The model supplies neither snapshot IDs nor reference expiry. The server resolves full references from observations in the current conversation and continues to validate native lifetime, object kind, application ownership and authorization. A partial read never replaces references for other controls. Invalidated references explicitly require another read; unknown IDs neither trigger unfiltered searches nor request new permission automatically. Historical observations remain intact, and native object lifetime and permission validity are checked separately. Windows fallback input also uses `application_id` while retaining exact-input approval.

Tool calls appear in conversation order as collapsed records. Expand a record to inspect the tool name, input, and returned output (including errors). Live records update when results arrive, and saved records remain available when reopening the conversation or loading earlier messages. A saved result without a durable call-success marker is labeled "Result received" rather than implying an unverified operation or confirmed success. Explicit errors, missing results, and action outcomes that are genuinely unknown remain distinct. Only data retained by the server can be displayed.

A completed UI action batch means its steps were dispatched; the application state remains unverified until separately observed. An exact-send result separates a validated receipt (`receipt_status=verified`) from the business effect (`business_effect=sent`, `not_sent`, or `unknown`). Only `sent` confirms that sending was observed. A definitely-not-sent receipt is shown as a returned result rather than a successful send; an unknown outcome must not be blindly retried.

On Web and Tauri, pages open to the same conversation sync saved messages, approval records, and tool results. When the model provides reasoning, it appears before the corresponding tool call. Expand a tool card to see its inputs. Outputs appear after the tool returns a result. When a call requires approval, you can inspect the inputs before following the approval prompt.

On Web and Tauri, adjacent reasoning and tool calls appear in order in a **Work process** group. Open the group to expand individual reasoning sections and tool details. A group at the end of the conversation opens by default and collapses by default when a reply arrives. Groups with screenshots open by default, including when screenshots arrive later. If you open or close a group yourself, the page keeps your choice. Agent prose always stays visible, including text sent with a tool call; prose and user messages separate groups. A single activity appears on its own.

On Android and iOS, two or more thinking sections or tool calls between two non-empty agent replies form a **Work process** group, collapsed by default.

The **Work process** heading shows the total number of thinking sections and tool calls. If any tool calls fail, the heading also shows how many failed, for example **Work process · 8 items · 2 failed**.

For new screenshots, **Observation recorded** shows when the server received that screenshot result, in the browser's local time zone. It does not establish the source's exact render time or current freshness. Historical screenshots without a valid timestamp show **Time not recorded**; refreshing does not fill in a time. Device-reported frame status and receipt age appear separately.

Device capability readiness reports remain valid for 60 seconds and refresh every 25 seconds. Diagnostic logs identify delayed/slow collection, reporting channel closure, invalid or expired reports, and missing fresh readiness at execution, without recording UI contents or tool payloads.

UI search guidance combines localized labels with English names, native identifiers and control types (at most 16 alternatives per batch), including date/time/input on a Chinese UI. A search miss does not establish that a feature is unsupported. When an entry button supports activation and the application grant permits it, the agent should open it and inspect the resulting controls itself. It must verify the actual edited control and outcome, rather than treating a quick-entry field or existing event as proof of completion. Desktop references follow native object lifetimes; grant duration and uses are checked separately. Each model request includes current UTC time; device-local dates and timezones still require current device/application evidence or explicit user instructions, never inference from language or the server timezone.

### macOS background mouse and keyboard (experimental)

Prefer semantic UI actions. When semantic UI cannot express the operation or observations and results show it is impractical or unreliable, combine background input with a current screenshot of the target application window. Obtain that screenshot with `read_current_screen` and `window_id`, refreshing it when needed. Do not default to background input when a suitable semantic UI action can accomplish the task.

`send_background_input` supports click, double click, scroll, Unicode text input or named key with modifiers to an observed application window. It accepts application/window IDs. Click/double-click accept either a control ID or original window screenshot pixel coordinates; scroll requires screenshot pixel coordinates (top-left origin; x < image width, y < image height). The server resolves PID, geometry and reference metadata. Mouse clicks currently use the primary button; dragging is not supported.

The permission card approves an application and action scope in the current conversation, with editable duration, use count and actions. Approved operations reuse that grant and include desktop/UI observation; screenshots require separate permission. Background input and semantic UI actions use separate tool grants. Existing device application access rules still apply.

Delivery does not activate the application, move the real cursor or fall back to foreground input. Keyboard input requires the requested window to be the application's keyboard input window. Minimized or ambiguous windows are rejected. Coordinate input needs a window screenshot and must refresh it after a resize; control-based input uses current control bounds. Human input in other foreground applications does not preempt background delivery. Stopping the conversation cancels subsequent events, but cannot retract events already sent.

A receipt confirms event dispatch, not application state. The AI should read the UI or screenshot afterward. Failures explain the cause and, after partial dispatch, the number of events sent; they do not require an owner outcome acknowledgement or block subsequent authorized actions. Mouse delivery probes a private macOS API at runtime; unavailable mouse support does not disable keyboard input. TextEdit was tested on macOS 15.6.1. Background Command+A did not work in that environment; other applications and OS versions may behave differently.

### Batch UI and background input (trial)

The AI currently sees only `execute_ui_actions` (semantic UI) and `send_background_input` (background mouse/keyboard). Single-action entry points are hidden. Use `steps` with 1–20 entries, even for one action. Each batch targets one application; background batches also bind one window. The two action families are not mixed in a batch.

Existing application approval must cover every action kind. One batch consumes one grant use. A sealed batch holds one writer lease, executes sequentially and stops at the first error, without rollback or automatic retries. Existing 30-second dispatch deadlines and authorization/cancellation constraints still apply.

There is no fixed inter-step delay beyond native input event timing. Split asynchronous dependencies such as opening windows or changing layouts into separate batches with a UI/window screenshot read between them. Prefer semantic UI; use background input with a window screenshot only when semantic actions are impractical.

Success returns the completed count. An execution failure returns only the failing step number, its error and whether that step may have taken effect. Earlier steps completed native dispatch; later steps did not run. Whole-batch preflight failure explicitly reports that no steps ran. Original arguments remain in the folded tool record. Native dispatch does not verify the intended application state: the AI must read back. Errors need no user acknowledgement and do not block new authorized calls.

For macOS application tasks, first search running applications by localized and English names, then inspect controls using the returned application ID. If a complete application search finds no match, launch the app through an authorized mechanism and query again; do not repeatedly increase control search depth or equate a non-running app with an uninstalled app. An observed foreground reference already identifying the target app can be used directly. Application discovery still requires search conditions; request an unfiltered list explicitly only when necessary.

Application entries expose `application_state`: `foreground`, `background`, or `hidden` (which takes precedence). The field is omitted when unavailable. Application entries omit `matched_queries`; control searches retain match indices. This state does not indicate window minimization, occlusion, or visibility across desktop spaces.

Collapsed tool records show status icons: a green check for success, a cross for failure, and a spinner while running. A stopped conversation with no tool result shows a neutral unknown icon rather than an assumed outcome. Icons include accessible labels and hover descriptions.

Screenshot safety checks on macOS scan reachable Accessibility children independently of model UI response limits. The scan reads control subroles and child relationships without collecting text or adding a UI tree to model context. Protected controls block capture; an unreadable tree or a 10-second scan timeout reports an incomplete safety check instead of claiming a protected control was found.

For a macOS application screenshot, the agent first searches the running application catalog, then queries the returned application ID with `queries=["窗口", "window"]` to discover windows, and passes the returned window ID to the screenshot tool. Application catalogs do not query windows: model results omit empty window lists and explicitly explain the next lookup.

Failed macOS screenshot safety scans log a scan ID, PID, scan scope, node position, role/subrole, AX status and timing. Failure-only probes report whether the attribute is advertised and the child-count API result. Logs exclude control titles, values and calendar text; diagnostic probes do not bypass protection or retry capture.

Window screenshots check the selected application and window rather than the unrelated foreground application. Full-display screenshots retain foreground checks. An `AXChildren` error `-25200` on the host application menu bar or a native window title-bar button is logged and that branch is skipped; other controls remain scanned and other read failures still block capture.

Exact window screenshot approvals bind the observed window ID consistently before and after server reference resolution. Server-added reference metadata does not invalidate approval; another window, a different display selector, or full-display capture does not match that exact approval. Native object validity and current authorization remain checked at execution.

macOS screenshot scanning checks sensitive input controls rather than requiring optional subroles on ordinary groups or buttons. Hidden subtrees, minimized windows, and sensitive inputs with zero visible area or outside window/scroll clipping are ignored. Partially visible inputs remain checked, and missing visibility metadata does not imply invisibility. Background-window capture does not treat coverage by another application as hidden content.

After receiving a screenshot, the agent may perform authorized targeting in the next model step without taking another screenshot. Screenshot and targeting in the same agent batch remain blocked, and these rejections count toward the repeat limit. Window geometry remains available from stored screenshot receipts even after the image placeholder is appended.

UI search results include `location.status`. On macOS, controls with available geometry include visible `bounds` (`x`, `y`, `width`, `height`, in original window screenshot pixels, top-left origin) and their owning `window` reference. The coordinates use the same window space as background input. Hidden, outside-visible-area and unavailable locations are explicit; other adapters currently report unavailable. Match names, roles and location together. If a scroll area is ambiguous, use a current application screenshot to choose the intended region. After input, read back before claiming success; unchanged content calls for reconsidering the target, not repeatedly increasing scroll distance.

Screenshots appear inline immediately after their associated tool record and before the subsequent agent reply. Earlier images whose messages are not loaded or have been compacted appear at the start of the transcript; loading earlier messages restores their inline placement. Image viewing, deletion and pagination remain available.

Background scrolling uses `horizontal_pixels` and `vertical_pixels`: these are pixel distances, not wheel ticks or lines. For example, `vertical_pixels: -300` scrolls down 300 pixels, while `-6` moves only six pixels. Message input remains in the composer until the server confirms acceptance. After 15 seconds without confirmation, use “Check and retry”; it checks stored messages first and resends the original message ID if still unconfirmed. Sending, acceptance and timeout diagnostics log identifiers only, never message text.

Background scroll requires an explicit `position: {x,y}` in the current original window screenshot; `element_id` is rejected for scroll (click/double-click still support it). Choose a point inside the intended content, avoiding sidebars, toolbars and dividers. A successful batch optionally includes `last_scroll` with the last dispatched pixel position and distances, without returning successful step history. This receipt does not verify content movement. Read UI or a screenshot afterward; unchanged content requires reconsidering the target before increasing distance, and repeated failure must be reported accurately.

Execution receipts omit the constant `application_state_verified` field. `status` describes native dispatch only; the agent checks the intended outcome by reading UI or screenshots.

Desktop session/UI capability selections follow the desktop incarnation, independently of the readiness heartbeat deadline; reads still check current readiness and authorization. These selections travel as capability IDs, never as file/window attachment IDs. Expired explicit object selections require reselection or explicit removal. An intake rejection keeps the input and error visible across history refreshes and allows a corrected new send. Only an unconfirmed send reuses its original message ID and payload; its history lookup has a ten-second timeout.

AI tool inputs omit fixed schema_version fields, including nested communication drafts and browser references. The server supplies the declared protocol version on both permission and execution paths; exact command contents, shell, timeout and approval matching remain enforced. Load the target tool definition before calling it. Malformed exact inputs report the field path and constraint, required fields and a structural example; correct the format without requesting the user to invent it. `browser_upload_file` accepts an authorized `file` handle (session artifact or approved directory file, up to 16 MiB).

Manual semantic UI previews under observation and troubleshooting, including delayed previews, application listing and application selection, explicitly request bounded enumeration without requiring user-entered search terms. AI tools still require search conditions or an explicit opt-in to unfiltered results.

Under observation and troubleshooting, Desktop status shows the operating system and foreground application. Semantic UI previews list application or control names, types, values and supported actions, with a notice for truncated results. Raw results for both previews are available in collapsed Technical details. Viewing results does not authorize actions.

AI inspects controls before choosing background clicks and prefers supported semantic actions. Self-only UI reads cannot be combined with search queries; invalid calls return corrected examples. Truncated searches prompt a deeper or narrower read rather than a claim of unsupported UI. Batch receipts confirm dispatch; AI checks the actual result and continues corrections within approved scope.

Text updates and deletions still check authorization, target identity and the complete content version before execution, and save a backup first; backup failure prevents the mutation. A successful filesystem commit is not followed by a file readback. Later external writes or reference-registration failures do not reclassify the completed action as failed. Query the file again if a later operation needs a missing reference; do not repeat the successful update.

The device records a text creation before publishing the file. If backup capacity is insufficient, the file is not created. A verified creation receipt contains both the file and its backup record. If publication is uncertain, check the file on the device before deciding what to do next. The private backup store also keeps the content replaced by updates, deletions and restores. The File backups entry in a file operation record exports that operation's recovery package; on the Web device session page, **View changes** also opens the record's details (subagent receipts included). Device backup management lists records the current user may access. Receipts in a personal multi-device conversation do not offer **View changes**; open the device's session page or backup management instead.

#### Backup record details {#file-backup-record-details}

Each record in the backup list shows its source (command snapshot, text creation, text edit, text deletion or restore), the command or file name and when it was made; remote management also shows the conversation title. **View changes** expands the record's files, grouped by snapshot folder, with the folder's path on the device and each file's relative path:

- Completed text operations and command snapshots show whether each file was added, modified or deleted, and whether it is protected. For a protected text file, **Show diff** shows the line-by-line difference between the previous and the new version; a change of line endings (LF and CRLF) or of the final newline also shows as a difference, with the line ending marked. When the changed part exceeds 64 KiB or 2,048 lines on either side, or the diff is too large, only "The diff is too large to show here" appears, and the previous version can be exported.
- A restore receipt lists every selected file and its outcome. Only confirmed changes with a backup can be restored again. If all files were skipped, there is no new change to undo.
- Operations whose outcome is unknown, unfinished or aborted can only export the previous version. While an operation is still running, its files cannot be listed; refresh later.
- A file whose previous version is saved can be exported on its own (**Export previous version**). Added files have no previous version. Binary files, files over 16 MiB and files recorded only by digest because capacity ran out have no diff.
- Command snapshots with an unknown outcome, text operations and restores show no folder paths; folder paths may also be left out when a record has so many files that it nears the storage limit.

Files and diffs are returned only to the device owner, and the device must be online. Once the conversation is deleted, or the record is discarded, expired or cleaned up, they are no longer returned; open details close and the list refreshes. Managed secrets are handled differently in the three kinds of content:

| Content | Managed secrets |
|---|---|
| Command | Saved from the plan before execution, with managed secrets shown as `<secret:REF>`; literals written into the command appear as written. At most 1 KiB is kept, and it is deleted when the record is cleaned up |
| File diff | The file text on the device; if a command wrote a managed secret's real value into a file in a snapshot folder, the diff shows that value |
| Folder path | The original path on the device |

On the controlled computer, the settings page opened on localhost shows all backups of the system user running the device service, including records from before the central credential changed, with the same files and diffs; it shows no conversation titles. It opens only when the browser making the request runs as that same system user; other system users see a no-access message. When the device runs as a Windows system service, each system user sees only their own backups, while retention and capacity apply to the whole device. On Linux and macOS, the local page is unavailable when the device runs as a system service. Some macOS browsers may fail the identity check; use another browser or remote backup management.

The list shows the number of loaded backup records and indicates when more pages are available. This is not a device-wide total; access scope and pagination still apply.

Only the device owner may manage backups, and the device must be online. Retention, capacity and usage apply to the whole device. Retention defaults to 7 days and capacity to 512 MiB. Insufficient capacity blocks new file changes without silently deleting unexpired backups. Shortening retention requires confirmation and recalculates expiry from each backup’s original creation time. Dates use the viewer’s time zone. Text creation and recovery also produce backup records. Undoing a restore covers only files confirmed changed by that restore.

Identical content is stored only once, and successive versions of the same file are stored as compressed differences, so repeated small edits to a large file use little space. A backup record's size shows the bytes newly stored for that record. Records can share stored content, so discarding a record may free less space than its size suggests.

[Command snapshots](#command-file-changes) use the same recovery store, capacity and retention as text backups. The first snapshot of a folder stores all of its protected text files; later snapshots reuse files that have not changed, and identical content is stored once. Snapshots read files with the permissions of the account that runs commands and keep the copies in the device owner's private recovery store.

Conversation deletion also warns about removing its backups. Cleanup remains queued and retries while the device is offline or cleanup is incomplete; backup management shows its progress. Screenshots and file backups are managed separately. A recovery package contains the original text and saved metadata; exporting it does not overwrite the current file.

Each recovery package has two fixed filenames: `before.txt` contains the previous UTF-8 text and `metadata.json` contains descriptive metadata. Exporting a package does not change the current file; to put a file back in place, ask the agent to restore it.

Recovery packages can be exported for files of up to 16 MiB. The download is streamed in parts; if the backup changes during the download, for example because retention is changed, or the conversation is deleted, the download stops incomplete. Export it again.

| Information | Saved and exported scope |
|---|---|
| Original text | Complete text before this operation, up to 16 MiB |
| Original path and filename | Manifest data only; never used to choose extraction destinations |
| Mode, user/group IDs and ACL | Numeric values and ACL text; export does not apply them to the current file or extracted files |
| Creation, access and modification times | Observed seconds and nanoseconds before the operation; extraction does not promise to restore these times |
| Extended attributes and resource fork | Binary values encoded as hexadecimal in the manifest, included in metadata capacity accounting; not exported as extra executable files |

Serialized metadata is limited to 256 KiB. Failure to read or save required metadata, or exceeding size or capacity limits, blocks the file change. The exported text copy does not recreate the original inode, permissions or all filesystem behavior.


Backups with an unknown operation result remain exportable and count toward capacity; ordinary expiry does not delete them. Choose Discard backup in the Web, iOS or Android backup list and confirm to remove that saved version. This does not change the current file or the recorded result. Unsettled operations cannot be discarded, and temporary files whose identity cannot be verified are retained with cleanup shown as pending.

Unexpected device time changes pause backup cleanup. Correct the device system time and refresh backup management. If cleanup remains paused, choose Confirm device time and verify the time reported in the dialog before resuming automatic cleanup. Expired backups may then be cleaned; original timestamps and operation results remain unchanged. Refresh before confirming if the displayed time is over a minute old or the device time changes again.

## Conversation attachments and model changes

The agent preserves completed tool calls and results. Ordinary tool history does not expire with time. Operation references and execution grants retain their own deadlines: a historical result is not a new action authorization. A conversation continues after changing the model, or the model service address, API key or wire protocol: history, device results, screenshots, attachments, subagent reports, queued messages, long-running goals and scheduled continuations all continue with the new configuration. After an address, API key or protocol change, the first answer does not continue the previous turn's reasoning. Incompatible images or insufficient context capacity produce an explicit error instead of silently removing history. Explicit context compression produces a summary.

Structured (JSON) results and text bodies over 16 KiB are stored as conversation attachments; smaller results are returned inline. The model receives references and reading instructions, without partial previews. JSON must remain valid and fit within 32 KiB; larger results fail explicitly and require supported source filters or ranges. Never repeat an already executed action merely to obtain a smaller result. Tool-output text attachments retain up to 400,000 bytes at a UTF-8 boundary, with original size and truncation metadata. Command stdout and stderr are separate text bodies; PTY output is combined. Text files uploaded by the owner in the main composer are stored as conversation attachments as well (up to 2 MiB each after conversion, 8 per message), can be opened from the message or managed (viewed, downloaded, deleted) in the attachments panel, and are deleted with the conversation.

Attachment buttons in the conversation header and beside tool results offer filtering, pagination, explicit viewing, downloading, deletion and batch deletion. Listing metadata does not read bodies. Viewing and downloading update last access. Images, JSON, tool text output and owner-uploaded files share the 100 MiB conversation quota. When space is needed, the least recently accessed attachments (including uploaded files) are evicted: the file entry under the message stays visible as evicted, and the agent is informed that the attachment is unavailable so you can upload it again if needed.

The model reads with `read_conversation_attachment`. Text supports line ranges and literal OR keyword searches with context lines. JSON supports sequential pages without keyword search. A line-range page returns the selected text as one block that fills the requested page size; a search page returns the matching lines with their line numbers. Page bodies are limited to 32 KiB and the model's remaining context budget. Once the model has used a page, it can keep a short receipt when it answers, reports a goal decision, or a child task finishes or asks for input. When context is tight, it first tries to release eligible pages before requesting a summary. Pages required for an active tool exchange stay available. An error, cancellation or approval wait leaves the current pages as they are. The agent can reread a page while the attachment is available and read budget remains. Only the latest image retains active pixels; historical images are read from attachments as needed.

### Troubleshooting incomplete responses

An output-token-limit error means the provider explicitly reported `length` or `max_tokens`. Check the output budget in model settings and gateway limits; the model's advertised maximum is not the request budget. Malformed responses or abnormal completion statuses are reported separately and their tool calls are never executed. Server model-call logs include the completion reason, actual request output limit and token usage. Missing reasons appear as `missing`, unknown values as `unrecognized`; response bodies and credentials are not logged.

Screen IDs returned by desktop inspection are opaque references. When selecting a display explicitly, copy its ID unchanged into the exact screenshot permission and execution; a single attached display may be selected automatically. Native OS display names are resolved on the device. A denied request is a refusal, not a delayed approval. A mismatched exact input must be corrected to the current approved arguments; stale window references require fresh inspection and authorization for the replacement target.

On Windows, a one-shot display screenshot retries the same authorized display once using GDI when DXGI reports a removed GPU device. Permission errors do not trigger this fallback; window capture and saved desktop-streaming settings are unaffected.

Screenshot safety uses a separate native accessibility scan rather than the bounded UI results sent to the model. On Windows, both display and window capture inspect protection and visibility metadata, including WebView descendants, without reading text or values. Visible password controls block capture; traversal or property failures report an incomplete safety check and remain blocked, rather than claiming protected content was detected.

## Launch diagnostics and service queries

Application receipts distinguish authorization, target resolution, environment preparation, helper startup and native application creation. They preserve the OS error domain, code and readable message when available. On Windows, ordinary launches that require elevation fail directly; administrator launches require an already usable elevated user token. The tool never requests UAC or uses SYSTEM. Native OS refusal is not an owner-approval denial. A disconnected submission or unconfirmed result remains unknown: inspect actual state before attempting another launch.

Failed commands retain captured, redacted output: separate stdout/stderr or combined PTY output. Receipts report whether execution started, a nullable exit code, signal information and stage-specific diagnostics. Missing exit evidence is never fabricated as exit zero. Nonzero exit, timeout, cancellation, output-read failure and process-tree cleanup failure remain distinct. Large output continues to use conversation attachments; attachment storage failure does not rerun the command.

`read_service_status` combines name keywords with platform-native filters: Windows `start_types` (such as `auto`, `manual`, `disabled`); Linux `unit_file_states` (such as `enabled`, `static`, `masked`) and `scope=system/user/all`; macOS `launch_policies` (such as `run_at_load`, `keep_alive`, `scheduled`). Values within an array are OR alternatives; names and type filters combine with AND. Omitting types selects all types. With no search conditions, explicitly set `allow_unfiltered=true`. Linux disabled does not prohibit starting a unit; macOS policies marked disk describe configuration, not verified effective runtime policy.

Pagination counts matching results, defaulting to 50 entries and allowing up to 200, with a 32 KiB JSON page limit. Continue with unchanged filters and `next_cursor`; normal empty pages never have a continuation cursor. `complete=false` and `errors` report incomplete queries or unavailable inspected metadata, not absence. Changed candidates or scope invalidate the cursor and require restarting the query. Pages are live observations, not an atomic snapshot. Queries never change service configuration.

## Output token settings

Ordinary input and its subagents have no additional cumulative token ceiling; usage is still recorded. Planning uses the pinned model's runtime output limit. Call counts, deadlines, permissions and context size bounds still apply. Goals keep their explicit finite budget or disabled-token-budget setting; scheduled runs use their frozen finite contract. A source group's allowance is frozen at creation, while goals continue applying the current policy at their existing checkpoints.

Settings / Context management exposes summary maximum output tokens (default 16384). Settings / Terminal completion exposes completion maximum output tokens (default 512). Each call uses the smaller of its positive purpose limit and the model runtime limit. Edits affect subsequent bindings or new requests. Window mode retains the summary value without generating summaries. These settings live in config.toml and survive a runtime database rebuild.

If the model truncates a summary, the conversation reports that the context summary output was truncated. Original history is retained and no incomplete checkpoint is committed. Increase summary maximum output tokens in Context management and check the AI model runtime output limit before continuing; reasoning may also consume output tokens. Other compression failures keep the general compression error, and model calls are not automatically retried.

AI approval can use historical attachment references and text pages already read. References do not automatically expand the original attachment. Released pages provide only their read receipts, and historical evidence does not restore expired control references or grant new action permissions.

## Thinking replay, clearing and short references

Select an explicit reasoning contract in model settings. Standard OpenAI Chat Completions omits `reasoning_content`; DeepSeek retains complete thinking from retained turns, including final answers, and supports explicit low/high/max effort. Unknown compatible gateways use conservative replay, without model-name inference. Anthropic Messages retains original signed thinking, redacted-thinking, text and tool blocks unchanged.

Anthropic native thinking clearing is optional and disabled by default. Keep a positive number of recent thinking turns or all thinking. Requests send `clear_thinking_20251015` through `context_management` with the beta header. Visual controls and advanced JSON edit the same options; cache settings and numeric budgets are preserved. Presets preserve your runtime output limit.

Enable prefix binding only when required by the provider. Actual system, tools and message prefixes are checked. Invalid completed thinking is omitted only in the sending view; original history stays intact. A protected tool chain that requires a changed prefix stops explicitly. Dynamic tools and runtime prompts cannot guarantee this binding. Once whole-replacement checkpoint compaction runs, the model continues from the new non-authoritative summary, original request anchors and rebuilt runtime state without being blocked by an earlier thinking-chain prefix.

The context ring shows the local request byte budget, rather than a provider-window percentage. Details separately show the latest main-agent call's actual input tokens (including applicable cache reads/writes once), output reasoning tokens, wire bytes and native clearing receipt. Missing or untrusted counters remain unknown. Previous observations show their time/stale state and do not block new messages. Cleared tokens are never subtracted again from input usage or billing.

Desktop/UI and browser results use stable session-local IDs: s1 session, a1 application, w1 window, e1 element, o1 output, p1 page and b1 browser element. Models copy observed IDs. Complete native identity, snapshot, lifetime and browser origin remain checked by the server and worker. Unknown, wrong-kind or changed references reject actions and request a fresh observation. Main and child sessions have independent maps, removed with the session; IDs are never reused. Permission reuse, approval and attachment model views use the same aliases, while execution and audit keep full objects.

## Native mobile agent controls and approval

iOS and Android group main and child conversation actions under **+** beside the composer. Context, continuous work and automatic approval can appear together; narrow layouts and large text use icons with full accessibility labels. **+ → AI automatic approval** uses a native switch shared by the root conversation. Empty conversations initialize first, without a successful-model-test prerequisite. Failed changes reload server state and offer retry if that state cannot be read.

Web, iOS and Android show the cards of one step as a group with **Approve all** and **Deny all**. Ordinary permission, directory and goal requests show AI review progress. Interactive commands and requests requiring revalidation retain owner controls. Permission history shows each item's decision source, outcome and reason. Administrators can use **+ → AI approval details** to inspect their own actual input, returned readable reasoning and reply, parsed decision, recording state and timeline. Main entries include their own children; child entries show only that child. Missing, expired or cleaned recordings are stated explicitly, and administrators cannot inspect another user's records.

Context details separate the complete request budget and reserved costs, prepared request/context bytes, signed protocol adjustment, local estimation state and recent provider token observations. Missing observations remain unknown. The protocol adjustment is already included in prepared usage and is not added twice; the local history percentage is not a provider-window percentage.


## AI approval details

Global administrators can inspect **their own** Agent conversations at **+ → Permission history → Approval details**. The view shows the actual readable provider input, returned reasoning and answer, parsed decision and processing stages. **+ → AI automatic approval → View this conversation’s AI approval records** also includes failures before a model call and concrete-action reviews. Main conversations include their own subagents by default; a subagent opens its own records. Administrators cannot read other users’ individual approval results. Organization roles and device sharing do not grant access.

Model approval, committed grants and operation outcomes are separate facts. No execution ledger means no claim of execution success. Missing reasoning, interrupted output, disabled recording, storage failure, truncation, expiry and budget cleanup have distinct notices. Missing input is never reconstructed from the current conversation. Only provider-returned readable reasoning is displayed; signatures and encrypted blocks are excluded. Content loads in chunks and detail caches are cleared on close, account changes or authorization loss.

Recording failures do not change decisions, grants or execution, retry models or enlarge model context. An unexpected JSON reply to a streaming request can be inspected for diagnosis; it does not bypass the original stream and decision checks. API keys, headers, reasoning signatures, encrypted replay and image bodies are excluded.

Approval model settings include recording controls: enabled, 7 days, 256 MiB instance budget and 16 MiB per record by default. Global settings are written to `[approval_trace]` in the active `config.toml`; SQLite holds runtime records. Rebuilding runtime storage does not erase these settings. Desk-server-only installations use the actual approval center for details and statistics.

## Tool identities and references

Identifiers in tool records locate specific objects. Keep the returned value and read or select the object again when its reference expires. A reference grants no action permission; subsequent actions require current authorization.


### Automatic directory approval and tool results

With conversation AI approval enabled, `request_directory` proposals also go through the approval model. Main and child conversations share the root switch. Conversation directories show waiting for AI review, the decision source and reason. Administrators can inspect input, model responses and processing in their own conversation at **+ → Permission history → AI reviews**. A denial or reviewer fault ends that proposal and returns the reason to the executing agent. Manual directory selection remains owner consent; a scheduled run proposes directories like any conversation. **Approval confirms directory identity and authorizes read-only tree browsing, full-text search, and plain-text reading within that directory subtree without per-file approvals; file creation, edits, deletion, restore, and document mutations/exports still require separate authorization, and revoking the directory immediately blocks further subtree reads.**

Calls that create artifacts must include their business inputs: a text file needs `file_name` and `content_utf8`; an explicit empty string creates an empty file, while missing content is an error. A unique approved conversation directory needs no directory ID. Multiple unbound directories require a choice, which the server fixes before review. Workbook previews, formulas, report titles and message contents remain explicit business choices; hashes, object references and fixed metadata are supplied by the server. Complete missing prerequisites before requesting artifact permission.

File operations identify directories and files with conversation handles such as `d1` and `f1` (plain-text browsing, search, and reading can also pair an approved directory `d1` with `relative_path` directly without per-file grants). For a workbook, also specify the worksheet and cell or the merge choices. Excel cell inspection returns up to 32 KiB by default. Mutations, deletions, and document/spreadsheet actions remain separately authorized.

For full-display screenshots, `display` is optional: execution automatically selects the only currently attached display. Multiple displays require inspection and selection; saved remote-desktop settings are not a choice. The approval model still evaluates the owner task and capture risk.

Application UI previews use `ui_in_application` with observed target and application IDs. A preview never executes an action. If a file reference expires, list the approved directory again to locate the current file. Only a verified tool result can establish the file identity. Paginated text and text moved to an attachment are for reading. If a tool reports an invalid parameter, the agent can correct it and try again.

## Per-item automatic decisions and context capacity

Automatic review handles the same permission request as owner review. A batch may contain approvals, model denials and system blocks. It commits once after every item finishes, and only approved items receive grants. Each item shows its source, outcome and reason. Provider, connection, timeout, output, configuration and budget failures are distinct from model risk judgments and do not cancel other approved items. Stop, new input, delegation revocation and an already committed owner decision take precedence over late reviews.

Completed command receipts with verifiable content remain historical evidence after their execution references expire; this never authorizes repeating the command. Expired UI, file or attachment references remain invalid for current actions, and current-target errors are returned before a permission request is submitted. Unrelated old grant expiry or revocation does not invalidate a new request. Later approval-model configuration changes do not revoke completed grants; their own scope, lifetime, usage and revocation still apply.

Legal 16 KiB owner input stays complete. Auxiliary history is selected within the configured approval context capacity, with omission counts included in review input. Current instructions and exact operations are never truncated. Required input above capacity is rejected before submission with advice to split actions or raise approval context capacity. Model tests are diagnostic; complete configuration allows actual reviews without a mandatory passed probe.


### Compression and permission recovery

The history budget target after compression defaults to 50% and accepts 1–99. It is a local history byte-budget goal, not the provider token window. When compaction triggers, it builds a single-call whole-replacement checkpoint: if the raw input exceeds the compression budget or per-generation source cap, oldest complete message groups are dropped first while keeping the current required batch, and the omission boundary is recorded for on-demand recall. The meter distinguishes the latest prepared request bytes, protocol encoding adjustment and estimates for subsequently added content.

Compression rebuilds only the model working window. Original conversations, approval records and reference mappings remain intact. After compaction, the working window carries verbatim owner/subagent input anchors (up to half of the history budget: first input, authorization source, goal source, latest input, plus newest additional inputs that fit), one non-authoritative checkpoint summary (with summary/identifier quotas calibrated to window size and completed actions prefixed with `[requested]`, `[verified]`, or `[failed]`), post-checkpoint turns, and a per-step rebuilt working-state summary (task checklist, running background tasks, unknown-outcome warnings, available handles `dN`/`fN`/`cN`, off-context pending subagent/goal wake event `msgN` handles, mid-turn unconsumed tool result `msgN` handles, and compaction handoff); pending markers clear once the model receives or recalls the events and on stop, and unconsumed tool-result hints stop once a final assistant answer or a new visible user message follows. Committing a checkpoint also compacts the tool disclosure working set (preserving loaded tools while clearing stale proactively advertised entries) to keep prompt overhead small. Once a checkpoint is active, `load_conversation_history` is exposed with `around_message_id` and `before_message_id` (default page limit `12`, default retrieval episode `read_calls` `12` with `remaining_calls` surfaced in each page, strict registered `msgN` aliases bounded to checkpoint-covered history). By default it recalls user messages, assistant replies (skipping empty imageless tool-call shells) and standalone server/background events; setting `include_tool_results=true` also includes authorized same-gateway tool calls and bounded result summaries (with screenshot images stripped and protected data-read bodies replaced by a fixed placeholder pointing to current data or attachment tools), redacting all fields before per-item truncation and packing within the framed byte budget. Covered attachment pages settle into short receipts on commit while previously delivered handles remain reusable. Pending approval stays paused; recovery after approval uses current durable authorization with exact original arguments and objects, and late background completions, unknown outcomes and manual dispositions append new events without mutating covered history.


### Correcting malformed approval output

When the reviewer finishes normally but returns malformed JSON, the server explains the format error and resends the same frozen candidate. The default is **1 additional attempt**. The only output fields are `verdict`, `reason_code`, `reason`, and `evidence_event_ids`; malformed replies and reasoning are not replayed. A valid denial is final. Invalid evidence, truncation, timeouts, disconnections and unknown outcomes do not trigger format correction. Exhausting correction attempts produces a review fault.

Administrators configure **Settings → Approval AI → Approval AI runtime settings**. The active `config.toml` stores the policy in `[approval_runtime]`, for example `format_retry_count = 1`. Rebuilding SQLite preserves this configuration. The value counts additional attempts; 0 disables correction. Changes apply to new reviews. Correction does not extend the original deadlines, and each send must pass the existing authorization and budget checks.

Approval details group input, reasoning, raw answers, usage and stages by attempt, keeping each answer separate. Only actual readable provider reasoning is shown. Model metrics count each physical call; approval rates count the final result once per request. Each call reserves and records token usage independently. OSS has no prices or accounting. Missing usage is conservatively settled with durable per-call reconciliation links.

### Goal time limits and crash recovery

Cumulative active time and goal lifetime are unlimited by default and can be enabled independently on the goal budget page. Active time adds physical model, summary and review call durations; concurrent calls may contribute separately. Goal lifetime starts at creation and includes waiting and downtime. Disabling either limit preserves recorded usage and all other budgets, permissions and device-unavailability limits. A valid goal is no longer blocked after restart by an old delegation group’s two-hour deadline; each subagent retains its fixed deadline. A paused, blocked or user-waiting goal with no actual work shows Send in the composer; goal controls still allow resuming or cancelling it.
