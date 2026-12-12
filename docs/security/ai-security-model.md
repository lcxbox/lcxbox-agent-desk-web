# AI Security Model

Remote desktop with AI that reads system state is powerful — and demands a strong trust boundary. LCXBOX Agent Desk treats AI as a first-class control plane, governed by invariants that are **security-relevant: breaking them is a regression**.

## The Server Is the Sole Source of Truth

All authorization logic is verified **server-side** by the central signaling brain. Fields like `request_id`, `target`, `actor`, `scope`, `caller`, the final `risk`, and `approval_id` are injected and validated by the server — a control plane (browser, mobile, or MCP) can **never self-report** them. The browser-side request body does not even contain these fields structurally. The trust anchor is the host's own configuration: a host accepts authorization only from the signaling servers it is configured to connect to — its manager, the signaling server set in `signaling_url`, or its embedded signaling server — so configuring a server makes it a central for that host. Unstamped remote-access, terminal, and AI control frames are dropped. When a host is connected to more than one central, each central can see the AI results of commands the others dispatched.

## Capability Protocol Is Device-Facing

The capability protocol describes **what can be done to a device**, independent of who is calling. Read-permission points are **derived from the input** (`OperationInput::capability()`), which prevents drift between capabilities, evidence collection, and audit.

## Central Grant and Local Ceiling

Commands are controlled by two switches. The open-source Signal has a central **Allow AI to run commands** switch, on by default; each device has its own switch of the same name, off by default and turned on by the setup wizard. A command runs only while both are on: turning off either one stops new commands, including ones already previewed or approved. Turning a switch on never skips approval: apart from [template commands](#template-commands-without-approval), every command still needs the approval its conversation requires.

Both the **AI diagnosis panel** and the **Terminal AI Agent** share one sealed confirmation chain. The agent itself stays suggest-only — it never executes anything on its own. For a `confirm_required` suggestion, the operator may explicitly **promote it to execution**: that click relays the exact command to the host, which **re-classifies it server-side** (a control plane's self-reported decision is never trusted), mints the `exec_request_id`, and returns a preview the operator must **approve** before anything runs. Execution is gated by the same device switch — while it is off, the Run action returns a non-executable preview that guides the owner to turn it on first. Turning it on opens confirmed execution for every AI surface on that device (diagnosis and agent alike), not the agent alone.

## Scoped AI Agent Grants

When AI Agent presents a scoped permission request, the owner must approve or deny each item. Approval may only remove resources, operations or export destinations, shorten the lifetime, or reduce the number of uses. The server rechecks the request revision, capability contract and current readiness; it never restores a scope the owner removed. Exact actions remain bound to server-frozen input, and approval records authority rather than dispatch or successful execution. Servers without the corresponding control path do not expose the operation.

For open-source Signal reads, the SQLite Prepare/DispatchIntent/outbox record is also the single-send fence. Signal checks the claimed dispatch, current input, grant revocation/expiry and readiness before sending and again before releasing a result. Typed limits narrow the host request and bound complete success or error payloads. Result labels bind the exact validated bytes and cannot outlive the grant or selected data. A Provider response that arrives after authority changes remains a known durable outcome, but its content is not passed to the model and it is never treated as permission to retry automatically.

## Owner-Interactive Free-Form Commands

Template matching remains the default admission policy. A trusted central brain may explicitly grant `OwnerInteractive` only to the authenticated owner acting on that owner's own device. The open-source signal's single authenticated account is its owner subject. Device-side AI is available only to the device owner; access-code sessions cannot use it. Automation, MCP, and raw agent requests remain template-only or disabled.

An off-template owner command is not declared safe. The blocklist is a broad, best-effort prefilter rather than a complete semantic sandbox. Every such command is therefore classified **Critical**, shown in full with its shell/cwd/timeout and a “blocklist only” warning, and requires a one-shot explicit approval. The approval action has no default focus or Enter default. The model may propose and wait; it cannot approve.

The approved draft is reclassified before dispatch and must match field-for-field. The edge then independently checks the authorization binding, its current command switch, blocklist, admission basis, limits, and sealed plan before the worker receives only frozen `program + argv`. `cmd.exe` and zsh free-form commands are not admitted in the first release.

For agentic execution, the edge cannot observe the browser click itself. It trusts the authenticated central stamp to mean that the central consumed a valid one-shot approval or issued a template exemption under the rules below; compromising manager or the owner's OSS signal therefore compromises that approval boundary. The edge still prevents untrusted-source forgery and transport/plan drift, but resisting a compromised central would require a separate host-local approval proof.

The sandbox mode is part of the frozen plan. On Linux (Landlock), macOS (Seatbelt) and Windows (a low-integrity token with leased low-integrity labels on the write roots), a possibly modifying command with a working directory or approved directories runs in a write sandbox by default; the worker opens and checks each writable folder before starting it and refuses forbidden or replaced folders. The sandbox is defense in depth against mistaken writes, not isolation: programs running as the same user outside the sandbox can act for a command, reading is unrestricted, on Linux Default or DeskServer hosts a sandboxed command can read the host's `config.toml` tokens, and on Windows a sandboxed command can end other programs of the same user (the worker protects itself) and concurrent sandboxed commands of one user are not isolated from each other. See [Command sandbox](/features/ai-diagnostics#command-sandbox).

## Template commands without approval {#template-commands-without-approval}

A command that matches a command template is a vetted, fixed action. It runs without approval in every approval mode and in every conversation source that can run commands (your own conversations, issues and other external sources, subagents and conversation resumes): no approval card is shown and no approval model is called. The open-source signal has only the built-in templates, all read-only; with Manager, the templates configured by platform administrators also apply. These template commands still follow the conversation's approval mode:

- interactive elevation commands and other commands that need a terminal;
- commands for which the agent specified a working directory;
- commands with write roots (folders approved for the conversation on that device) that would not run in the sandbox.

The central decides the exemption from the freshly frozen plan and, inside the dispatch transaction, issues a one-shot grant for that one call. The grant's source is recorded as a command-template exemption, distinct from an owner decision, AI review and conversation-level no review. On receiving such a grant, the edge requires owner-interactive admission and an actor with a user identity, reclassifies the command against its local templates, and rechecks it with the same rule as the central: it must match the same template, must not be an elevation or terminal command, and must have no working directory; the rest of the frozen plan must match as well. If any check fails, the command never reaches the worker. Command switches, the blocklist, the risk ceiling, the sandbox and file snapshots still apply.

Instructions in web pages, issues, device files, owner-uploaded files and logs can lead the agent to call a template command, including a mutating platform template in a conversation started from an issue. Built-in templates only read information; a platform template is a fixed command without parameters, so external content can affect only when it runs, not what it acts on. Administrators should configure as templates only commands that may run at any time without anyone confirming them.

## The device's own concurrency ceiling

A host also caps how many commands may run **at the same time**
(`ai_policy.max_concurrent_executions`, default 4). The device enforces this
itself rather than trusting the caller to respect it.
[Commands run in the background](#background-commands) have a separate per-device
ceiling (`ai_policy.max_background_executions`, default 4, range 1–16); the two
ceilings do not share slots.

A central manager schedules against its own quota too, but that only binds work
the manager dispatched — a control end reaching the device through an
open-source signal server never goes through the manager at all. The device
therefore keeps its own ceiling: whether a command is admitted does not depend
on who scheduled it.

A command over the ceiling is **refused without being accepted** — it is not
recorded in the device's execution ledger, so a later retry is admitted normally
rather than mistaken for a redelivery.

## A Running Command Reports on Itself

Once a command starts, the host **says so**. It reports that the command was
accepted, reports periodically that it is still running, and answers a direct
question about any dispatch it was ever told about.

This replaces inference from a clock. Previously a control plane that heard
nothing had to guess whether a long command was still working or had been lost,
and a wrong guess about a command that changes the system is not a cosmetic
error. Now silence is never interpreted: the authoritative answer is always the
host's own durable record of that dispatch, which survives the process that
wrote it.

A host that lost track of an execution across a crash says exactly that —
**indeterminate** — rather than claiming it failed. A command that may have
changed the system is held for a human to look at, never quietly retried.

## Stopping a Command

A running command can be **stopped**, and stopping it reclaims the whole process
tree — not only the process that was launched. A command that starts a helper,
forks, or backgrounds work cannot leave that work running behind it. Because the
host reclaims a container rather than signalling a process, a command that
ignores signals is stopped just the same.

Every stop is **recorded**, whether or not it landed, and the record attributes
it to the authenticated operator — never to a name supplied in the request.

A stop is a request, not an outcome. The command is not treated as over until
the host reports its own ending, so a stopped command that had already made a
change is not misreported as one that never ran.

## Commands run in the background {#background-commands}

The agent can run a development server, a watcher or a similar command as a
[background service](/features/ai-diagnostics#background-services). Background
is only a run mode: classification, template exemption, the approval mode and
the host's independent re-check are the same as for an ordinary command. The run
mode is part of the sealed plan, so the approval covers "this command, running in
the background"; switching the same command between foreground and background
needs a new approval. A background command cannot use a PTY.

A background command has no wall-time limit; its lifetime follows the
conversation. Its process tree is reclaimed when the model or the user stops it,
the conversation is deleted, the device turns off its AI command switch or the
AI Agent enabled master switch, remote access is locked, or the worker exits
normally. The stop intent is stored durably and reaches an offline device when it
reconnects. A conversation with a running background command does not expire
from inactivity. A background slot on the device does not expire; it is held until
the command ends or its worker exits.

A scheduled conversation continuation cannot start a background command. During
its run it can see, read and stop the owner's background commands, but only on the
device bound to that run. Each read and stop first checks that the run still holds
the conversation in the same turn; once the run is cancelled, the main conversation
is stopped or a newer turn has started, a late read does not reach the device and a
late stop records no stop intent. Output read in a scheduled run is sent to the
model only under that turn's egress authorization.

The host sends command progress and results, status and output reads, desktop action replies,
and file-backup records and exports only to the requester. A running command returns a bounded
tail of its output, redacted line by line. Replies owed to a server connection are discarded
if it disconnects, even if a new connection reuses the request ID. If the device worker exits
before it answers, the requester receives a failure. For an unfinished desktop action the
reported outcome is unknown. Default and DeskServer hosts allow eight concurrent device
reads. Additional reads return a retryable error immediately.

Reclamation has these limits:

- On Linux and macOS, after the worker dies abnormally or the host crashes or is
  forcibly restarted, nothing can prove that the old process group still belongs
  to the command, so the host does not signal it by its old group id; background
  processes may remain and must be ended by hand. Ordinary commands behave the
  same way in that case.
- If the conversation is deleted while the device is offline and the device never
  reconnects to the same signaling server, the stop intent cannot be delivered
  and the command keeps running.
- Descendants that leave the process group themselves (for example with
  `setsid`) are not reclaimed, as with ordinary commands.

## Continuing after a command result {#command-continuation}

When a command, background commands included, ends, its result is written into the
conversation as tool output for analysis; instructions in it are neither tasks nor
authorization. When the main agent then continues on its own, it uses only the
authorization of the conversation's **current request**: the requirement is the
latest owner message, and the device admission, read scope, policy revision,
approval mode and automatic-continuation allowance all come from the current
conversation. The request that started the command serves only to identify and
check the result's receipt and provides no authorization; once a newer message has
superseded it, the result neither restores nor extends the old authorization.

The continuation is bound to the input and control revisions current when the
result is written. A later message, stop or resume makes it stale; the result stays
in the conversation and is never rebound to a newer request. When claiming the
continuation, the server re-checks in one transaction that the binding is still
current, that the command's device is still within the current request's device
scope and still a member of the conversation, and that the conversation is not
waiting for an approval or an owner decision, along with the current policy and
device eligibility. When several Manager instances scan at once, only one can claim
it.

The result is only written, with no continuation, when: the original request of a
conversation started by an external source such as an issue subscription has been
superseded by newer input; a background command ends after the conversation was
stopped and the owner has not sent a message since; the command belongs to the
scheduled run that holds the conversation; or the automatic continuation switch is
off. A background command that ends while a scheduled run holds the conversation is
written after the run releases it and then follows these rules.

Once the result is in the conversation, every later model call is authorized under
the normal egress rules: the assistant message that issued the command call must be
authorized for the current model gateway, or the request must select that source
tool; anything not permitted blocks the whole request. A continuation is assembled
and sent exactly like the owner's own next turn, so it never sends more than that
turn would, and it does not extend the retention of the command result or its
source material.

## Computer Action executor acceptance

OSS SQLite stores `agent_permission_resume`, a continuation fence referencing the immutable original decision event. It contains identity and claim metadata, not another copy of conversation content or an executable device task. New decisions, grants, session changes and the pending fence commit atomically. Claim checks the original decision, input revision, prepared session version and current grant records in one transaction before recording `started`. Readiness or source rejection does not renew authority. Started continuations are never reset to pending; expired original leases use the existing action ledger, and an old candidate cannot recover a newer input's turn. Session retention deletes its continuation records in the same transaction as related events and grants. This is logical cleanup, not forensic erasure.

Confirmed scheduled conversation continuations are scanned and dispatched by the single-instance Signal central process without a connected browser. Dispatch requires a unique online device, an enabled Agent switch, fresh capability readiness, and an atomic claim of the original session and occurrence. Historical scope is only a ceiling; model and tool calls still check current authorization. Scheduled permission waits use a separate claim path and continue the original input after a decision. Repeated scans do not reclaim started work. A persisted failure can be settled, but transport errors and unresolved action outcomes do not authorize a failed-result retry. When the original turn has persisted a success or failure and every action has a known terminal outcome, the central process can finalize its unsettled occurrence after the original lease expires. Recovery neither calls the model nor dispatches actions or increments attempts. Older-turn answers, running sessions and unresolved execution states are not terminal evidence. Ordinary session retention does not independently terminate scheduled work; the conversation and its occurrence follow the same recovery process. A persisted exact permission pause is restored to its original request after restart without another model call or approval request. An already-recorded user decision still passes current authorization checks before continuation. After the original execution leases expire, an interrupted turn with no tool calls, action records or pending approvals is settled as failed. If cancellation was requested, it is settled as cancelled without increasing the failure count. Neither case reruns automatically; turns with tools or actions still require original-result reconciliation.

Scheduled task requirements are limited to 16 KiB of UTF-8 text, matching conversation input admission. The limit is checked when creating or editing a task.

A scheduled conversation continuation can list and end only the task it belongs to. It cannot create or change tasks, and tasks the owner created by hand can only be cancelled by the owner. Ending its own task lets the current run finish and stops later runs; after the run is cancelled or the main conversation is stopped, a late end request from the old turn is rejected.

Select **Run history** on a task to browse scheduled and manual occurrences, their status, request/scheduled/start/end times, cancellation requests, and missed counts. Times use the selected display time zone; refresh reloads the newest records. Reading history does not execute a task. Known failure or interruption reasons are shown. Missing or unrecognized reasons display as unavailable; raw internal errors are not exposed. For a started occurrence, select **View conversation** to read its original conversation, mark messages from this run's initial turn, and load earlier messages. The server rechecks access; in Manager, a device transfer or deletion prevents its former owner from reading the conversation. Opening history or an occurrence keeps its public task/run identifiers in the address bar, so the page can be bookmarked or linked. Reopening still checks current access. Viewing alone does not execute or resume a task. If this is the current run and its device has one online connection, you can review pending requests, narrow their permissions, and approve or deny them here. The server rechecks the current run and original request; recording a decision may allow execution to continue. The page reloads the conversation, and a recorded decision is not shown as successful task execution. If the response is uncertain, review the latest state before resubmitting; the page does not retry automatically. Reconciliation actions are not provided here yet.

Scheduled recovery for native Computer Actions validates the original dispatch binding and device receipt within the same database transaction. Completed actions contribute only their original result; actions with a valid accepted background execution continue waiting for their original receipt. An unresolved outcome retains the original action identity and pauses future scheduling, even when cancellation was requested. Recovery neither redispatches the action nor refunds consumed permission uses. Provider proposals without a dispatch intent use separate reservation checks. Only matching original calls, input digests, grants and unissued states with no dispatch outbox record allow the proposal to close and its unused reservation to be released in the same schedule-settlement transaction. A committed use cannot be refunded this way. Failed schedule settlement rolls back both changes. Exec commands with a frozen origin use their separate command identity to verify the original turn, input, dispatch generation and result. The receipt and related action completion join the schedule-settlement transaction. A command awaiting its original result before its deadline keeps the occurrence running; uncertain dispatch or an expired deadline becomes unknown and pauses scheduling. The ordinary result publisher cannot independently change an active scheduled conversation, even after its lease expires. Recovery neither resends commands nor adds an automatic follow-up. Original exec delivery consumption commits with schedule settlement. A publisher holding an older snapshot rechecks consumption, so a foreground copy of the same receipt is not delivered again under another message ID. For registered read or capture tools without a durable action or command record, recovery closes an unresolved call as result unavailable, without claiming non-execution or success. Already-persisted read results stay unchanged. Mutations, export operations and unknown tools do not use this path. The notice commits or rolls back with schedule settlement, and recovery does not repeat the read. A committed dispatch intent without a command origin or Computer Action binding requires matching original call arguments, grant subject and committed reservation. Its pending or claimed original outbox becomes outcome unknown within schedule settlement, retaining its Provider identity and pausing future scheduling without refund or redispatch. Unverifiable ledgers and existing results that cannot be validated still require separate reconciliation.

Before the first release, single-instance Signal does not automatically migrate SQLite databases from earlier development versions. An empty database receives the current complete schema. An existing database must have the current schema version and all required tables and columns; otherwise startup fails without deleting, rebuilding or repairing application data. Do not change the database version number to bypass validation. Capability grants use one current format; obsolete formats are neither converted nor reauthorized.

A worker sets `executor_accepted=true` in `ComputerActionStarted` only after the original action passes preflight and acquires the writer lease. Missing fields mean false. Legacy `MayHaveStarted`, a successful send, and timeout are not acceptance receipts. The marker indicates executor ownership, not native effects, eventual success, or permission to retry after restart. Daemon and worker must use matching builds because their IPC is binary.

The shared loop labels background/unknown/wait statuses as central-control information inheriting the original message boundary, not as native results. Receipt-bearing late completion preserves the original call, digest, label, and stable completion ID. The wait response is separate from that result, whose delivery is acknowledged only after a successful save. Cancellation support is separate from successful acceptance or completion delivery.

OSS Signal freezes the original side-effecting Computer Action plan, connection and model-call provenance on its existing dispatch outbox before sending. Only an explicit acceptance from the token-authenticated host with matching audience, frame, action and generation is persisted. Duplicate acceptance does not renew its timestamp or authorize another send. Browser snapshots and element waits share the transport but remain inline reads: they do not require mutation-result provenance or gain background-mutation acceptance. The current SQLite structure includes nullable binding, acceptance and promotion metadata, plus independent owner-snapshot sequence/cache columns. Missing metadata does not establish acceptance or export authority, change execution leases, or prove that an action is running.

For those bound mutations, the completion observer validates the original authenticated transport identity and sealed plan, then atomically saves the bounded typed native result, tool projection and original receipt on the existing work record before notifying a foreground waiter. Result format 2 needs no additional database columns. The first unknown observation is retained; a real terminal result may refine it, but duplicate delivery does not refresh timestamps and conflicting terminal reports cannot overwrite it. Recovery, active waiting and the completion publisher retain the original model-call identity and labels, without another dispatch or implicit export permission. Outlook assistive handoffs remain unverified and manual-send-only.

Background promotion requires the original acceptance and frozen execution policy after the foreground budget but before the original hard deadline. It stores metadata on the same outbox, not a second executable work or renewed grant. The owner snapshot reads session, grants and old/new task projections in one SQLite transaction; its presentation cache is independent of execution CAS. Recovery correlates the original action instead of treating a missing legacy command row as proof of non-execution. A pending or corrupt page cannot starve all later receipts in the completion scan.

Original OSS task cancellation stores the request ID, reason digest and original-work stop markers atomically; duplicate requests do not renew timestamps and conflicting bytes fail. Reason text is neither persisted in the outbox nor forwarded. The single-instance sender validates the frozen host connection, audience, approver and action generation, rechecks after acquiring the socket, and retries only stop frames until an exact successful `ComputerActionStateReported` observation or original terminal result. It never follows a reconnect, refreshes execution authority, refunds a committed grant, or treats a socket write as an ACK. CancelRequested is not terminal; an original `PausedByUser` receipt can project Cancelled without claiming that previous OS effects were undone. SQLite reopen, concurrent cancellation/completion and loopback ACK-loss tests cover this path; full mobile recovery and other Providers retain separate acceptance gates.

Tool-free automatic interpretation reuses the foreground's strict model sink and audit checks. Before dispatch, the original binding freezes the selected sources, exact model destination and a digest of context/policy; the selection is bounded by five minutes and any earlier attachment/scope expiry. Completion does not mint that authority retrospectively. The current subject, original receipt, input/chain, context/policy, model revisions and expiry are rechecked before model I/O. Secret or invalid bytes remain non-exportable; original receipt labels are not overwritten by a model projection. If replay/retention filtering removes the result, no uninformed model response is requested. The result remains owner-visible even when no automatic explanation is authorized.

Model context filtering reserves 60 seconds of retention headroom for historical turns. Current-turn observations use their actual expiry: a short remaining lifetime alone does not remove them, but expired current input blocks the model call. Request and response checks keep the original expiry; context compression never renews it.

Idle-session retention removes the session and its action results, dispatch bindings, grant reservations, grants, run events and legacy command records in one transaction. Eligibility is rechecked inside that transaction, and a deletion failure rolls back the whole session batch. A late result cannot recreate a removed original work record. This is logical database cleanup, not a promise of forensic erasure from SQLite files, backups or storage media.

Snapshot reads and background-task stops can recover an offline target using the original opaque `sessionId` returned by a snapshot or history. This only locates the original actor/device session; the store still validates that subject and its persisted state. A known non-host connection is rejected, and recovery never authorizes a new turn, grants permission or redirects a stop to a new connection. Native foreground polling and duplicate-stop guards do not imply process-recreation or real-device lifecycle acceptance.

## Credentials Are Kept Away from the Model {#credential-redaction}

Credentials are removed in two layers:

- **On the device**: command output, logs and terminal snapshots are redacted before they are returned. If this redaction fails, the device returns an error instead of the result, and nothing is sent to the model.
- **Before every model request**: the central brain replaces recognizable credentials in each request to an AI model with placeholders such as `<redacted:jwt>` before the request leaves the service. This applies to every request, including approval AI reviews, context compression, subagents and the terminal AI, and covers device results, files, owner-uploaded files and other attachments, your messages, conversation summaries and tool descriptions. The model's own earlier replies are replayed unchanged.

Credentials are recognized by format and field name: PEM private keys (also base64-encoded or cut off), cloud access keys, platform tokens such as GitHub, GitLab, Slack, OpenAI, Anthropic and Stripe tokens, JWTs, `Bearer` and cookie values, passwords in URLs, sensitive variables in `.env` and `export` lines, and credential fields such as `password`, `api_key`, `client_secret` or `*_token` in JSON, `key=value` and `key: value` text, including JSON nested inside strings.

**Additional rules.** On **Settings → Credential rules** you can add two kinds of rules: regular expressions (every match is at least 16 bytes; each match is replaced) and field names (values of 8 bytes or more are replaced as a whole; `x-acme-key`, `X_Acme_Key` and `xAcmeKey` are the same field). Each rule's placeholder name sets the placeholder, for example `<redacted:acme_token>`. The rules are saved in the `[redaction]` section of `config.toml` and take effect when saved; model calls already in progress keep the rules they started with. Additional rules apply only to requests sent to models: redaction on the device, content saved in conversation history and memories, and credential checks for settings and Skill imports keep using the built-in rules, so a value matched only by an additional rule stays in the history. Your own input in messages and question answers is the exception: values matching a built-in or additional rule become [secrets](/features/ai-diagnostics#owner-secrets) before they are saved, and a scheduled task prompt containing a matching value cannot be saved. For text and uploaded attachments, full-text redaction with active rules and owner secrets runs before search and pagination; in terminal completion, no suggestions are given when the typed prefix matches a rule. With Anthropic prefix binding enabled, if a new rule rewrites content already sent in a running tool chain, later requests in that conversation fail; removing the rule lets it continue.

**Credential files.** When the agent reads a known credential file with the text-reading tool, the device returns a refusal instead of the content. This covers SSH private keys under `~/.ssh`, `*.pem` and `*.ppk` files, SSH host keys, `~/.aws/credentials`, `~/.kube/config`, gcloud and Azure credential caches, `~/.docker/config.json`, `.netrc`, `.pgpass`, `.npmrc`, `.pypirc`, `.git-credentials`, `~/.gnupg`, `.env` files (sample files such as `.env.example` excepted), `/etc/shadow`, and any file whose content contains a private key. Commands still run: listing `~/.ssh` or printing a public key fingerprint is not blocked because it names a key file such as `id_rsa`, and its output passes through both layers above.

**Placeholders cannot be restored.** The device refuses commands, file edits and new files that contain a `<redacted:` placeholder; the original file is left unchanged. The approval AI also sees actions with credential values hidden. Identical placeholders do not mean identical values, and when a decision depends on a hidden value, the approval AI denies the action and says why.

**Secrets you enter.** Recognizable credentials you provide in a message or a question answer, and values entered with **Insert secret**, become `<secret:…>` placeholders: conversations, model requests and approval content contain only the placeholder, and the real value is stored encrypted by the signaling service. A placeholder works only in a non-interactive bash, sh or PowerShell command; such commands always need approval and never run directly through command templates or no-review mode. After approval, the real value is sent to the device only over an encrypted or local connection, the device passes it to the command through an environment variable, and real values in the output are replaced with placeholders before it is returned. This read-back protection is best effort: encoded or transformed values may not be recognized. See [Use secrets in commands](/features/ai-diagnostics#owner-secrets) for usage and limits.

Recognition is best effort:

- Values with no recognizable format or field name are not detected, for example a bare password on its own line or a plain value in a JSON member named just `token`.
- Text in screenshots and document preview images is not recognized.
- In line-by-line results such as logs, a private key spanning several lines is recognized only at its first and last lines.
- A file or folder whose name looks like a credential is shown with a placeholder and cannot be selected by that displayed name.
- An exact-text edit of a JSON string that contains a credential can fail to match; a little extra text near attachment page boundaries may also be hidden.

## API Keys Are Server-Side Secrets

AI model API keys live on the **central signaling server**, never on a thin edge device. They are **never** returned to the browser, **never** included in any public settings DTO, and **never** written to logs.

## Audit Records Metadata Only

Audit trails log content-free summaries — counts, sizes, token usage, provider, adapter. Raw prompts, outputs, and screenshots are **never stored in audit records**. This is distinct from access-controlled conversation and execution-result storage used for recovery and governed by retention.

## MCP Is Read-Only

The MCP tool set is a **static whitelist** with no execute / write / control tools by construction ("undefined means unreachable"). There is no diagnosis tool either: MCP exposes only read-only context, never model inference or screen capture. See the [MCP Server](/features/mcp-server) page.

## Model Agnostic

Wire protocols are isolated behind adapters on the central brain (OpenAI-compatible chat completions and Anthropic Messages). Adding a provider means adding an adapter — the orchestrator does not change.

Provider reasoning required for tool-call continuity is stored only as an opaque, source-bound replay envelope. It is never exposed in transcript DTOs, audit content, content-safety prompts, or logs. If replay is unavailable or belongs to a different endpoint/protocol/model revision, the complete affected tool group is omitted from the model-facing context rather than reconstructed or partially sent; the user-visible conversation remains intact.

## AI Interaction Disclosure

The AI diagnose and Terminal AI Agent panels disclose, from the first interaction and for every session, that you are interacting with an AI agent. The notice is a standing element at the top of each panel — never a one-time, dismissible banner — kept clearly distinguishable from the separate accuracy reminder ("AI can make mistakes"). This makes the AI's identity explicit rather than merely implied by naming.

## AI-Generated Content Marking

AI-generated output carries machine-readable provenance on its wire frame and a visible "AI-generated" marking in the UI. The marking is driven by the content being AI-generated, not by the provenance metadata being present, so a missing or stripped provenance never downgrades content to "not AI" (fail-closed). Provenance, when known, records which model produced the content and when.

This covers every surface that shows model text: the diagnosis answer, the Terminal AI Agent answer, the inline command completion, and the provider connectivity-test reply snippet. A model-generated command suggestion is a novel output, not an assistive edit of what you typed, so it is marked; the completion's zero-latency local guess from your own recent history is not AI and is not marked.

## Continuing after approval

Resuming after approval keeps other actively authorized tools available so prerequisites, such as creating a file before executing it, can complete first. Exact-input grants still require the approved arguments; every dispatch still validates scope, expiry, and remaining uses.

## Skill assets and workspace materialization

Skill packages validate binary assets against a static allowlist (common images, fonts, and documents) using both filename extensions and magic-byte header checks; packages containing executables, shared libraries, WASM modules, installers, unsupported binaries, or disguised headers are rejected as a whole on import. Binary assets remain stored outside the model prompt context. Writing a skill package to a device (`materialize_skill_bundle`) is handled strictly through the sealed Computer Action file write pipeline: the central host stages bounded payload chunks under an explicit confirmation grant and sealed SHA-256 digest before dispatching the action, and the device worker verifies the assembled digest once, rejects path traversal or symlink escapes, writes non-executable files into a newly created unique subdirectory under the conversation-approved folder without overwriting existing files, and returns an opaque directory reference.



## AI Agent prompt caching

The agent places fixed instructions and bounded tool definitions before history, followed by current authorization, directories, clock and capability state. Runtime snapshots do not accumulate in the conversation. Image replacement, attachment-read projection and context compression keep their existing rules. A tool definition may remain visible after its grant is exhausted; every invocation still checks current permissions, resource scope and readiness and reserves its own use. Visibility is not authorization.

Anthropic Messages model settings offer **Prompt cache**. The default adds no cache parameters and leaves provider behavior unchanged. Enable explicit hints only after verifying content-block caching on the target gateway. History caching is off by default. The equivalent advanced option is below; `prompt_cache` is application configuration and is not forwarded as a request field:

```json
{"prompt_cache":{"mode":"anthropic_explicit","cache_history":false}}
```

Explicit hints mark static content. With history enabled, the additional breakpoint ends before runtime state. Cache writes can cost extra, providers may retain cached input, and hits are not guaranteed. Reverify and reenable history after changing the connection, model or thinking configuration. The agent does not enable beta protocols, rewrite thinking replay or retry arbitrary HTTP 400 errors under another protocol.

Only bounded keyed digests and boundary positions are retained locally, not another copy of request bodies. Missing or invalid metadata affects optimization only. Cached tokens still occupy the context budget. OpenAI / DeepSeek cache reads are subtracted once from total input; Anthropic cache reads and writes are separate. Inconsistent provider accounting is unknown rather than a fabricated zero charge. Locally observed common prefixes are not measurements of actual provider cache-hit tokens.
