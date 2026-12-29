# Skills and issues

## Skills

A skill is reusable guidance the agent loads when a task calls for it, such as issue analysis steps or a deployment checklist. Skills grant no permission: the actions they ask for follow the conversation's approvals, and they never override your current request.

| Source | Where to manage | Used for |
|---|---|---|
| Bundled, for example issue analysis | **Settings → Platform skills**, view and enable or disable | All work |
| Platform | **Settings → Platform skills** | All work, including issue subscriptions |
| Personal | **+ → Manage → My skills** in the agent, or written by the agent with approval | Work you assign directly |

The standalone server has one local account, which manages both platform and personal skills.

Type `/` in the main composer to invoke enabled bundled, platform, or personal skills directly (up to 4 per message) and supply optional arguments (up to 4096 bytes each, guided by `argument-hint`). Arguments expand `$ARGUMENTS` and `$1`–`$9` in a single pass when present, or append at the end as user-provided data; shell-like markers such as `` !`command` `` inside skill instructions never run without normal conversation approval.

Skills with `disable-model-invocation: true` stay hidden from automatic model selection and require explicit `/` invocation, while `user-invocable: false` excludes a skill from the `/` list and explicit invocation (without falling back to lower-priority scopes).

To import, click **Import**, choose a `.zip` or `.skill` archive (including nested layouts or multi-skill archives where you can pick one or more skills) or paste `SKILL.md` ([Agent Skills open standard](https://agentskills.io/specification)), keep **Scan with AI for security issues** on and click **Check**, then **Save** (or **Save anyway** after reviewing findings or credential-example warnings).

Up to 256 text files per skill (up to 256 KiB each, 4 MiB unpacked text) and safe static binary assets such as images, fonts, and document templates (up to 4 MiB each, 12 MiB total assets, 128 files; 10 MiB archive limit) are saved, while archives with executables, shared libraries, installers, WASM modules, or disguised headers are rejected as a whole and VCS/build directories are skipped. Online editing allows toggling which existing binary assets to retain.

Nested `metadata`, `compatibility` lists, `disable-model-invocation`, `user-invocable`, `argument-hint`, `when_to_use`, and `context` are preserved in skill details; packages with real credentials are rejected while documentation placeholder examples trigger a confirmation warning and local paths are allowed. The scan uses the approval model in `[approval_gateway]` and is unavailable when that model is disabled. Each save creates a new version; the latest 10 can be viewed with their assets and changes.

You can ask the agent to save what it learned as a personal skill. Its proposal shows as a card in the conversation and is decided by the conversation's approval mode: AI review by default, otherwise you approve or reject on the card. Once it is decided, the card is removed and the agent's proposal shows the result. The turn ends when the proposal is submitted, and the agent continues once it is decided; new messages you send meanwhile wait in the queue, and Stop withdraws the proposal.

The agent can turn lessons from device checks or screenshots into reusable steps for a personal skill. Check the instructions, scripts and files for private details, device identifiers and credentials. The system blocks recognized credentials. AI review checks the proposed content as part of the same decision. When reviewing an update yourself, expand the full content below the changes to check retained files before approving.

You can also ask the agent to disable or delete a skill it wrote, with the same approval; skills you imported or edited are not included. A disabled skill can be enabled again, while deletion cannot be undone. Your own requests can propose, including the agent continuing one after a permission decision, a command or task result, a subagent report, or your answer to its questions; so can subagents you delegate directly. Continuations after a skill, scheduled task or directory decision and temporary conversations cannot.

Misleading text in pages, issues, files, or logs could be written into a skill, so review AI-written skills in **My skills**.

The issue analysis skill helps organize reproduction conditions, select suitable authorized devices, distinguish reports from observations, and prepare a supported reply. For example: “Analyze this issue, reproduce it on a suitable macOS device, and check for a regression on Linux.” Automatic issue replies use only bundled skills.

Scripts and reference files are saved as readable material on the server. To run a single script (up to 64 KiB), the agent writes it unchanged into an approved directory and runs it, each step with its normal approval. When multiple skill files or binary assets are needed on the device, the agent can request writing the selected skill package into a new non-overwriting, non-executable subdirectory (`.skill-bundles/<name>-v<version>-...`) under a conversation-approved directory, presenting the bundle digest and counts for one-shot approval.

The agent can reuse instructions from an ordinary skill in the same conversation. Publishing an update leaves the loaded instructions in place. To switch, select the skill again or say “Reload disk-usage and continue with the new version.” The most recent successful load takes precedence. If the load fails, the previous instructions still apply while available.

Arguments and reference files apply only to the current request. You may need to reload the skill if earlier instructions leave the context window or the files no longer match the loaded version.

The **Skills** row in context usage shows the context share; loaded skill content is limited to 192 KiB per request.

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

## Present data with OpenUI

Ask the agent for the chart you want. Chat supports charts, follow-up buttons and short forms by default. The agent loads the built-in `openui` instructions on demand and can reuse them on follow-ups while they remain in context. You don’t need to select the skill again. Plotting numbers you provide requires no device. For device readings, specify the device and metric.

On the web, desktop, Android and iOS, the first column stays in view as you scroll across a wide table. The headings stay visible as you scroll down the table. Filter processes by name or PID and select a column heading to sort. Device samples show CPU usage to two decimal places and changes in percentage points. Memory values use automatically selected units. Sorting uses the original values.
