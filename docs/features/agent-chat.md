# Conversations and messages

## Get started

A conversation opened from a device page is fixed to that device. Personal conversations let you select devices. For the same selected device, both entries use the same device tools, approvals, execution and receipts.

When you reopen the single-device agent on the web or in Tauri, including from a remote terminal, it tries to restore your last conversation. If that conversation was deleted and no messages are queued or awaiting confirmation, your next question starts a new conversation.

An observed window, file or approved directory can identify the device for an operation. Resources from different devices cannot be combined in one device operation. **Open terminal and approve** connects to the device on the approval card. Action previews display proposals without executing them.

Open **AI Agent → Multi-device conversation**. To compare devices, select them in **Devices** in the composer and send your question. For example, select two devices and ask for their OS versions. Each command approval shows the device and exact command, and its result returns to the original conversation. Changes to the selection apply to your next message.

Web and Tauri save the device selection to the current conversation. It is restored when you refresh or open the same conversation on another client. To investigate CPU or disk usage, the agent can read current system information and request a diagnostic command for process or directory details under the conversation's approval mode.

The background task panel shows the name of each task’s original device while it is connected, and for a command task the full command it was started with. After changing the chat’s device selection, you can still inspect its progress and receipt. Cancelling a supported task requests a stop for that original execution.

When a background task finishes, the agent continues the current request automatically. You can keep sending messages while a command runs; its result joins the conversation after the turn running at that time ends, and the agent continues under your latest message, as described in [Command results and automatic continuation](/features/agent-commands#command-result-continuation). **Settings → Advanced settings** (`/system/flags#automation_policy.auto_trigger_enabled`) can turn this off (it is on by default): background results are still added to the conversation, but the agent no longer continues on its own, so you send a message to carry on; a subagent reporting its task to the main agent is not affected.

The same page sets how many times one request continues automatically (100 by default, up to 500). Each automatic continuation uses the same per-turn reasoning-round and same-tool limits as an ordinary turn. At the limit, the conversation shows a notice: the background result is saved, and you can send "continue" to carry on. If the continuation after an approval fails the server's checks, the conversation also shows a notice instead of retrying; send a message to continue.

## Sending messages and inserting newlines

In the Web and desktop AI Agent, **Enter** sends a message and **Shift+Enter** inserts a new line by default. Open **Send shortcut** below the input to choose **Shift+Enter** or **Ctrl/⌘+Enter** to send instead; unmodified Enter then inserts a new line. This preference is saved in the current browser and shared by main conversations, child adjustments and the terminal AI Agent. It is not an account setting synchronized across devices.

Confirming an IME composition does not send a message, and shortcuts respect the same availability conditions as the send button.

On macOS, the hints and menu show **↩**, **⇧↩** and **⌘↩**. Windows and Linux show Enter, Shift+Enter and Ctrl+Enter. Labels follow the system running your browser or desktop client, independently of the remote device.

In a personal conversation, choose how to send your message while the main agent is busy. On narrow screens in the web app, tap the arrow next to the send button to check or change the mode. The paper plane queues your message and the lightning bolt applies it to the current task.

- **Queue message** is the default. Use it for a separate task, such as checking disk usage after the agent finishes reviewing logs.
- **Adjust now** changes the current request. For example, while the agent reviews logs, you can add “Only check the last hour.” You can also select **Adjust now** beside a queued message. If the agent starts or finishes using a tool as you tap, the adjustment can still take effect in the same turn. Once accepted, that message moves into the conversation. Other queued messages keep their order.

If approval comes through as you tap, the adjustment can still take effect when the agent resumes the same task. The message keeps the read scope it had when queued. Desktop access granted later does not automatically apply.

The agent considers adjustments in the order the server receives them. Messages received before the next model call are considered together. A later adjustment can change an answer already in progress. If the task has ended or changed, review the conversation before sending your saved draft.

If the connection drops or confirmation takes too long, the page automatically checks delivery. When the server confirms receipt, the composer clears the original draft and keeps any edits you made after sending. If no receipt is found, the draft stays in the composer.

If the server is unreachable, a spinner appears while the page retries the check. These checks never resend your message. Select **×** to stop checking and keep the draft. The original message may still arrive. Review the conversation and queue before sending again.

Adjustments affect only the main agent. Commands already sent and delegated subtasks can keep running. A tracked command can move to the background early. If the agent is waiting for its result, that wait ends. To stop a command, cancel it in the background task panel. The agent may need to confirm an earlier action’s outcome before proceeding. This option is unavailable for long-running goals, scheduled runs and workbenches.

## AI Agent conversations

The bottom conversation tabs in Web, iOS and Android appear only when subtasks exist. Without subtasks, no standalone Main conversation tab appears before, during or after approval.

The conversation header opens session history and a new conversation through **Conversations**. The **+** menu at the bottom left of the composer holds context selection, goal tasks, conversation resources, management and details. Main and subagent conversations both use this entry point. Context selection and task details have icons. Continue working uses distinct off/on toggle icons; select it to change the state.

The active AI approval indicator appears to the right of **+**, in the same status area as selected context; select it to open approval settings. Selected context, Continue working and AI approval all have icons. Narrow screens or panels show only these icons, with tooltips and accessible names retaining the full labels and context count. The message area keeps tool activity and screenshots near the related exchange. The input stays at the bottom, with **+**, selected context, context usage and Send/Stop on one row below it.

Pending permission and AI-proposed directory decisions appear in the conversation; closing a menu does not decide them. On a narrow screen these controls remain reachable without a permanent side panel.

While the main turn is running, the input row shows Stop. It remains visible but disabled until the current conversation state is available. Stopping shows a pending control; Send returns after stopping completes or the turn ends. Existing child tasks and still-running ordinary commands can still have a Stop control while the main input is idle. Stop does not stop [background services](/features/agent-commands#background-services). You can keep sending messages while a command runs.

The standalone agent fills the available page area without an outer title or subtitle. Its back button sits to the left of the conversation heading and returns to the device page.

The conversation header contains **Conversation history** and **New conversation**. There is no separate connection status row. The icon before the conversation title is green when signaling is connected, amber while connecting, and gray when the agent is disabled. Hover for its status explanation; screen readers can also read it. Hover over the conversation title to see the selected target name. History lists the 100 most recent conversations for the current device; select one to restore and continue it.

You can browse the list during a task or request, but switch only after it finishes. Empty conversations use only the input placeholder, without a duplicate explanatory paragraph.

## Answer a question from the agent

The agent can ask up to five questions together. Open the conversation or the work item in Super Agent. For each question, choose an option, type your own answer, or select **Skip**. Submit the group once to continue the original task.

Close the question card to decline the group. The agent then asks what you would like to adjust, and you can reply in the same conversation. Ordinary conversations wait for you. During a Goal, the agent prefers to ask early and gives you one minute by default to start answering. Select an option, skip a question, tap an answer field, or start typing to clear the deadline. You can then take your time or leave and return to the question. If you leave the card untouched until the deadline, the agent continues with the information it has.

### Context selection and recovery

Selecting a terminal, window, file or document saves that object selection; reading it still requires permission. Wait for an active turn to finish before changing its selections, and refresh the conversation to check current state.

After a disconnect, restore the conversation and inspect its tool records. Permission confirmation covers only the listed scope. Reconnection, retries and application changes preserve that scope; select an expired object again.

Actions already sent to a device can finish after you stop or adjust a request. Check the original receipt to see what took effect.

Background commands and actions retain their original results. You can inspect receipts if automatic interpretation is unavailable. Tool records distinguish success, failure, not-started and unknown outcomes.

The main conversation composer (Web, Android, iOS) lets you send images (JPEG, PNG, WebP) alongside non-empty text—via file selection, drag-and-drop, or paste on Web, and via photo picker with automatic HEIC/HEIF conversion on mobile—as well as stream large or arbitrary files directly to a target device. Each message accepts up to 8 conversation uploads (at most 4 images). If the selected model does not support image input, sending is rejected (error code `85`) while keeping your draft and thumbnails. Sending is paused while device file transfers are in flight; completed device files appear as clickable chips below the sent message for preview or download. Subagent, question-card, terminal AI, and workbench inputs do not offer these upload entries. See [Files, directories and recovery](/features/agent-files#upload-and-preview-files) for full limits and behavior.

## Switch or delete conversations

You can create or switch conversations while another runs in the background. The conversation list shows a spinner for active conversations and sorts running conversations first, then by most recent activity within each group. Deletion requires confirmation, with an additional warning for a running conversation. It removes history and images, stops further AI processing and cancels associated conversation timers. Background commands receive best-effort cancellation; stopping is not guaranteed and completed actions are not undone.

The composer stays at the bottom of the agent page or remote desktop agent panel. Messages scroll independently and follow new content by default. Scrolling up pauses following; use “Jump to latest message” or scroll to the bottom to resume. Switching conversations opens the latest messages.

## Read charts and follow up

Try “Plot January and February budgets of 120 and 110 as bars” or ask for a comparison of two CPU readings from the same device. Charts can appear row by row. Pie shares change as rows arrive. Switch to the table to inspect the values.

- **AI-generated data** includes examples, forecasts and numbers you supply. Check the assumptions in the answer.
- **Device samples** come from available results in the conversation. Times show when the host received the results. Process rankings can cover a subset. CPU utilization changes are in percentage points.

Once the latest answer is complete and reviewed, you can use its follow-up buttons or fill in a form. Check the message and target devices in the preview before sending. Requesting a fresh sample sends a new message. Device actions still follow the session’s approval settings. Canceling the preview sends nothing. Keep passwords, keys and verification codes out of forms.
