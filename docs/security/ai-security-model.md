# AI Security Model

Remote desktop with AI that reads system state is powerful — and demands a strong trust boundary. LCXBOX Agent Desk treats AI as a first-class control plane, governed by invariants that are **security-relevant: breaking them is a regression**.

## The Server Is the Sole Source of Truth

All authorization logic is verified **server-side** by the central signaling brain. Fields like `request_id`, `target`, `actor`, `scope`, `caller`, the final `risk`, and `approval_id` are injected and validated by the server — a control plane (browser or mobile) can **never self-report** them. The browser-side request body does not even contain these fields structurally. The trust anchor is the host's own configuration: a host accepts authorization only from the signaling servers it is configured to connect to — its manager, the signaling server set in `signaling_url`, or its embedded signaling server — so configuring a server makes it a central for that host. Unstamped remote-access, terminal, and AI control frames are dropped. When a host is connected to more than one central, each central can see the AI results of commands the others dispatched.

## Capability Protocol Is Device-Facing

The capability protocol describes **what can be done to a device**, independent of who is calling. Read-permission points are **derived from the input** (`OperationInput::capability()`), which prevents drift between capabilities, evidence collection, and audit.

## Central Grant and Local Ceiling

Commands are controlled by two switches. The open-source Signal has a central **Allow AI to run commands** switch, on by default; each device has its own switch of the same name, off by default after `/init` (enable it in the post-login **Setup Wizard** or **Settings → Local AI Policy**). A command runs only while both are on: turning off either one stops new commands, including ones already previewed or approved. Turning a switch on never skips approval: apart from [template commands](#template-commands-without-approval), every command still needs the approval its conversation requires.

Opening the agent from a terminal uses the same single-device conversation, approval mode and device policy. Including terminal output grants no command execution rights. Command completion fills in a suggestion for you to review and submit.

## Scoped AI Agent Grants

Check resources, actions and destinations on the approval card. Adjustable grants can only narrow access, shorten the duration or reduce the number of uses. Check the device receipt to confirm what ran.

Before a read, the signaling service checks the current request, device state and permissions. If access changes while the read is in progress, the result is recorded but restricted content is withheld from the model.

## Owner-Interactive Free-Form Commands

Only the device owner can use device-side AI. Access-code sessions cannot use it.

Commands outside templates are treated as critical. The blocklist catches known patterns only. Check the shell, full command, working directory and timeout. AI review is the default for eligible requests. Owners can select manual approval or explicitly accept the risks of no review for eligible non-interactive commands in work they assign directly. Interactive terminals always require the owner’s approval. See [Permissions and approval](/features/agent-approval).

The approved draft is reclassified before dispatch and must match field-for-field. The edge then independently checks the authorization binding, its current command switch, blocklist, admission basis, limits, and sealed plan before the worker receives only frozen `program + argv`. `cmd.exe` and zsh free-form commands are not admitted in the first release.

Hosts rely on authorizations issued by configured signaling services. Connect only to trusted services. If a service is compromised, its approval record alone cannot establish the owner’s intent.

The sandbox mode is part of the frozen plan. On Linux (Landlock), macOS (Seatbelt) and Windows (a low-integrity token with leased low-integrity labels on the write roots), a possibly modifying command with a working directory or approved directories runs in a write sandbox by default; the worker opens and checks each writable folder before starting it and refuses forbidden or replaced folders. The sandbox is defense in depth against mistaken writes, not isolation: programs running as the same user outside the sandbox can act for a command, reading is unrestricted, on Linux Default or DeskServer hosts a sandboxed command can read the host's `config.toml` tokens, and on Windows a sandboxed command can end other programs of the same user (the worker protects itself) and concurrent sandboxed commands of one user are not isolated from each other. See [Command sandbox](/features/agent-commands#command-sandbox).

## Template commands without approval {#template-commands-without-approval}

A command that matches a command template is a vetted, fixed action. It runs without approval in every approval mode and in every conversation source that can run commands (your own conversations, issues and other external sources, subagents and conversation resumes): no approval card is shown and no approval model is called. The open-source signal has only the built-in templates, all read-only; with Manager, the templates configured by platform administrators also apply. These template commands still follow the conversation's approval mode:

- interactive elevation commands and other commands that need a terminal;
- commands for which the agent specified a working directory;
- commands with write roots (folders approved for the conversation on that device) that would not run in the sandbox.

Permission history distinguishes template exemptions, no-review mode, owner decisions and AI review. The host checks local templates and current policy and rejects commands if the match has changed.

Instructions in web pages, issues, device files, owner-uploaded files and logs can lead the agent to call a template command, including a mutating platform template in a conversation started from an issue. Built-in templates only read information; a platform template is a fixed command without parameters, so external content can affect only when it runs, not what it acts on. Administrators should configure as templates only commands that may run at any time without anyone confirming them.

## The device's own concurrency ceiling

A host also caps how many commands may run **at the same time**
(`ai_policy.max_concurrent_executions`, default 16, range 1–128). The device enforces this
itself rather than trusting the caller to respect it.
[Commands run in the background](#background-commands) have a separate per-device
ceiling (`ai_policy.max_background_executions`, default 8, range 1–64); the two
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
[background service](/features/agent-commands#background-services). Background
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

Sending another message, stopping or resuming after a result was recorded invalidates the pending continuation but keeps the result. The agent waits for outstanding approvals or decisions. Before continuing, the service checks that the current request still includes the device and that it remains available.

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

## Interruptions, recovery and retention

| Situation | What to do |
|---|---|
| Disconnected after approval | Reopen the original conversation and check the device receipt. Approval alone does not confirm delivery |
| Action moved to the background | Check progress under background tasks. Stopping applies to the original task and cannot undo completed changes |
| Outcome unknown | Check the app or file first. Recovery uses the original receipt without resending the action. Future scheduled runs pause |
| Conversation expired | Late results cannot recreate a deleted conversation. Viewing history or stopping an old task does not grant new execution rights |

The signaling service starts scheduled continuations even with the browser closed. The device must be online with AI enabled. Task instructions are limited to 16 KiB of UTF-8 text. A continuation can inspect or end only its own task. Owners must cancel tasks they created manually. See [Schedules and ongoing work](/features/agent-automation).

Historical material needs 60 seconds of remaining validity for model requests. Observations from the current step use their actual expiry. Expired input blocks the model call. Compression does not extend validity.

When an idle conversation expires, the service cleans up associated action records and grants. Cleanup does not guarantee erasure from backups or storage media. Back up the runtime database before upgrading. The open-source signaling service requires a matching SQLite version and schema and does not migrate old development databases automatically. Keep the original database if startup fails. Do not edit its version number.

## Credentials Are Kept Away from the Model {#credential-redaction}

Credentials are removed in two layers:

- **On the device**: command output, logs and terminal snapshots are redacted before they are returned. If this redaction fails, the device returns an error instead of the result, and nothing is sent to the model.
- **Before every model request**: the central brain replaces recognizable credentials in each request to an AI model with placeholders such as `<redacted:jwt>` before the request leaves the service. This applies to every request, including approval AI reviews, context compression, subagents and command completion, and covers device results, files, owner-uploaded files and other attachments, your messages, conversation summaries and tool descriptions. The model's own earlier replies are replayed unchanged.

Credentials are recognized by format and field name: PEM private keys (also base64-encoded or cut off), cloud access keys, platform tokens such as GitHub, GitLab, Slack, OpenAI, Anthropic and Stripe tokens, JWTs, `Bearer` and cookie values, passwords in URLs, sensitive variables in `.env` and `export` lines, and credential fields such as `password`, `api_key`, `client_secret` or `*_token` in JSON, `key=value` and `key: value` text, including JSON nested inside strings.

**Additional rules.** On **Settings → Credential rules** you can add two kinds of rules: regular expressions (every match is at least 16 bytes; each match is replaced) and field names (values of 8 bytes or more are replaced as a whole; `x-acme-key`, `X_Acme_Key` and `xAcmeKey` are the same field). Each rule's placeholder name sets the placeholder, for example `<redacted:acme_token>`. The rules are saved in the `[redaction]` section of `config.toml` and take effect when saved; model calls already in progress keep the rules they started with. Additional rules apply only to requests sent to models: redaction on the device, content saved in conversation history and memories, and credential checks for settings and Skill imports keep using the built-in rules, so a value matched only by an additional rule stays in the history. Your own input in messages and question answers is the exception: values matching a built-in or additional rule become [secrets](/features/agent-secrets#owner-secrets) before they are saved, and a scheduled task prompt containing a matching value cannot be saved. For text and uploaded attachments, full-text redaction with active rules and owner secrets runs before search and pagination; in terminal completion, no suggestions are given when the typed prefix matches a rule. With Anthropic prefix binding enabled, if a new rule rewrites content already sent in a running tool chain, later requests in that conversation fail; removing the rule lets it continue.

**Credential files.** When the agent reads a known credential file with the text-reading tool, the device returns a refusal instead of the content. This covers SSH private keys under `~/.ssh`, `*.pem` and `*.ppk` files, SSH host keys, `~/.aws/credentials`, `~/.kube/config`, gcloud and Azure credential caches, `~/.docker/config.json`, `.netrc`, `.pgpass`, `.npmrc`, `.pypirc`, `.git-credentials`, `~/.gnupg`, `.env` files (sample files such as `.env.example` excepted), `/etc/shadow`, and any file whose content contains a private key. Commands still run: listing `~/.ssh` or printing a public key fingerprint is not blocked because it names a key file such as `id_rsa`, and its output passes through both layers above.

**Placeholders cannot be restored.** The device refuses commands, file edits and new files that contain a `<redacted:` placeholder; the original file is left unchanged. The approval AI also sees actions with credential values hidden. Identical placeholders do not mean identical values, and when a decision depends on a hidden value, the approval AI denies the action and says why.

**Secrets you enter.** Recognizable credentials you provide in a message or a question answer, and values entered with **Insert secret**, become `<secret:…>` placeholders: conversations, model requests and approval content contain only the placeholder, and the real value is stored encrypted by the signaling service. A placeholder works only in a non-interactive bash, sh or PowerShell command; such commands always need approval and never run directly through command templates or no-review mode. After approval, the real value is sent to the device only over an encrypted or local connection, the device passes it to the command through an environment variable, and real values in the output are replaced with placeholders before it is returned. This read-back protection is best effort: encoded or transformed values may not be recognized. See [Use secrets in commands](/features/agent-secrets#owner-secrets) for usage and limits.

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

## Model Agnostic

Wire protocols are isolated behind adapters on the central brain (OpenAI-compatible chat completions and Anthropic Messages). Adding a provider means adding an adapter — the orchestrator does not change.

Provider reasoning required for tool-call continuity is stored only as an opaque, source-bound replay envelope. It is never exposed in transcript DTOs, audit content, content-safety prompts, or logs. If replay is unavailable or belongs to a different endpoint/protocol/model revision, the complete affected tool group is omitted from the model-facing context rather than reconstructed or partially sent; the user-visible conversation remains intact.

## AI Interaction Disclosure

The device page and remote terminal open the same single-device AI Agent interface. AI can make mistakes. Review replies and action requests carefully.

## AI-Generated Content Marking

AI-generated output carries machine-readable provenance on its wire frame and a visible "AI-generated" marking in the UI. The marking is driven by the content being AI-generated, not by the provenance metadata being present, so a missing or stripped provenance never downgrades content to "not AI" (fail-closed). Provenance, when known, records which model produced the content and when.

This covers every surface that shows model text: agent replies, the inline command completion, and the provider connectivity-test reply snippet. A model-generated command suggestion is a novel output, not an assistive edit of what you typed, so it is marked; the completion's zero-latency local guess from your own recent history is not AI and is not marked.

## Continuing after approval

Resuming after approval keeps other actively authorized tools available so prerequisites, such as creating a file before executing it, can complete first. Exact-input grants still require the approved arguments; every dispatch still validates scope, expiry, and remaining uses.

## Skill assets and workspace materialization

Skill packages validate binary assets against a static allowlist (common images, fonts, and documents) using both filename extensions and magic-byte header checks; packages containing executables, shared libraries, WASM modules, installers, unsupported binaries, or disguised headers are rejected as a whole on import. Binary assets remain stored outside the model prompt context. Writing a skill package to a device (`skill_materialize_bundle`) is handled strictly through the sealed Computer Action file write pipeline: the central host stages bounded payload chunks under an explicit confirmation grant and sealed SHA-256 digest before dispatching the action, and the device worker verifies the assembled digest once, rejects path traversal or symlink escapes, writes non-executable files into a newly created unique subdirectory under the conversation-approved folder without overwriting existing files, and returns an opaque directory reference.

## AI Agent prompt caching

The agent places fixed instructions and bounded tool definitions before history, followed by current authorization, directories, clock and capability state. Runtime snapshots do not accumulate in the conversation. Image replacement, attachment-read projection and context compression keep their existing rules. A tool definition may remain visible after its grant is exhausted; every invocation still checks current permissions, resource scope and readiness and reserves its own use. Visibility is not authorization.

Anthropic Messages model settings offer **Prompt cache**. The default adds no cache parameters and leaves provider behavior unchanged. Enable explicit hints only after verifying content-block caching on the target gateway. History caching is off by default. The equivalent advanced option is below; `prompt_cache` is application configuration and is not forwarded as a request field:

```json
{"prompt_cache":{"mode":"anthropic_explicit","cache_history":false}}
```

Explicit hints mark static content. With history enabled, the additional breakpoint ends before runtime state. Cache writes can cost extra, providers may retain cached input, and hits are not guaranteed. Reverify and reenable history after changing the connection, model or thinking configuration. The agent does not enable beta protocols, rewrite thinking replay or retry arbitrary HTTP 400 errors under another protocol.

Only bounded keyed digests and boundary positions are retained locally, not another copy of request bodies. Missing or invalid metadata affects optimization only. Cached tokens still occupy the context budget. OpenAI / DeepSeek cache reads are subtracted once from total input; Anthropic cache reads and writes are separate. Inconsistent provider accounting is unknown rather than a fabricated zero charge. Locally observed common prefixes are not measurements of actual provider cache-hit tokens.

## Remote desktop agent security

- **Content-safety mode boundary**: Centralized content safety is provided by enterprise Manager. Open-source `signal` runs with `ContentSafetyMode::Disabled` and does not include distributed moderation queues, a safety model, or admin pages. On Manager, tool calls remain gated by synchronous safety checks; plain-text asynchronous post-review uses post-hoc retraction and TTS stop rather than guaranteeing zero leakage, completed settled charges stand with no reversal, and unsettled speculative aborts release holds.
- **Approval and action scope.** Personal conversations on your own device use AI approval by default. Skipping individual approvals requires explicit confirmation and remains subject to current host and device policies. The device settings `unattended_desktop_actions` and `unattended_output_input` are independent of `exec_enabled`. Explain-only scope restricts device actions for the conversation, including resumed and delegated actions. Pause and emergency stop apply to the remote connection. Resuming cannot replay invalidated actions.
- **Single-frame access.** The remote connection and permission to use a frame are checked separately. Capture creates a local preview. Sending uploads one JPEG of up to 400,000 bytes to `POST /api/desktop-assistance/frame`. Capture a fresh frame after a display change, expiry or revocation. Text input does not require a frame permit.
- **Five-tier human preemption and emergency stop**: Pointer movement alone does not preempt the AI (briefly suppressed during atomic cursor steps); click, drag, scroll, or key press invalidates conflicting actions immediately; unprivileged local/remote pause blocks new actions; double-press `Esc` or local emergency stop cancels linked foreground input, background input, and cancellable commands; lock screen or sensitive windows revoke observation.
- **3×3 platform lock-screen and privacy layering**: Windows, macOS, and Linux (GNOME Wayland) across Default, DeskServer, and ServiceDaemon enforce fail-closed lock-screen denial and sensitive-window revocation (`SensitiveContentDetected`). Active screenshots scan visible top-level windows and redact sensitive windows into an isolated output buffer without modifying the encoder's shared frame. When reliable window enumeration is unavailable (such as Linux GNOME Wayland), active screenshots fail closed (blocked or fully covered).
- **Read-only local annotation isolation**: Signaling `665` / `666` carries only host-approved, read-only annotations bound to the owner's live remote-desktop session and never reuses the whiteboard channel.
