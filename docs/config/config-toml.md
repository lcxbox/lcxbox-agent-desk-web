# config.toml Reference

Server settings use a startup-mode-independent platform default: `%ProgramData%\LCXBOX Agent Desk\config\config.toml` on Windows, `XDG_CONFIG_HOME/lcxbox-agent-desk/config.toml` (or `~/.config/lcxbox-agent-desk/config.toml`) for a non-root Linux user, `/etc/lcxbox-agent-desk/config.toml` for Linux root, and `~/Library/Application Support/com.lcxbox.agent-desk/config/config.toml` on macOS. `-c, --config-file-path <PATH>` explicitly selects another profile; services and LaunchAgents inherit it only when it was explicitly supplied.

## Edit settings in the console {#advanced-settings}

Sign in as the device administrator and open **System settings → Advanced settings** (`/system/flags`). Settings are grouped by module. For example, `security` includes remote control and terminal permissions. Search by module, setting name or configuration key and edit the value in its row. The advanced view shares its configuration with the individual settings pages.

Selecting an option submits it immediately. For numbers and single-line text, press Enter or select **Save**. For lists and multi-line text, select **Save**. Press Esc to discard the draft in that row. Filtering preserves drafts. You can cancel navigation to keep editing. Review the prompt before confirming changes to permissions or credentials.

- Turn on **Customized only** to see optional settings you have set and ordinary settings that differ from their defaults. Read-only information and live system status are excluded.
- For settings that follow a default, an explicit choice counts even if it matches that default. For example, the Manager connection is on by default. Choosing **On** still counts as a customization. Select **Default** or use the reset button to clear the override. Ordinary settings such as the listening port leave the filtered list when you restore their default values.
- Turn on **Show settings for other roles** to check when settings apply. Grayed-out entries show only their descriptions. Changing modes preserves the original settings.
- To edit `config.toml` directly, stop the service, save the file and restart. Omit an optional key to follow its default.
- The root-level `enable_d3d_debug` switch enables D3D debugging for Windows DXGI capture. It defaults to off. Place it before the first section and restart the host or service after changing it.

## System `[system]`

- `enable_ipv6` — whether to enable IPv6 probing and dual-stack binding.
- `port` — server listening port.
- `listen_addr_ipv4` — IPv4 listening address. When set to `127.0.0.1` with default `listen_addr_ipv6 = "::"`, the server binds loopback-only on both families (`127.0.0.1` and `[::1]`) instead of widening to wildcard exposure.
- `listen_addr_ipv6` — IPv6 listening address. When `listen_addr_ipv4 = "0.0.0.0"` and this is set to `"::1"`, an unavailable IPv6 stack degrades safely to `127.0.0.1`; an explicit non-loopback unicast IPv6 address refuses startup if IPv6 is unavailable.
- `signaling_url` — URL of a standalone signaling server to connect out to (leave empty to use only the embedded signaling server). The host trusts this server as its central: it can start remote desktop, terminal, and AI operations on the host, so set only a server you control. Put a manager in `manager_url`, not here.
- `signaling_token` — node access token for the remote signaling server (passed as `?token=` on the signaling WebSocket).
- `manager_url` — URL of an enterprise manager's signaling endpoint to connect out to.
- `manager_api_token` — access token for the manager (passed as `?token=` on the manager signaling WebSocket).
- `manager_enabled` defaults to on. The host needs a manager address and a valid token to connect. Turning it off disconnects the link and keeps both values. Reset it to follow the application default. Only the host can change this setting.
- `auto_start` controls launch at login in `default` mode. On Windows and Linux the default leaves the existing startup entry unchanged. Choose off to remove it. macOS shows the current LaunchAgent state.
- `webrtc_ice_disconnected_timeout_secs` and `webrtc_ice_failed_timeout_secs` default to 5 and 15 seconds respectively. The first is the wait before ICE reports a disconnect, the second the additional wait before failure. Enter positive whole seconds. New connections use these values. A short combined timeout can also prevent initial connections.
- `worker_heartbeat_watchdog_enabled` and `worker_heartbeat_timeout_secs` apply only in `service-daemon`. Monitoring is on by default with a 30-second timeout. Checks run every 5 seconds and pick up changes on the next check. Use a timeout greater than 5 seconds. Turning off monitoring preserves the timeout.
- `require_secure_signaling` — whether this host refuses to dial a **public** signaling server / manager over a plaintext scheme (`ws://` / `http://`). Leave unset (or `true`, the secure default) to enforce; set to `false` only as a deliberate escape hatch for a trusted-network deployment that runs a public endpoint without TLS. Loopback and private / LAN targets (a self-hosted signaling server on `192.168.x.x`, `127.0.0.1`, etc.) are always reachable over plaintext regardless of this switch, and the cloud-metadata address range is always blocked. Enforcement runs at connect time on the resolved IP, so a domain that resolves to a public address cannot bypass it. Toggled from the **Desk Connection** settings page. An omitted field fails secure to `true`.

> When the manager fatally rejects this host's registration (its device limit is reached, or the host has no device identity), the desk-server pauses auto-reconnect and the **Desk Connection** settings page shows a banner explaining why, with a **Retry registration** button. Free a device slot from a control end, then retry.

- `local_signaling_token` — auto-generated, persisted token used by the local desk server (and other hosts) to authenticate with the co-located signaling server. Do not set by hand; it is a credential and is masked in logs.

### Control ancestry {#ui-ancestors}

On the host, open **System settings → Advanced settings → Computer Use**. Changes apply to the next inspection. Counting starts at the immediate parent and includes unnamed layers. The query's `max_depth` independently limits the search down the tree.

| `[system]` key | Default | Integer range | Purpose |
|---|---:|---:|---|
| `max_ancestor_depth` | 16 | 0–32 | Maximum levels to look up. Set to 0 to omit extra paths and containers |
| `max_ancestor_labels` | 4 | 0–8 | Maximum number of nearby non-sensitive names. Set to 0 to hide name paths |
| `max_context_ancestors` | 2 | 0–3 | Maximum extra containers per path for follow-up queries. Set to 0 to omit them |

For example, with labels set to 0 and containers set to 2, a text field can still show its enclosing dialog. Matching controls take priority when space is limited. Parent and child controls returned by the query keep their relationships even when all extra context is off.

### Control state checks {#ui-readback}

On a Windows, macOS or Linux host, open **System settings → Advanced settings → Computer Use**. Saved changes apply to newly dispatched batches. Queued and running batches keep their original settings. These options are unavailable in signaling-only mode.

After setting a value, toggling a switch, focusing a control or selecting an item, the device checks that control immediately. It rechecks only a definite mismatch. The interval doubles each time. With the defaults, the device can check again about 50, 150 and 350 ms after the action. It stops as soon as the state matches and skips missed checks.

| `[system]` key | Default | Integer range | Purpose |
| --- | ---: | ---: | --- |
| `ui_readback_initial_delay_ms` | 50 | 10–200 | Delay before the first recheck in milliseconds |
| `ui_readback_retries` | 3 | 0–4 | Maximum rechecks per step |
| `ui_readback_batch_budget_ms` | 1000 | 0–3000 | Time shared across the batch for waiting and rechecking, in milliseconds |

Setting either the count or budget to 0 keeps the immediate check. The device starts no further rechecks once the budget runs out. A read already in progress may finish later. The console rejects out-of-range values. For a valid integer outside the range in a manually edited file, the console flags the setting as invalid and the device uses its default. See [how to interpret the result](../features/agent-apps.md#ui-checks).

### Telemetry consent

An unset `telemetry_consent` means no decision has been made. Telemetry stays off. Choose either consent or decline directly. Restart the relevant server, daemon and worker processes for the saved choice to take effect.

Telemetry is exported only when consent is given **and** an OTLP collector is
configured through the standard `OTEL_EXPORTER_OTLP_ENDPOINT` variable (or its
traces/metrics variants) in the process environment. With consent but no
collector, the host exports nothing and logs a single notice at startup.

### Local remote-access presentation

<code>host_access_indicator_enabled</code> controls whether the Tauri host shows
its persistent remote-access card, activity tray badge and first-session
notification. It defaults to <code>true</code>. Turning it off only hides these
indicators; it does not change approvals, permissions or established sessions.
This host-local preference is not remotely configurable by manager. See
[Remote Access Indicator](/features/host-access-indicator).

### Setup wizard

<code>setup_wizard_visited</code> (<code>bool</code>, default <code>false</code>)
records whether the post-login <strong>Setup Wizard</strong> prompt has already
been opened or dismissed. It is stored under <code>[system]</code> in
<code>config.toml</code> so rebuilding the runtime SQLite database does not
re-trigger the prompt.

## Log `[log]`

- `log_level` — logging level (`error`, `warn`, `info`, `debug`, `trace`).
- `traceback` — whether to enable Rust error backtraces.
- `log_retention_days` — log retention in days (default `7`). `0` disables cleanup.
- `log_cleanup_threshold_percent` — disk-usage threshold that triggers cleanup (default `90`). Once the disk is fuller than this, rolled files inside the retention window are deleted oldest-first until usage drops back under it; today's and yesterday's files are always kept, because an appender may still hold them open. `0` disables this stage, leaving retention as the only criterion.
- `log_cleanup_interval_hours` — interval in hours for the cleanup task (default `12`). `0` disables cleanup.
- `tokio_console_enabled` defaults to off and requires a `tokio_unstable` build. Enabling it starts a loopback debug listener on restart and may affect performance.

Cleanup covers every component's rolled files in the log directory
(`desk-server.log.<date>`, `desk-daemon.log.<date>`, `desk-worker.log.<date>`,
`desk-tauri.log.<date>`); files that belong to other
programs sharing the directory are left alone. On Windows, session workers and
the tray shell run as each signed-in user and write one file per user,
named with the user's SID (`desk-worker-<SID>.log.<date>`,
`desk-tauri-<SID>.log.<date>`); the service and the sign-in screen worker run
as SYSTEM and keep the plain names. A process that cannot open its log file
keeps running without a file log and records why. Every file carries a date suffix,
including the one being written right now — retention is measured from it, so the
live file is never removed. Roll dates are UTC.

Logging never blocks the service: stdout and the log file are both written
through a dedicated writer thread behind a bounded, lossy queue. If a sink stops
draining — a full or hung disk, a console that stopped servicing writes for an
inactive desktop — records are dropped rather than backpressured onto the caller,
so capture, input injection and signaling keep running.

The sweep runs in the process that owns the log directory: the daemon, or the
server in a portable / signaling-only run. Session workers never sweep — they are short-lived and hold a startup snapshot of the
settings, so a change to the values above would not reach them.

## User `[user]`

- `login_user_name` — initial login username.
- `login_password_hash` stores the Argon2id hash, including a fresh random salt each time you set the password. Set the initial password on the initialization page.
- `password_reset_code` appears temporarily during local browser recovery. The eight-digit code expires after five minutes. Cancellation, five incorrect guesses, or a successful reset clears it.

Open the account login page on the host through its loopback address and select **Forgot password**. Read the code from the `[user]` section of the configuration file shown on the page, or from the native dialog on an embedded desktop host. Enter the code and the new password twice, then sign in again. Restrict the configuration file and its directory to the trusted service account and system administrators.

## TURN Server `[turn]`

Only `default` and `signaling` host a relay. Saving the settings keeps the secret. Rotation requires a separate confirmation. Both `desk-server` and `service-daemon` support the TURN client.

- `realm` — TURN server realm for authentication.
- `interfaces` — the addresses this host relays on (see [Interface addresses](#interface-addresses)).
- `static_auth_secret` — static authentication secret.
- `enable_turn` — run the TURN service on this host (default `true`). One service provides both TURN relay and STUN, so turning it off stops both; connections then rely on whatever relay the signaling server offers.
- `relay_min_port` / `relay_max_port` — relay port allocation range.

The TURN service follows these settings while the server runs: saving the TURN
settings page (or regenerating the secret) restarts the service immediately, with
no server restart. **A restart drops the connections currently being relayed** —
they reconnect through whatever candidates ICE can still find. Sessions that are
not going through this relay are unaffected.

With `enable_turn = true` but no `interfaces` configured, nothing is started (the
service has no address to serve on); the runtime status endpoint reports this as
`not-configured`, which is deliberately distinct from having switched the service
off.

### Interface addresses

Each entry has a `transport`, a `listen` address (what this host binds) and an
`external` address (what peers are told to dial):

```toml
[[turn.interfaces]]
transport = "udp"
listen = "0.0.0.0:3478"
external = "203.0.113.7:3478"

[[turn.interfaces]]          # IPv6 literals need their brackets
transport = "udp"
listen = "[::]:3478"
external = "[2001:db8::1]:3478"
```

Both addresses are `IP:port` pairs. Host names are **not** resolved — write the
address itself. An `external` value additionally has to be something a peer can
dial, so a wildcard address (`0.0.0.0`, `::`) or a zero port is rejected.

Only UDP is relayed. A `tcp` entry is neither listened on nor advertised, rather
than advertised and left unanswered.

An entry that fails any of these is reported and skipped; the remaining entries
are served normally. Each rejection is logged at startup and listed in the
runtime status endpoint's `rejected_interfaces`, naming the entry, the field and
what a working value looks like. If **every** entry is rejected there is nothing
to serve on, so the status is `not-configured` — with the rejections attached,
which is what distinguishes it from having configured no interfaces at all.

The **TURN settings** page shows the same information as a runtime status card:
whether the service is running, the interfaces it is actually serving, why it is
not running when it is not, and any entry that was refused. The card is what to
read after saving — the form shows the configuration, the card shows what became
of it.

A save returns before the ports are bound, so immediately afterwards the card
reads `starting` rather than running — that is the normal path, not a failure,
and only a state with a cause to report is called one. The card re-reads itself
while the host is still settling, so it becomes running, or names what went
wrong, without being refreshed by hand.

The page also has a collapsed **Advanced statistics lookup**. Given a known
client `IP:port` and interface, it shows relay and control bytes/packets for that
address and distinguishes a stopped runtime from an address with no record.
This TURN implementation cannot enumerate all sessions or force-close one, so
`/api/turn/session/statistics` is the only session endpoint the API exposes —
a per-address lookup, with no list or teardown counterpart.

## Traversal mode `[turn_client]`

`traversal_mode` applies to new connections. The default `turn` allows a relay, `stun` uses only STUN for address discovery, and `none` uses neither.

## Desktop `[desk]` {#desktop-desk}

`display_name` falls back to the host name at the next signaling registration. The settings below are suggestions for new sessions. Controller preferences and live adjustments leave the host suggestions unchanged.

- `video_fps` — video frame rate (default `60`). Lowering reduces CPU and bandwidth usage.
- `video_quality` — video encoding quality (`0`–`63`, lower is better, default `22`).
- `video_encoder` / `audio_encoder` — optional; auto-selected when omitted. Video may be `X264` / `VP8` / `VP9` / `H264` / `AV1`; audio is `Opus`.
- `video_device_name` — GDI device name of the monitor to capture (`\\.\DISPLAYn`); empty means "ask the browser to pick on first connection".
- `show_mouse` — whether to capture and display the mouse cursor.
- `enable_dirty_rect` — whether to enable dirty-rectangle incremental encoding.
- `image_capture`, `audio_capture` and `audio_device` select optional capture backends and an audio device. Advanced settings lists the backends and encoders included in this build. The session determines which displays and audio devices are available.
- `adaptive_bitrate` limits bitrate based on network feedback. It defaults to on.

On Linux, `wayland_control_mode` accepts `auto`, `none`, `uinput` or `portal`. It guides the host's permission prompt and diagnostics. The controller still chooses the input mode for each session, subject to the host's permissions.

## Preferred terminal `[terminal]`

Select `current_terminal` from the available commands. The first entry is preselected by default or when the saved command is unavailable. You still need to start the connection yourself. Workers read the preference at startup, so restart the host or service after changing it.

## Encoders `[encoder_overrides]`

Set only the parameters you want to override. Restart the host or service and use the matching encoder in a new session. Available encoders depend on the build. Editing an encoder's parameters does not select that encoder.

| Subsection | Parameters and defaults |
|---|---|
| `x264_encoder` | `quality` follows session quality, with an effective CRF of 1–51. The keyframe interval `gop` defaults to 0, letting the encoder decide. |
| `h264_encoder` | OpenH264 derives `bps` from frame size, frame rate and quality. Enter a positive integer in bits per second for a fixed value. `gop` defaults to 120 frames. |
| `vp8_encoder`, `vp9_encoder` | Configure each independently. `bps` defaults to 50,000,000 bits per second, with a minimum of 1,000. `quality` follows session quality in the range 0–63. |
| `av1_encoder` | `crf` follows session quality in the range 0–63. `preset` defaults to 12 and accepts 0–13. Real-time mode (`rtc`) defaults to on. `target_bps` sets bits per second, with 0 for automatic calculation. Turning off real-time mode uses CRF and retains the target bitrate without applying it. |
| `opus_encoder` | `application` defaults to `Audio` and also accepts `Voip` or `LowDelay`. |

This example sets only the OpenH264 keyframe interval. The bitrate still adapts to the session and resolution.

```toml
[encoder_overrides.h264_encoder]
gop = 90
```

## Virtual Display `[virtual_display]` {#virtual-display-virtual-display}

- `enabled` and `exclusive` default to off. Both require Windows service mode and an installed IddCx driver. Exclusive mode detaches physical displays only after remote control is granted. `prompt_ms` is the countdown before detachment, default 5,000 ms, range 0–60,000. Set 0 to skip it.
- `adaptive_debounce_ms` is the wait after the window size stabilizes, default 5,000 ms, range 100–3,600,000. `adaptive_min_delta_px` is the minimum change that triggers resizing, default 16 pixels, range 1–1,024. New sessions use these settings on supported Windows and macOS displays.
- `adaptive_throttle_ms` limits automatic virtual display changes in Windows service mode. The default interval is 1,000 ms, range 0–60,000, with 0 disabling throttling. The next automatic request uses the new interval. Manual changes are unaffected.

## Security `[security]`

Per-capability access control for inbound remote sessions. Each capability is
tri-state: unset means "ask the local user each time" (the file default), `true`
means "always allow", `false` means "always deny".

New installations keep every capability unset (ask) after `/init` (fail-closed). Open the post-login **Setup Wizard** (or **Settings → Security**) to choose ask, allow or deny for each capability, or apply the one-click unattended preset. Requests that require a prompt are denied if no local approval interface is available. Sessions using an [access code](/guide/access-codes) also respect the code's capability limits and live approval decisions.

- `allow_remote_control` — mouse / keyboard input.
- `allow_clipboard_sync` — clipboard synchronization.
- `allow_system_audio_capture` — capture and transmit the host's system audio.
- `allow_private_screen` — private (privacy) screen mode.
- `allow_whiteboard` — whiteboard overlay.
- `allow_terminal` — remote terminal access.
- `allow_file_browse` — directory listing and file metadata.
- `allow_file_delete` — file deletion; a delete also requires `allow_file_browse`.
- `allow_file_transfer` — file upload / download.
- `approval_timeout` — how long an approval prompt waits, in seconds. **Default `30`** — after which the host **server authoritatively cancels (denies) the request** rather than leaving it pending forever, enforced server-side even if the approval UI is closed or unreachable. Set to `0` to never time out (the prompt waits indefinitely). "Never" is stored as the value `0`, so it survives a restart.

### When a change takes effect

A capability change applies to sessions that are already running — there is no
need to disconnect the controller or restart the host. The new setting is in
force from that connection's **next** request for the capability.

What it does *not* do is retract an ability the controller already holds.
Setting `allow_remote_control` to `false` while someone is controlling the
desktop stops the next control request, but does not end the control they were
granted; the same goes for a transfer already in progress. To cut a session off
immediately, disconnect it (or use
[remote access lock](/features/remote-access-lock), which cancels everything
outright).

A "remember my choice" answer given while the setting was being changed is
discarded rather than applied — the change you just made stands, and the request
the user answered is still honored on its own.

## OSS global configuration

OSS saves AI gateways, search and global policies in the same `config.toml` as host settings, selected by the active profile or `--config-file-path`. Settings pages persist changes immediately. To edit the file manually, stop the service, edit, and restart. These sections, `[user]`, and `[oss_config_metadata]` do not accept `LAD_*` overrides; other host settings keep their existing environment behavior.

| Section | Fields and meaning |
| --- | --- |
| `[device_codes]` | `length`: generated length for new device codes; default `8`, range `6`–`64`. Applies to first assignments and explicit regenerations; existing codes stay unchanged |
| `[access_code_protection]` | Access-code request limits and failure backoff; also editable on the Device Codes settings page |
| `[ai_gateway]` | `wire_protocol`, `base_url`, `model`, `api_key`, `supports_image_input`, `native_tool_loading`; `profile_schema_version`, `reasoning_contract`, `anthropic_prefix_binding`, `request_options_json`, `output_limit_field`, `runtime_max_output_tokens`, `max_context_tokens`; `response_format`, `exec_enabled`, `max_steps_per_turn` (`1–1000`, default 200), `max_same_tool_calls_per_turn` (`1–500`, default 100, not above `max_steps_per_turn`), `exec_approval_timeout_secs` (seconds), `application_scope_default_uses` (`1–16`, default 8) |
| `[ai_gateway_profiles]` | `revision`, optional `active_profile_id` (UUIDv4), and up to 32 `[[ai_gateway_profiles.profiles]]` items (`id`, `name`, `wire_protocol`, `model`, `supports_image_input`, `base_url`, optional `api_key`, `reasoning_contract`, `anthropic_prefix_binding`, `profile_schema_version`, `request_options_json`, `output_limit_field`, `runtime_max_output_tokens`, `max_context_tokens`, `response_format`; rejects raw `request_options` or dual-write) |
| `[approval_gateway]` | `enabled`; its independent model settings are in `[approval_gateway.gateway]`, with the same fields as the main gateway. OSS has no price, currency or accounting settings |
| `[approval_gateway_profiles]` | `revision`, optional `active_profile_id` (UUIDv4), and up to 32 `[[approval_gateway_profiles.profiles]]` items (same connection/profile fields as `[approval_gateway.gateway]`; excludes `supports_image_input`, `response_format`, `native_tool_loading`) |
| `[web_search]` | `schema_version`, `provider` (`duck_duck_go`, `brave`, `tavily`), optional `api_key` |
| `[agent_skill_settings]` | `enable_remote_skill_fetch` defaults to `true`. Set it to `false` to disable skill imports from public GitHub repositories. |
| `[agent_bundled_skills]` | `revision`, `disabled`: names of bundled skills turned off for this server (available names: `issue-analysis`, `gmail-web`, `slack-web`), for example `["issue-analysis"]`; default empty. Unknown names reject loading. Editable on **Settings → Platform skills** |
| `[context_management]` | `schema_version`, `revision`, `summary_max_output_tokens`, `compression_trigger_percent` (50–95, default 80), `compression_history_target_percent` (1–99, default 50) |
| `[redaction]` | `revision`, `rules`: additional credential rules, each `{ kind, pattern }` (regular expression) or `{ kind, field }` (field name), at most 64; default empty. Invalid rules reject loading. Editable under **Settings → Credential rules**; see [credential redaction](/security/ai-security-model#credential-redaction) for the rules and checks |
| `[subagent_policy.limits]` | `maxSubagentsPerRoot` is the number of subagents one main conversation can keep, 1 to 64, default 16. `activationModelCalls` and `activationToolCalls` are the model and tool calls a subagent can make after each task or message it receives, default 1000 and 2000 |
| `[automation_policy]` | `schemaVersion`, `revision`, `autoTriggerEnabled` (whether the agent continues automatically when a background command or task returns its result, default `true`; with `false` the result is still added to the conversation without continuing), `maxAutoTurnsPerChain` (automatic continuations per request, `1–500`, default 100). Editable under **Settings → Advanced settings** (`/system/flags#automation_policy.auto_trigger_enabled`) |
| `[web_research_policy]` | `schemaVersion`, `revision`, `maxFetchBytes` (text returned to the agent from one page or document read, 16 KiB–1 MiB, default 128 KiB; longer text is truncated). Editable under **Settings → Advanced settings** (`/system/flags#web_research_policy.max_fetch_bytes`) |
| `[goal_budget_policy]` | `schemaVersion`, `deviceUnavailableMaxMs` (milliseconds, cannot be disabled); `[goal_budget_policy.limits]` contains `activeTimeMs` (milliseconds, up to 7 days), `deadlineMs` (milliseconds), `modelTokens` (default and maximum 10,000,000), `modelCalls` (default 1,000, up to 10,000), `toolCalls` (default 2,000, up to 20,000), `slices` (default 200, up to 2,000), `stalledSlices` (default 3, up to 10) |
| `[schedule_budget_policy.maximum]` | `max_runs_per_utc_day`, `max_calls_per_run`, `max_model_tokens_per_run`, `max_runtime_seconds` (seconds) |
| `[usage_retention]` | `turn_days`, `agent_session_days` (days) |
| `[model_metrics]` | `enabled`, `detail_days`, `five_minute_days`, `hourly_days`, `mutable_days` (days), `detail_row_budget`, `event_row_budget`, `compact_row_budget`, `rollup_row_budget`, `series_per_bucket` |

AI gateway and approval gateway tests use their respective `runtime_max_output_tokens`, sharing the output limit with runtime calls. There is no separate probe output token setting.

Missing sections or fields use the existing business defaults. Unknown fields within these sections and invalid values reject loading. Revision fields (`revision`, `connection_revision`, `profile_revision`, `configuration_revision`) use canonical decimal strings, for example `revision = "1"`. The service maintains revisions and the instance identity, fingerprints and revision records in `[oss_config_metadata]`; leave these fields managed by the service. Startup reconciles actual business changes after a stopped-service edit, automatically clearing `active_profile_id` if the active gateway slot diverges from the bound saved profile; whitespace and key ordering do not advance revisions. Gateway probes remain in SQLite; revalidate an edited gateway when prompted by the settings page.

`request_options_json` is a JSON object string and preserves nested `null`. Each optional goal limit accepts a positive integer or the string `"disabled"`; omission uses its default. The device-unavailable wait bound always requires a valid positive integer.

```toml
[ai_gateway]
wire_protocol = "anthropic_messages"
base_url = "https://model.example/v1"
model = "example-model"
api_key = "replace-with-your-key"
max_context_tokens = 128000
request_options_json = '{"thinking":{"type":"adaptive","display":null}}'

[approval_gateway]
enabled = false

[goal_budget_policy.limits]
modelTokens = "disabled"

[usage_retention]
turn_days = 30
agent_session_days = 30
```

The file contains API keys. Public settings responses still return only whether a key is set. Complete-document saves and the existing worker initialization retain all sections. Context policy stays pinned when each model seam first uses it; goals apply current budgets at their existing checkpoints without resetting counters; retention changes apply on the next cleanup cycle.

`desk_signal.db` retains sessions, tasks, permissions, probes and usage; `model-metrics.sqlite` retains metric records and runtime watermarks. During development, stop the service and manually rebuild incompatible runtime databases. The new format does not read, convert or migrate old configuration tables. Settings already saved in `config.toml` survive a database rebuild. Imported skills (platform and personal) are stored in `desk_signal.db` because packages can be large; after a rebuild, import them again.

## Secret encryption `[secret_store]` {#secret-store}

`key` encrypts [secrets you enter](/features/agent-secrets#owner-secrets). It is the base64 encoding of 32 bytes. The service generates it on first start and writes it to this file; no settings page or API shows or changes it, and no environment variable overrides it.

- If the value is not the base64 encoding of 32 bytes, the configuration is refused and the service does not start.
- If the value is removed or replaced, the service uses a new key, previously saved secrets can no longer be decrypted, and commands that use them ask for the secret to be entered again.
- Encrypted secrets are stored in `desk_signal.db`. Anyone with both this file and the database can decrypt saved secrets, so protect backups and file permissions accordingly.

```toml
[secret_store]
key = "<generated on first start>"
```

## Recommended Development Config

```toml
[log]
log_level = "debug"
traceback = true

[desk]
video_fps = 30               # Reduce FPS during development to save resources
```

## Purpose output limits

The Context management and Terminal completion pages save the following global sections. Settings submission manages revision. Values must be integers from 1 to 4294967295; effective output is the smaller of the purpose value and the model runtime limit.

```toml
[context_management]
schema_version = 2
revision = "0"
compression_history_target_percent = 50
summary_max_output_tokens = 16384

[terminal_completion]
revision = "0"
max_output_tokens = 512
```

### Thinking request profile

For OpenAI-compatible providers that support thinking options, `enable_thinking` in `request_options` can use the provider default, on or off. The optional `thinking_budget` accepts a positive integer. Resetting a field removes that option and keeps the other request parameters.

The current profile schema is `2`. Set `reasoning_contract` explicitly to `conservative`, `openai_chat`, `deepseek_chat`, `openai_responses`, `deepseek_responses` or `anthropic_messages`, matching `wire_protocol`. `anthropic_prefix_binding` defaults to `false`; enable it only for an Anthropic endpoint that binds signed thinking to the request prefix. Thinking effort and optional native clearing remain inside `request_options_json`; see [AI diagnostics](../features/agent-models.md#thinking-replay-clearing-and-short-references). Both the main and approval gateways use these fields.

For `wire_protocol = "open_ai_responses"` on the main or approval gateway, set `output_limit_field = "max_output_tokens"` and enter the API root. Select `openai_responses` for encrypted replay, `deepseek_responses` for plain-text replay, or `conservative` when no reasoning is needed. To turn off thinking for DeepSeek Responses, set `request_options_json = '{"reasoning":{"effort":"none"}}'`.

`native_tool_loading` in `[ai_gateway]` defaults to `false`. Enable it only for a verified Anthropic Messages or Responses agent model. Keep it outside `request_options_json`. Changing the switch alone preserves the profile revision. Connection or profile changes clear this confirmation. Save the new configuration, verify it and enable the switch again.

Agent data policy files use the same field checks as the management API. Invalid values report their fields; startup and successful policy updates log only matching warnings. See [AI Agent memory and history policy](#agent-data-policy) for warning semantics and shared read budgets.

## AI Agent memory and history policy {#agent-data-policy}

`AgentDataPolicy.limits` controls memory content and retrieval work. After signing in with the open-source Signal management account, `GET /api/admin/system/ai-agent-data` returns `data.policy` and `data.issues`. Submit the edited complete policy with `expected_revision` and `policy` using `POST`, keeping the revision that was read. A successful save returns the committed policy and its matching issues. Reload after a revision conflict. Signal atomically saves the active `config.toml`.

Valid configurations return an empty `issues` list. Each issue contains `level` (`error` or `warning`), a stable `code`, related configuration `fields`, a fallback `message`, and `effective_limit` when applicable. Hard errors use HTTP 200 with `success=false` and `INVALID_PARAMS`, without applying the save. Warnings retain `success=true` and allow saving. Revision conflicts keep `REVISION_CONFLICT` and `current_revision`.

Warnings cover only limits proven by the configuration: relevance page size exceeding candidates, history candidates exceeding conversations multiplied by fragments per conversation, model status summaries exceeding retained items, owner history scans exceeding the document budget, and current-memory selection exceeding its storage or scan ceiling. Actual body, index, query-state and metadata sizes depend on content and do not produce estimated capacity warnings. Invalid OSS file settings identify their fields. Startup and successful policy updates log only matching warnings.

New reads stop when the episode has zero remaining bytes. Positive allowances use the smaller of the per-response cap and the remaining total. Actual JSON and tool-message framing determine whether required metadata and whole sources fit. Call counts, actual settlement and original-call replay retain their existing budgets. History, memory and retained versions simultaneously consume their count, body, index and metadata quotas. Reaching the retained-version count limit still blocks updates until version cleanup frees capacity.

Chat, subagent and manually scheduled task text is submitted intact. The server validates text size, memory counts and data-result quotas. All three clients display server-provided memory, history, citations and processing status while checking types, identities, versions, source bindings, duplicates and cursor consistency. Personalization and keyword prechecks read the current server policy, and ordinary lists keep their chosen page sizes. A refused submission reports the failure and preserves the editable draft; chat input clears after acceptance is confirmed.

Ordinary chat input, citations and status display use the same platform policy. Paths below are relative to `policy.limits`:

| Configuration path | Default | Purpose |
|---|---|---|
| `conversation.question_bytes` | 16 KiB | UTF-8 admission size for ordinary chat text |
| `conversation.page_bytes` | 256 KiB | Shared page target for owner history search, retained conversations, source windows and chat messages |
| `conversation.citations` / `citation_bytes` / `citation_page_answers` | 64 / 8 KiB / 100 | Citations per answer, encoded reference capacity and citation loading batch |
| `retrieval.snippet_bytes` | 512 bytes | Search snippets, truncated only at UTF-8 character boundaries |
| `retrieval.episode.query_devices` / `query_cursors` | 10,000 / 32 | Device scope and continuation tokens for a frozen query |
| `retrieval.episode.query_state_bytes` / `query_seen_sources` / `query_delivered_calls` | 1 MiB / 500 / 32 | Query encoding, source deduplication and delivered-call ledger |
| `processing.status_coverage` | 50 | History coverage records |
| `processing.native_status_rows` / `native_status_items` / `native_status_model_items` / `native_status_source_refs` | 25 / 24 / 3 / 4 | Native rows per category, snapshot items, model-summary items and summary sources |

Maintenance uses its original source-manifest policy; query capacities are frozen with the original retrieval budget and remain unchanged on retries and pagination. Lower citation limits apply to new answers while existing references remain readable; the loading batch controls database work per step. Internal source ledgers, read projections, export groups and fact commits use the original request budgets, account record quota and actual metadata quota instead of separate arbitrary collection caps. Actual authorization deadlines, source bindings, native receipts and transactional version checks remain in force. Clients display service-provided proposals, previews and attachment policies, and submit complete scheduled-task text, disposition notes and directory-purpose text; the service reports quota failures through the existing business-error response.

Top-level platform fields (and **Advanced settings** at `/system/flags`, keys under `agent_data_policy.*`) control memory capacity and eviction across personal and device scopes: `policy.max_memory_records` (default 1,000 per account), `policy.max_memory_body_bytes` (default 2 MiB), `policy.memory_idle_ttl_days` (default 180 days; range `0..=3650`, `0` disables idle eviction), and `policy.old_memory_revision_days` (default 30 days). Forgotten facts and expired historical revisions undergo two-tier GC reclamation with quota refunds (unpinned rows are physically deleted; pinned rows clear searchable bodies/terms first and leave stubs until secondary GC finishes after references release). At capacity during writes, inactive unpinned memories are evicted in least-recently-used order; writes that still exceed limits fail and roll back. Save these fields alongside `policy.limits` via `/api/admin/system/ai-agent-data`.

`conversation.page_bytes` is the shared page target for owner history search, retained conversation lists, retained source windows and ordinary or source-focused chat pages. Pages preserve complete fragments, native tool groups, reasoning and citations. One indivisible entry or group may exceed the target and is returned intact; neighboring content is paginated. Existing item-count and access rules remain. This target does not reject accepted message bodies. Owner search uses `retrieval.query_candidates`, encodes cursors within `retrieval.episode.query_state_bytes`, and loads matching terms from the actual query term set. Source discovery uses the existing document, scan-page and time budgets. Owner search cursors remain bound to their original policy revision; restart the search after a policy change. Retained memory sources remain readable and forgettable when `memory.source_refs` is lowered; that limit applies to new admission.

Owner retained-history windows return up to 20 complete fragments per page, with cursors for earlier or newer content and total window size determined by the actual content. Model tools continue to use `retrieval.episode.response_bytes` for each reply.

Each keyword group defaults to 256 Unicode scalar values. A Chinese character or a single-code-point emoji counts as one; combining scalars count separately. Group count and characters per group are separate settings. All five retrieval scan time limits default to three seconds. Content, context, evidence, and personalization capacities use UTF-8 bytes. Omitted configuration fields use their defaults.

`retrieval.read_messages` controls conversation messages or memory versions per read, defaulting to 20. `retrieval.episode.response_bytes` sets one complete reply budget for memory search, history search and content reads, defaulting to 32 KiB including JSON and tool-message framing. Content reads also use the episode’s remaining `read_bytes`. New episodes freeze these settings; retries and pagination keep the original reservations and spending.

Memory revision reads also share `retrieval.query_candidates` for bounded scanning and `retrieval.memory_keyword_scan_ms` for scan time. Budget limits can produce further pages, reported gaps or an insufficient-budget result.

Platform context, individual tool-response capacity, source authorization and actual storage quotas still apply. Lower content limits constrain later writes; existing content remains readable under its original identity and digest.

New ordinary-input and task retrieval episodes freeze their allowances. Approval, recovery and pagination retain spending. Model tool schemas, Web and mobile input controls use the policy limits.

Query snapshots/cursors (`retrieval.episode.query_ttl_ms`) and unused read results (`retrieval.episode.unused_projection_ttl_ms`) each default to 1,800,000 ms (30 minutes). Positive durations freeze with the original retrieval episode; new ordinary inputs or a task occurrence’s first claim read the current policy. Recovery, approval and Goal corrections keep the original values. Query and tool-result deadlines start at the original reservation, while an automatically injected memory block starts at preparation; earlier task, source and execution-lease deadlines still apply. Pagination and retries retain the stored absolute deadline. Results saved in the current conversation follow that conversation’s lifecycle; temporary current-memory blocks retain per-request authorization checks. Policy revision checks continue to apply.

```toml
[agent_data_policy.limits.memory]
user_instructions_bytes = 16384
source_refs = 12

[agent_data_policy.limits.retrieval]
query_groups = 6
query_chars = 512
search_window_days = 120
history_keyword_scan_ms = 5000
owner_scan_documents = 256

[agent_data_policy.limits.retrieval.episode]
relevance_calls = 6
time_pages = 12
read_calls = 10
read_bytes = 262144
query_ttl_ms = 1800000
unused_projection_ttl_ms = 1800000
```

### Memory writes

The conversation model submits complete content and optional context. One transaction saves the current memory, version, source snapshots, index and commit receipt. Current context, memory-count, body, index and metadata quotas apply. Capacity failures roll back the write while preserving existing memories. Normal conversation output and accounting limits apply.

### Background processing policy

GC intervals and working batches are configured through `policy.limits.processing`. Manager reads the shared database policy; OSS reads its active config.toml. Background loops read settings on their next wake-up; retained retrieval episodes keep their frozen policy and authorization. The existing retention loop drives GC every five minutes by default, using the same interval for per-account claims. Other usage, session and call retention remains hourly. Scan pages bound database work per pass; the capture batch limits each history submission. Existing leases, call identities, native receipts, policy revisions and accounting rules still apply.

| Path relative to `policy.limits` | Default | Meaning |
|---|---|---|
| `processing.output_gc_interval_ms` | 300000 | GC wake-up and per-account rescan interval, ms |
| `processing.output_gc_actor_batch_size` | 32 | Accounts per GC pass; OSS scans only its local account |
| `processing.output_gc_batch_size` | 64 | Output-proof and commit-receipt batch per account |
| `processing.native_retention_page_size` | 64 | Native-receipt retention page |
| `processing.history_capture_batch_size` | 64 | Captures per history submission |
| `processing.history_scan_page_size` | 128 | Database page for history time/window scans |
| `processing.current_memory_page_size` | 64 | Database page for current-memory selection |

```toml
[agent_data_policy.limits.processing]
output_gc_interval_ms = 300000
output_gc_actor_batch_size = 32
output_gc_batch_size = 64
native_retention_page_size = 64
history_capture_batch_size = 64
history_scan_page_size = 128
current_memory_page_size = 64
```

## Super Agent issue subscriptions

Add a Gitea or GitHub connection on the standalone server's **Issue connections** page. Enter HTTPS URLs for the instance and MCP service, provide a token with access to the intended issues, and enable the connection. Test it to check the account and the available read and comment tools. The server stores connections under `issue_connections` in `config.toml` and keeps subscription and task state in its runtime database.

Create an agent under **AI Agent → Super Agent**. Under **Subscriptions**, select a connection, repository, and eligible accounts. You can limit a subscription to one issue and authorize automatic replies to the original issue with the account shown on the form. Choose devices for investigations under **Settings**. **Tasks** shows progress and delivery receipts. **Attention** opens questions and approvals.

## Speech gateway `[speech_gateway]` {#speech-gateway}

The standalone `signal` server stores ASR and TTS settings for remote desktop **AI Collaboration** under `[speech_gateway]` in `config.toml`, isolated from `[ai_gateway]` (which enforces `deny_unknown_fields`). `api_key` is redacted from debug output and never sent to browsers:

| Field | Default | Description |
| --- | --- | --- |
| `enabled` | `false` | Master switch for the speech gateway |
| `asr_enabled` / `tts_enabled` | `false` | Independent switches for ASR and TTS |
| `speech_wire_protocol` | unset | Closed enum: `deepseek_speech_v1` (`DeepseekSpeechV1`) or `openai_compatible_v1` (`OpenaiCompatibleV1`, supporting separate ASR/TTS models and audio formats with unified metering) |
| `base_url` | unset | Base URL for the speech endpoint (HTTPS) |
| `api_key` | unset | Server-side secret; public DTO exposes only `api_key_set` |
| `voice` | unset | Default TTS voice name (up to 128 bytes) |
| `request_timeout_ms` | `30000` | Request timeout in milliseconds (`1000`–`120000`) |
| `connection_revision` / `configuration_revision` | `1` | Optimistic-concurrency revisions; manual edits bump the matching revision |

```toml
[speech_gateway]
enabled = true
asr_enabled = true
tts_enabled = true
speech_wire_protocol = "openai_compatible_v1"
base_url = "https://api.example.com/v1"
api_key = "your-speech-api-key"
voice = "voice-a"
request_timeout_ms = 30000
```

Browser voice activity detection (VAD) requires static assets served under `/vad/`. If a reverse proxy or static host returns `404` for `/vad/`, voice detection degrades with a clear notice while text collaboration remains usable.
