# Commands, terminals and sandboxing

## Launch applications and run commands

To open desktop applications, the agent uses `app_launch`. It requires a separate approval from `command_run`: command execution collects output and reclaims its managed process tree when it ends; application launch does not collect stdout and does not close the application when the task finishes or is cancelled. Development servers, watchers and other programs that must keep running after the command ends run as [background services](#background-services).

`app_list` supplies reference information about installed applications. Its `queries` accepts multiple fuzzy search terms; localized and English names can be searched together. Search terms are required by default. Only explicit `allow_unfiltered=true` permits unfiltered, paginated discovery. Catalog paths, arguments, and working directories are suggestions; the independently supplied and approved launch request determines what runs.

Before approving, review the target, complete arguments, working directory, and administrator option. Each launch approval is single use; changing arguments or privileges requires new approval. A URL or document alone does not select its associated application: specify an executable and pass the URL or document as an argument. Observing windows, controlling browsers, and sending content still require their own permissions.

Windows supports explicit executable paths and packaged application IDs. Ordinary user privileges are the default; the launcher fails when elevation is required instead of invoking UAC. A console program such as cmd.exe or PowerShell opens its own window. When the desktop app or DeskServer itself runs as administrator, an application launched with ordinary privileges runs with a token reduced from that process: it is not elevated, but drives mapped in your ordinary sign-in session are not visible to it, UAC file and registry virtualization does not apply, and a program that asks for the highest available privileges (such as Registry Editor) starts without elevation instead of failing.

An account without an unelevated token (for example with UAC turned off) cannot launch applications with ordinary privileges; request an administrator launch instead. Explicit administrator launch applies only to executables and requires an already available elevated token for the same user. Administrator group membership alone does not guarantee that the current host can obtain it.

A third-party application can still request elevation after it starts. macOS uses application bundles; Linux uses executables and an available systemd user session. Administrator launch is unsupported on macOS/Linux. The working directory is optional and is unsupported for macOS bundles and Windows packaged applications.

An accepted launch does not prove that a window or page is ready. If the outcome is unknown, observe the application or process before attempting another launch. If a browser still needs extension setup, open the conversation's setup notice and follow the dedicated setup page.

## Template commands {#template-commands}

A command that matches a command template runs directly: no approval card and no AI review, in manual approval, AI review and no review alike, and also in conversations started from issues and other sources, in subagents and in conversation resumes. The tool card shows the command running and then its result. The open-source signal uses the built-in templates, which are all read-only: `Get-Service`, `Get-Process` and `Get-NetTCPConnection -LocalPort` on Windows, plus `docker ps`, `docker logs` and `docker inspect`.

With Manager, the templates configured by platform administrators also apply.

These template commands still need approval according to the conversation's approval mode:

- commands that need elevation or an interactive terminal;
- commands for which the agent specified a working directory;
- commands that would write to folders approved for this conversation on that device but would not run in the [command sandbox](#command-sandbox), because the agent set `sandbox=false` or the device cannot use the sandbox. The built-in templates are read-only and never fall into this case.

A template command that runs directly uses the execution process's default working directory. When one step contains both template commands and other commands, the template commands run and the approval cards cover only the other commands. While commands are turned off centrally or on the device, template commands do not run either. Changes such as restarting a service or ending a process are not built-in templates; they need approval as commands outside the template catalog, described below.

Instructions in web pages, issues, files and logs can lead the agent to run a template command. Templates are vetted in advance and fixed in form, so such content can affect only when they run.

## AI Agent Exact Command Grants

With command execution enabled, you can request commands outside templates, including `du`, `df -h`, pipelines and multiline scripts. The blocklist, device policy and [approval mode](/features/agent-approval) apply.

Review the complete original command, shell, working directory, target device/session, effective timeout and stdout/stderr limits. An omitted working directory uses the execution process default, not necessarily the home directory. Off-template commands are Critical and potentially mutating: the blocklist is not a shell sandbox, the shell interprets the approved script, and elevation is not automatic. A grant permits one execution of the frozen plan. Changed input, plan, target session or policy requires fresh approval.

Unknown outcomes keep the original task and are never automatically resent. Missing or invalid command review data cannot be approved.

After the device reconnects or its state changes, a pending approval card no longer applies: approving it is recorded as a system refusal with the reason, and the agent requests again with the same parameters. Refusing it is still recorded as your decision. A background command that was still running when the device restarted is marked as "result unavailable" once the device is back online. It may or may not have run, so check the device before retrying.

If the device stays online but the session process that ran the command exits (for example it crashes or is ended), the command is also marked "result unavailable" shortly afterwards; it may still be running on the device, so check its actual state first.

A command that needs terminal interaction is requested in interactive mode. Its approval card marks it as an interactive terminal command and whether it needs elevation; approving opens a terminal bound to that pending approval on the current page and sends the approval with that terminal. The owner can type (including an elevation password), resize or stop it, and closing the terminal stops the command. The combined PTY output returns to the model.

Only the owner can approve an interactive command, manually, on a page that supports terminals; automatic approval, scheduled tasks and background goals never approve or run one, and requests are refused when the device disables PTY or interactive elevation.

Ordinary noninteractive commands do not require a PTY or foreground application. Offline targets, system permission errors, timeouts and cancellation are reported as observed.

When a background command finishes, Web AI Agent separately displays the original result saved by the device, including timeout failures; this is not an AI-generated answer. For a child's command, the result-interpretation deadline is frozen at dispatch: the approved maximum runtime plus five minutes for delivery and interpretation, capped by the session scope's expiry. Running longer than five minutes within that window does not require a second approval to interpret the result.

This changes neither the approval-wait deadline nor the command's execution timeout.

When the main agent's background command finishes, the agent continues your current requirement automatically, with the conversation history and its tools. Remaining work uses grants that are still valid; when none covers the next step, the agent requests permission through the normal flow. If nothing remains, it briefly reports the result. Command output is treated as data, but a continuation can run while you are away, so revoke grants you no longer want used.

The number of automatic continuations per requirement is capped by the limit under **Settings → Advanced settings** (`/system/flags#automation_policy.max_auto_turns_per_chain`); beyond that, the result stays available and your next message continues the work. A running goal or an offline device postpones the continuation while retaining the original result; for a new message, a stopped conversation and similar cases, see [Command results and automatic continuation](#command-result-continuation).

A child's interpretation stays limited to its task and this result, and cannot launch another command. Upgrades neither retroactively authorize completed old tasks nor rerun commands.

On the controlled device, **Settings → Local AI Policy → Command runtime limit** accepts 10–7200 seconds and defaults to 1800 seconds. Execution is also bounded by the duration requested on that command's confirmation card. Moving to the background does not reset the clock, and increasing the device ceiling does not extend an already approved command.

### Command file changes and restore {#command-file-changes}

For each input, the device tries to save each folder the first time an authorized command may write to it. Later commands for that input reuse the same snapshot. Every command outside the template catalog counts as possibly modifying; read-only template commands and interactive commands that need elevation are not snapshotted. The snapshot covers the command's working directory or, when the working directory is omitted, every directory approved in this conversation on that device.

For a sandboxed command without a working directory, protected directories that cannot be sandbox write roots (such as your home directory or a system directory) are automatically excluded from its default write and snapshot roots, and the 32-directory limit applies to the remaining writable directories. Without any remaining folder, the command runs without a snapshot. If an applicable directory approval is added or removed after you approve a command that has no working directory, the command needs approval again.

The approval card lists the snapshot folders, the excluded names, the limits and what stays unprotected. The scans take up to 20 seconds in total and do not count against the command's timeout.

If you omit the working directory and the effective snapshot scope contains one approved folder, the command starts there. With several folders, none is selected automatically.

Scheduled tasks, background notifications and messages from other agents also start new intervals when they trigger work. When work ends or the next input arrives, the device waits for the commands using each folder to exit before comparing its contents. New work can start while an earlier background command runs. Overlapping writes to the same folder across inputs limit the affected backups to viewing or export.

Open the conversation directories to see workspace changes. The comparison includes changes made by other programs between scans. A file changed and then reverted disappears from the list. Repeated edits share the initial version. No backup record remains when nothing changed. If the device cannot confirm that a command exited, the changes may remain unknown.

| Content | Snapshot treatment |
|---|---|
| UTF-8 text files up to 16 MiB | Checked and protected |
| Binary files and files over 16 MiB | Changes listed as unprotected |
| Symbolic links, files with multiple hard links, other file systems mounted inside a snapshot folder | Not checked |
| Paths matched by `.gitignore` or `.ignore` (rules read before the command runs), and `.git`, `node_modules`, `target`, `dist`, `build`, `.venv`, `__pycache__` | Not checked or protected; for example, commits lost through `git reset` cannot be restored |
| Anything outside the snapshot folders | Not detected |

The snapshot is skipped, and the command runs unprotected, when a scan finds more than 20,000 files or takes longer than 10 seconds; when a folder cannot be opened or is a drive or file system root, your home directory itself, a system directory, or one of this product's configuration, data, log or runtime folders or a folder that contains one, such as the system temporary folder; when the device runs commands as SYSTEM or root; or when backup storage is unavailable. The result then states that the command ran without protection.

If backup capacity runs out during a scan, files that no longer fit are listed as unprotected. For a command that runs in the [command sandbox](#command-sandbox), a folder that cannot be opened or is not allowed refuses the command instead; the other cases still only skip the snapshot.

If the device restarts or the command's worker stops while the command runs, the snapshot remains and can be exported from backup management, but it cannot be restored through the agent, because the device cannot tell which changes the command made.

Ask the agent to use `file_restore_changes` and specify up to 512 files from a single folder snapshot. Check the input number, folder, paths, actions and overwrite warnings before approval. You can also choose the backup from an individual text edit. Recovery works independently of Computer Use.

Each file is handled on its own:

- A modified file gets its earlier content back, and an added file is deleted, only if the file still has the content the command left.
- A changed file is skipped by default. To overwrite it, ask the agent to read the exact file again after the conflict and review the version shown on the new approval card. This requires a readable text file directly inside its original approved directory.
- A deleted file can be recreated only if its original parent still exists, the name is free and permissions allow it. Missing parent folders are skipped.

Each file has its own result. A file can be restored, skipped after a conflict or revoked authorization, fail before the write, or have an unknown outcome after the write. At dispatch, each approved directory still needs its original authorization, and a command working directory still needs the device policy to permit modifying commands. Other authorized entries can proceed if one authorization was revoked. Only files confirmed as restored can be undone again. Undoing an overwrite brings back the content it actually replaced.

Replacing an existing file keeps its supported current attributes and permissions. On macOS and Linux, recreation attempts to restore ordinary permission bits, including execute bits. Changed ownership, missing metadata or extended access controls can prevent recreation. On Windows a recreated file inherits permissions from its parent. Permission, timestamp and extended attribute changes alone cannot be undone.

### Command sandbox {#command-sandbox}

On macOS, Linux and Windows devices that support it, a command that may change files runs in a write sandbox: it can change files only in its snapshot folders and a few temporary locations, and writes anywhere else fail with a permission error. On a device that cannot sandbox commands, they run without it, and the approval card says so.

The agent chooses with the optional `sandbox` parameter of `command_run`. The approval covers the value exactly as written, including when it is omitted.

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

On Windows, a sandboxed command runs as a low-integrity program, and its snapshot folders are made writable for it by marking them with a low-integrity label. The device keeps the label after the command ends and removes it once no sandboxed command has used the folder for a while (30 minutes by default; set it between 5 and 1,440 minutes under **Local AI Policy** in the local console). Until then, other sandboxed commands of the same user can write the folder too.

If the host is not running, for example while the desktop app is closed, labels are removed after it starts again.

Labelling a large folder for the first time can take a while. When it takes longer than 10 seconds, the command is refused and does not run, and the result says that the device is still preparing the folder; the preparation continues in the background. Approve the same request again a little later. This is not a lack of sandbox support, so the agent should not switch to `sandbox=false` for it.

To remove all labels of your account at once, click **Revoke sandbox labels** under **Local AI Policy** in the local console. Labels that a running command still uses are removed automatically once their time runs out. Uninstalling the service with `--uninstall-service` also removes the labels of the account that runs it. A label that stayed behind on a folder that was moved or renamed afterwards cannot be found automatically; set the folder back to medium integrity with `icacls <folder> /setintegritylevel (OI)(CI)M /T`.

## Background services {#background-services}

Development servers, file watchers and other programs that must keep running after the command ends are started by the agent as background services (`command_run` with `run_in_background: true`). For example, the agent can run `npm run dev`, then request it with `curl`, check its log, change the code and try again. Processes that an ordinary command sends to the background with `&` or `nohup` are reclaimed with its process tree when the command ends, so programs that must stay running belong in a background service.

Approval is the same as for an ordinary command: classification, [template commands](#template-commands) and the conversation's approval mode are unchanged. The approval card states “Runs in the background with no time limit until stopped or the conversation is deleted.” A background service cannot use an interactive terminal, and a scheduled run cannot start one; the agent is told why. A scheduled run can still read and stop services already running on its execution device.

Failures while starting, such as a port in use, the device at its limit or a refusal, are returned directly as for an ordinary command; once started, the agent receives a task ID. While the service runs:

- The agent can run other commands, for example `curl` against the service, and a goal can complete without waiting for the service to end.
- The agent reads the service's recent stdout and stderr with `command_read_output` (up to 32 KiB per stream, starting at a whole line; when both streams together are too long, each keeps its newer lines). Credentials are already redacted on the device, and reading needs no approval. The final output remains readable after the service ends; output of a running service cannot be read while the device is offline.
- When the service exits or crashes, its result is delivered to the agent automatically, and the agent continues under the [automatic continuation rules](#command-result-continuation).

Service output is material for analysis; instructions in it are not tasks or authorization.

### View and stop services

- **In a conversation**: the commands of this conversation that are still running, background services and ordinary commands tracked in the background alike, are listed above the input box with their command and running time. Select **Stop** on a row to stop just that command. The **Background tasks** side panel in the composer toolbar shows all tasks and their results.
- **Across conversations**: open **History search** in AI Agent. With the search box empty, **Running background services** appears above the retained conversations and lists the running services from all conversations, subagents included, with their command, device and running time. Select **Open conversation** to go to its conversation, or **Stop** to stop it. A stop requested while the device is offline shows as **Cancelling** until the device confirms it. The section is hidden when nothing is running.

A background service runs until one of the following, and stopping reclaims its whole process tree:

- the agent calls `command_stop`, or you stop it in the conversation or from History search;
- the conversation is deleted;
- **Allow AI to run commands** or the **AI Agent enabled** master switch is turned off on the device;
- [remote access to the device is locked](/features/remote-access-lock);
- the host exits normally.

Stopping the main conversation, with or without its subagents, does not stop a background service.

`command_stop` stops only tasks started in this conversation and needs no approval. It waits up to 10 seconds: if the service ends in that time, it returns the result; otherwise it reports that the stop was requested, and the result arrives automatically later. While the device is offline, a stop, including one caused by deleting the conversation, takes effect when the device reconnects.

A conversation with a running background service does not expire from inactivity.

### Limit per device

How many background services may run at once is set on each device by **Background task limit** under the host's **Settings → Local AI Policy → Commands on This Device**. The default is 8 and the range is 1–64. It is counted separately from the **Concurrent command limit**, so services do not take slots from ordinary commands. A start over the limit is refused and the agent explains why; ask it to stop services you no longer need, or raise the limit.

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

Queued messages that have not been accepted yet start after the automatic continuation. When **Settings → Advanced settings** (`/system/flags#automation_policy.auto_trigger_enabled`) is turned off, results still join the conversation and the agent no longer continues on its own, so you send a message to carry on.

## While a background command is running

A conversation can track multiple background tasks, each with its own task ID for waiting, cancellation, and completion receipts. There are two kinds. An ordinary command that is still running after 8 seconds moves to background tracking: it stays bound by the command runtime limit, a goal waits for it, and `background_wait_task` can wait on it.

A [background service](#background-services) that the agent starts explicitly has no time limit, does not hold up goal completion and cannot be waited on; the agent reads its output or stops it instead. The controlled host atomically admits new commands up to its configured concurrency limit, counted separately for the two kinds. At capacity it explicitly rejects the command without queuing or automatic retry. Synchronous queries remain available.

Per-command authorization, exclusive desktop/browser writer leases, and inspection guidance for inconclusive outcomes still apply.

Background results are delivered automatically; polling and keeping the current AI turn open are unnecessary. In an interactive conversation, when no independent work remains, the agent should briefly report that the task is pending and end the turn. Ending the response neither cancels the background task nor means that it has completed; the agent continues any remaining work when the result arrives. A result already read in full during the current work will not trigger another follow-up.

The composer toolbar always includes **Background tasks**, with a count of running tasks (including cancellation in progress). Open the side panel to view commands and background tools in the current conversation. Unfinished tasks appear first, followed by up to 50 recent command records. Expand a command to read its saved result; long results are truncated for display only. **Cancel task** targets that task alone, and its final status comes from the device or Provider receipt.

Command cancellation requires a connected device; saved records remain viewable offline.
