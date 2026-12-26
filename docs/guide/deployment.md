# Deployment

## Docker (Recommended for a Signaling Server)

```bash
printf 'LAD_BOOTSTRAP_TOKEN=%s\n' "$(openssl rand -hex 32)" > .env
docker compose up -d
```

Access `http://localhost:8081`, enter the token from `.env`, and set up the admin
account. Keep `.env` after initialization: Compose validates the required
variable on every startup. To build a custom image, use `./build_docker.sh`.

### Persisted State

The server writes to the platform-standard paths described in the
[config.toml Reference](/config/config-toml), not to its working directory. It
runs as root in the container, which selects the Linux system scope, so the
Compose file bind-mounts the three directories that must outlive the container:

| Host path | Container path | Contents |
|---|---|---|
| `./conf` | `/etc/lcxbox-agent-desk` | `config.toml` |
| `./data` | `/var/lib/lcxbox-agent-desk` | Signal and execution-ledger databases, remote-access state |
| `./logs` | `/var/log/lcxbox-agent-desk` | Rolling logs |

Losing `./data` discards the admin account's signaling state, access codes, AI
provider configuration, and audit history — back it up alongside `./conf`.

[Model Call Metrics](/features/model-metrics) uses an independent
`model-metrics.sqlite` inside the signal data directory. Collection starts with
the current empty observation schema and never imports old token buckets or
logs. Use a consistent SQLite backup, or stop the service before copying files;
copying only a live database file can omit committed WAL data. Metrics storage
failure leaves model calls and the business signal/exec ledgers running. Repair
the component's access or restore a current-format backup; do not delete the
business database or reset sessions to repair statistics.

### TURN Relay Ports

The relay port range (`[turn] relay_min_port` / `relay_max_port`, `50000-50050`
by default) is **not** published by default. When this server should relay media
itself, uncomment the range in `docker-compose.yml`, open it in the security
group, and set `[[turn.interfaces]] external` to the host's public address —
see [Networking & NAT Traversal](#networking-nat-traversal) below.

## Production Build from Source

```bash
# Backend
cargo build --release

# Frontend
cd vite-project
npm run build
```

## System Dependencies

### Linux

```bash
sudo apt install -y build-essential pkg-config libssl-dev libasound2-dev \
  libpipewire-0.3-dev libx11-dev libxcb1-dev libxcb-randr0-dev libxext-dev \
  clang libclang-dev cmake libvpx-dev
```

### macOS

Install via Homebrew (`x264` and `libvpx` are resolved through `pkg-config`; `cmake` builds the bundled Opus from source):

```bash
brew install pkgconf libvpx x264 cmake
```

On Apple Silicon, make sure `pkg-config` can locate the Homebrew `.pc` files:

```bash
export PKG_CONFIG_PATH="/opt/homebrew/lib/pkgconfig:$PKG_CONFIG_PATH"
```

For unattended access, open **System Settings → macOS Status → Automatic
Login** in the web console. The card reports FileVault, the configured
automatic-login user and the current user, and provides copyable enable/disable
commands. The enable command uses `sysadminctl ... -password -`: run it in
Terminal so macOS requests the password interactively; the web page never reads
or handles the password. FileVault and automatic login are mutually exclusive,
so the page disables the enable action while FileVault is active.

### Windows

No extra dependencies; everything is managed automatically through Cargo. (AV1 encoding optionally needs [nasm](https://www.nasm.us/) — see [Quick Start](/guide/quick-start).)

## Networking & NAT Traversal

The server bundles signaling, STUN, and TURN. For connections across NATs:

- Connections prefer **direct WebRTC P2P** and fall back to **TURN relay** only when traversal fails.
- For external access, ensure the **signaling** endpoint is reachable and that the configured **relay port range** is open/mapped.
- TURN realm, credentials, interfaces, and the relay port range are configured under `[turn]` — see the [config.toml Reference](/config/config-toml).

## Scaling the Process Layout

For multi-session hosts or capturing secure surfaces, run the [service-daemon mode](/guide/startup-modes), or split the signaling service out with `--startup-mode signaling`.

## Local Computer Use application policy

The Computer Use master switch and its desktop and application capabilities are set on the controlled device under **Settings → Local AI Policy → Computer Use**, with the same owner, same-origin and revision checks as below. In the config file they are the `[computer_use]` section: `enabled`, `observe`, `office_semantic`, `iwork_semantic`, `generic_semantic_ui`, `raw_input_fallback` and `browser_semantic` default to `true` for new configs (a missing key also reads as `true`), `communication_handoff` defaults to `false`, and values an existing file states, such as `enabled = false`, are kept. File operations and undoing a command's file changes do not depend on this section.

In the controlled device's **Settings → Local AI Policy → Application restriction → Advanced**, the owner can configure an optional exact executable-path restriction. Read and save require an authenticated owner session on the device's own web console and a same-origin request (the `Origin` must match `Host`, port included); the console may be opened from the device or from another computer. Manager and access-code sessions cannot change it, and no signaling path proxies it.

`computer_use.allowed_application_paths = []` means **no additional application restriction**, not deny-all. Existing nonempty lists remain in force. macOS entries must name the executable (for example `/System/Applications/Calculator.app/Contents/MacOS/Calculator`), not the `.app` directory. The policy covers generic UI observation, semantic UI actions, and raw input fallback; it does not grant model export or action permissions and does not replace TCC, fresh object binding, or the Agent switch.

Saves check the current revision, persist through the settings coordinator, and await exact acknowledgement from every live worker, including portable workers. If acknowledgement fails, saving reports an error and retires old workers; restart the host and reload the policy. A disk failure leaves the live policy unchanged. Do not edit the file behind a running host to bypass revision checks.

For same-computer testing, use **Observe in 5 seconds** and switch to the target app. The request observes the controlled device's foreground app at execution, not a background app; cancellation, device change, disabling the Agent, and page departure cancel the countdown without collecting data.

## Public Deployment Hardening

When exposing the server to the public internet (typically behind a TLS-terminating reverse proxy), note:

- **`LAD_COOKIE_SECURE`** — controls the session cookie `Secure` attribute. It defaults to `false` so a local / LAN HTTP setup keeps its session. Set `LAD_COOKIE_SECURE=true` for an HTTPS deployment so the cookie is only ever sent over HTTPS.
- **`LAD_BOOTSTRAP_TOKEN`** — optional outside the provided Compose example; when set, `/api/init` requires this value. Connection probing (`POST /api/connection/verify`) requires an authenticated administrator session after initialization and is no longer exposed before login. A present but blank value is a startup error. Use at least 32 random bytes and never put it in a URL or log. The Compose example makes it mandatory with `${...:?}`.
- **`LAD_TRUSTED_PROXIES`** — comma-separated proxy IP/CIDR list. Loopback (`127.0.0.0/8`, `::1`) is trusted by default; other proxy/container networks must be explicit. Only trusted peers may supply `X-Forwarded-For`. Do not use `*` unless the server cannot be reached except through a proxy that overwrites XFF.
- **`LAD_AUTH_IPV6_PREFIX_LEN`** — IPv6 rate-limit prefix, default `64` (`1..=128`). IPv4 always uses `/32`.
- **`LAD_AUTH_RATE_LIMIT_MAX_BUCKETS`** — bounded login and redeem capacity tier, default `65536`. Ordinary deployments should leave it unchanged.
- **`LAD_PROVIDER_SSRF_MODE`** — guards the central brain's outbound dial to a user-configured model provider `base_url` against SSRF (an internal service or a cloud metadata endpoint). Governs **private reachability only** (orthogonal to the TLS switch below); the cloud-metadata ranges are blocked in every mode. Values:
  - `relaxed` (default) — allows private / loopback targets (local model gateways like `http://localhost:11434`).
  - `strict` — rejects private / loopback / CGNAT / ULA targets; re-validates the resolved IP at connect time (anti DNS-rebinding). Use this if untrusted users can configure the provider.
- **`LAD_ENFORCE_PUBLIC_TLS`** — whether a *public* target may be dialed over *plaintext* (`http`). Defaults to `true` (only an explicit `false` / `0` / `no` / `off` turns it off). When on, a plaintext dial to a public address is refused before connecting, so the api_key never leaves in the clear; private / loopback / LAN targets are always exempt and the cloud-metadata floor is always blocked regardless. Orthogonal to the SSRF mode: to allow a public plaintext provider, turn this off — you do **not** need `relaxed` (which would additionally open private targets).
- **`LAD_MODEL_MAX_INFLIGHT`** — concurrency for physical model calls in the single-instance central brain, default `2`, valid range `1..=64`. Main and child Agents, context compression and approval models share a FIFO queue with at most `8 × concurrency` waiters and a `60`-second wait. Waiting for children, permission decisions or background commands holds no model slot. Source, planner lease and pinned model configuration are rechecked after queuing. The value is read on the first call in each process; restart after changing it. Invalid values reject new calls. Calls that crossed the durable provider-start boundary retain unknown usage until actual receipts arrive; allocations that never crossed it can be released.
- **Web Search** — configure through **System settings → Web Search** (`/system/web-search`) on the central server, in both embedded and standalone signaling modes. The first initialization selects DuckDuckGo without an API key. Brave and Tavily can be selected with their own keys. Configuration lives in the active `config.toml` under `[web_search]`, without `LAD_*` overrides. Keys are write-only; changing providers clears the previous key. A selected API provider without a key is unavailable and never falls back automatically.
- **Search test and authorization** — loading/saving settings never searches. **Test connection** sends only the fixed public query “Rust programming language”, may consume provider quota, and does not save edits or use conversation content. This is an administrative connectivity check, separate from device-specific Agent work. The agent can use earlier messages to choose public search terms. Searches require the Agent master switch to be on and export authorization matching the exact query parameters sent to the provider. Switching provider or updating configuration invalidates old search authority for subsequent dispatch. Reload after a configuration conflict or an uncertain save. DuckDuckGo is free of API-key setup, not a guarantee of unlimited requests; rate limits, verification challenges and unexpected pages are reported as failures, not empty results. Model charges are separate.
- **There are no runtime API docs endpoints**: the server serves no Swagger UI / ReDoc / RapiDoc / Scalar and no `/openapi.json`, so none of that is probeable on a public host. Generate the spec offline with `dump-openapi` when you need it (see the [REST API reference](/reference/api)).
- Put the server behind a reverse proxy that terminates TLS, passes through `Host`, and forwards the WebSocket `Upgrade` headers for signaling.
- A native reverse proxy on the same host normally connects from loopback and works with the default trust. A proxy container normally connects from a bridge/container address, so add that actual peer CIDR explicitly. If Docker or a layer-4 proxy has already discarded the original source address and supplies no XFF, the application cannot reconstruct it and clients share one rate-limit bucket.
- The server currently has no CORS middleware. Browsers therefore cannot use a cross-origin preflight to send a custom XFF header to a loopback peer. Adding CORS, Private Network Access allowances, or XFF header allowances requires re-reviewing the default loopback trust boundary.

## Reset the login password on a headless server

Connect to the running host over SSH. As the service account or a local administrator, run this command in an interactive terminal:

```sh
lcxbox-agent-desk-server reset-password
```

For a custom configuration, add the same `--config-file-path /path/to/config.toml` used to start the service. For the repository's Compose deployment, run this from the project directory:

```sh
docker compose exec remote-desk /app/lcxbox-agent-desk-server reset-password
```

Check the configuration path displayed and enter the new password twice at the hidden prompts. The host must be running. The password takes effect immediately and existing browser sessions must sign in again. With the default Docker bridge, a published port may deliver a non-loopback peer address. Run the command inside the container for that deployment.
