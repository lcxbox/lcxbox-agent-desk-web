# Permissions and approval

## Choose how to review requests

**Approval mode** applies to the current conversation and its eligible subagents. Open **+ → Approval mode** in the Agent, or **Settings → Approval mode** in the Super Agent workbench. A new personal conversation needs a first message before you can change its setting.

- **AI review** is the default for eligible requests on devices you own, including web reads and web searches in a multi-device conversation. Configure an independent approval model on the host. While the model is unavailable, eligible requests remain available for manual approval. A failed review records that the action was not executed.
- **Manual approval** sends each request to the device owner. Interactive terminal commands always require the owner.
- **No review** is limited to eligible non-interactive commands. Both host and device policy must permit unattended execution. This mode can apply to work you assign directly, its goals, conversation continuations, schedules you create or approve and their subagents. It is unavailable for external triggers such as issue subscriptions and for schedules approved by the AI reviewer.

::: warning Confirm the risks before enabling no review
Web pages, issues, device files, uploads and logs may prompt unintended actions, including commands outside the [command sandbox](/features/agent-commands#command-sandbox), with a risk of data loss. You must confirm again before enabling this mode. Commands using your secrets are ineligible for no review.
:::

Eligible template commands run directly in every approval mode. See [Template commands](/features/agent-commands#template-commands).

The Agent and its subagents continue to use each request's original source and operation limits, with devices following the main conversation's current selection. Enabling no review affects new eligible proposals. Already dispatched actions continue under their original receipts. Scheduled tasks use their own authorization. Permission history identifies whether the owner, the approval model, or the conversation setting authorized a command.

While a review runs, ordinary permission requests show review progress. Interactive terminal commands and requests requiring revalidation retain owner controls. Approval records retain the most recent reviewer fault. Truncated, empty or malformed reviews cannot approve an operation.

If a reconnect changes the execution environment or policy bound to a pending command, the platform records a system refusal and returns it to the agent for reconsideration. Approval details retain the original model verdict and actual usage.

## Review a card and check the outcome

Expand a tool activity to see its authorization source, any individual review and the execution outcome. A background task may still be running after acceptance. Its result updates the original call. Waiting for approval, skipped calls during a pause, unverified changes and unknown outcomes do not count as execution failures. Check the device before repeating an action with an unknown outcome.

If a tool is not loaded, ask the agent to load the available tool. If a directory is required, confirm the device and path. For stale device information, a disabled policy or an unavailable app connection, reconnect the device and check the relevant settings. Loading a tool grants no permission to use it.

When a card appears, check the device, application or account, target and number of uses. Narrow the scope to the task where possible. Check the device receipt after approval to see whether the action succeeded.

Ordinary read access does not authorize file changes, keyboard or mouse input, command execution, external sends or disclosure of protected content to a model. Eligible template commands run without an approval card.

Only pending requests or requests needing revalidation appear in the main area. Resolved requests are hidden by default; use the Permission request history icon to review their status and details in a scrollable panel. Approval does not imply successful execution.

## Configure the approval model

For OSS, configure it on the **Signal Server**. OSS records review counts and token usage only; it has no price configuration or monetary accounting:

1. Open **Settings → AI Approval Model** (`/system/approval-model`). This entry is available in Default and Signaling modes. A DeskServer-only host uses its central Signal Server's configuration.
2. Enter the protocol, model, base URL and separate API key, or select **Reuse AI gateway configuration** to the right of **Save** when the AI gateway is already fully configured. You can also save and switch up to 32 named **approval gateway profiles** independently from the main AI gateway profiles. Reuse copies the gateway's saved connection, key and request options into the approval configuration and saves immediately. Existing approval settings require confirmation before overwriting; cancelling preserves saved settings and unsaved inputs. The saved approval enablement remains unchanged. Both configurations stay independent: later gateway edits do not change the approval model. A blank key field keeps the approval model's own saved key; the clear-key switch removes it on save without deleting saved profiles.
3. Enable the approval model and **Save**. **Test approval model** is optional and is also available while the saved model is disabled. Tests call the provider with fixed review cases and incur model usage; they do not execute device actions or automatically enable conversation approval. Missing, failed or outdated tests do not block use of a configured, enabled model. Connection or request changes make previous test observations outdated; changing only the enable switch preserves them.
4. Open **+ → Approval mode** to check the conversation setting. Conversations in the default **AI review** mode automatically use the enabled model.

Approval settings report save and test results through toast notifications. Model tests and actual approval calls share **Runtime output tokens**. If a test exhausts that limit, the notification shows the saved value and asks you to increase it, save and test again. Changing the limit invalidates previous validation. A truncated response never counts as a passed approval test. The page does not automatically raise limits or retry provider calls.

The approval panel checks the server's conversation record even when the browser already has a conversation ID. It initializes an empty conversation only after confirming that the record is absent; read failures never clear existing context. Loading or initialization failures appear inside the panel with a **Retry** button.

## Native mobile agent controls and approval

In the main conversation on iOS or Android, open **+ → Approval mode** and select **AI review**, **Manual approval** or **No review**. Read the warning and confirm before enabling no review. Subagents use the root conversation’s setting.

Send a message first in a new personal conversation. Opening the panel in a new device conversation initializes the session. If loading fails, retry and check the selected option.

Web, iOS and Android show the cards of one step as a group with **Approve all** and **Deny all**. Ordinary permission, directory and goal requests show AI review progress. Interactive commands and requests requiring revalidation retain owner controls. Permission history shows each item's decision source, outcome and reason. Administrators can use **+ → AI approval details** to inspect their own actual input, returned readable reasoning and reply, parsed decision, recording state and timeline.

Main entries include their own children; child entries show only that child. Missing, expired or cleaned recordings are stated explicitly, and administrators cannot inspect another user's records.

## AI approval details

Global administrators can inspect **their own** Agent conversations at **+ → Permission history → Approval details**. The view shows the actual readable provider input, returned reasoning and answer, parsed decision and processing stages. **+ → Approval mode → View this conversation’s AI approval records** also includes failures before a model call and concrete-action reviews. Main conversations include their own subagents by default; a subagent opens its own records. Administrators cannot read other users’ individual approval results.

Organization roles and device sharing do not grant access.

Model approval, committed grants and operation outcomes are separate facts. No execution ledger means no claim of execution success. Missing reasoning, interrupted output, disabled recording, storage failure, truncation, expiry and budget cleanup have distinct notices. Missing input is never reconstructed from the current conversation. Only provider-returned readable reasoning is displayed; signatures and encrypted blocks are excluded.

Content loads in chunks and detail caches are cleared on close, account changes or authorization loss.

Recording failures do not change decisions, grants or execution, retry models or enlarge model context. An unexpected JSON reply to a streaming request can be inspected for diagnosis; it does not bypass the original stream and decision checks. API keys, headers, reasoning signatures, encrypted replay and image bodies are excluded.

Approval model settings include recording controls: enabled, 7 days, 256 MiB instance budget and 16 MiB per record by default. Global settings are written to `[approval_trace]` in the active `config.toml`; SQLite holds runtime records. Rebuilding runtime storage does not erase these settings. Desk-server-only installations use the actual approval center for details and statistics.

## Per-item automatic decisions and context capacity

Automatic review handles the same permission request as owner review. A batch may contain approvals, model denials and system blocks. It commits once after every item finishes, and only approved items receive grants. Each item shows its source, outcome and reason. Provider, connection, timeout, output, configuration and budget failures are distinct from model risk judgments and do not cancel other approved items. Stop, new input, delegation revocation and an already committed owner decision take precedence over late reviews.

During review, the service uses existing records to identify the target, such as the app that owns a window or the approved directory that contains a file. If the reviewer denies an action, the agent may receive a short explanation of the risk or missing information. When that explanation cannot be shared safely, the agent receives the denial and general guidance. Check permission history for the decision and its reason. Denied actions do not run.

Completed command receipts with verifiable content remain historical evidence after their execution references expire; this never authorizes repeating the command. Expired UI, file or attachment references remain invalid for current actions, and current-target errors are returned before a permission request is submitted. Unrelated old grant revocation does not invalidate a new request. Later approval-model configuration changes do not revoke completed grants; their own scope, remaining uses and revocation still apply.

If review fails, check permission history to see which actions ran. The service makes one extra correction attempt by default for a malformed review response. A refusal, timeout, interrupted connection or unknown outcome does not trigger format correction. Check the device before repeating a send or write whose outcome is unknown.
