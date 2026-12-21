# Development Guide

[简体中文](DEVELOPMENT_CN.md)

This document provides a comprehensive guide for the LCXBOX Agent Desk Web project, including environment setup, development workflow, API documentation, and coding standards.

## Table of Contents

- [Requirements](#requirements)
- [Quick Start](#quick-start)
- [Configuration Details](#configuration-details)
- [API Documentation](#api-documentation)
- [CLI Arguments](#cli-arguments)
- [Development Workflow](#development-workflow)
- [Coding Standards](#coding-standards)
- [Debugging Tips](#debugging-tips)
- [Building and Deployment](#building-and-deployment)
- [FAQ](#faq)

## Requirements

### Tech Stack

#### Backend

- **Language**: Rust (Edition 2024, Rust 1.100.0+)
- **Web Framework**: Actix-Web 4.11
- **WebRTC**: webrtc-rs 0.17
- **Session Management**: Actix-Session with Cookie
- **Logging**: `tracing` / `tracing-subscriber` / `tracing-appender` / `opentelemetry` (`env_logger 0.11` retained in `utils`)
- **Configuration**: config 0.15 (TOML)
- **API Documentation**: Utoipa 5 (OpenAPI spec generated offline via `dump-openapi`; no runtime doc UI)
- **TURN Service**: turn 0.17
- **Monitoring**: Prometheus 0.14

#### Frontend

- **Framework**: React 19
- **UI Components**: TailwindCSS + Shadcn UI (Radix UI)
- **Build Tool**: Vite 8
- **Code Generation**: Kubb (OpenAPI to React Query/TypeScript, pinned `4.37.12`)
- **Language**: TypeScript 5.9
- **Terminal Emulator**: xterm.js 5.5
- **State Management**: TanStack Query (React Query) v5

#### Multimedia

- **Video Capture**: Windows (DXGI / WGC), macOS (ScreenCaptureKit), Linux (X11 / Wayland portal + PipeWire)
- **Video Encoding**: X264 / OpenH264 (H.264), VP8 / VP9 (libvpx), AV1 (SVT-AV1 via `shiguredo_svt_av1`)
- **Audio Capture**: Windows (WASAPI), macOS (ScreenCaptureKit), Linux (ALSA / PipeWire)
- **Audio Encoding**: Opus (libopus)

### System Requirements

### Rust Development

- Rust 1.100.0 or higher
- Cargo

### Frontend Development

- Node.js 22.16 or higher (`vite-project/package.json` requires `^22.16.0`)
- npm (standalone repo installs in `vite-project/`; inside the parent workspace, install from the workspace root)

### Linux System Dependencies

```bash
sudo apt install -y build-essential pkg-config libssl-dev libasound2-dev libpipewire-0.3-dev libx11-dev libxcb1-dev libxcb-randr0-dev libxext-dev libx264-dev nasm clang libclang-dev cmake libvpx-dev
# Optional Tauri 2 GUI shell dependencies (for `lcxbox-agent-desk-tauri`):
# sudo apt install -y libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev patchelf libayatana-appindicator3-dev
```

### macOS System Dependencies

Install via Homebrew (`x264` and `libvpx` are resolved through `pkg-config`; `cmake` and `nasm` are required for native media builds):

```bash
brew install pkgconf libvpx x264 cmake nasm
```

On Apple Silicon, make sure `pkg-config` can locate the Homebrew `.pc` files:

```bash
export PKG_CONFIG_PATH="/opt/homebrew/lib/pkgconfig:$PKG_CONFIG_PATH"
```

The ScreenCaptureKit backend builds a Swift bridge and therefore requires
SwiftPM, `xcrun`, and **Xcode 26 / macOS 26 SDK** (because `screencapturekit` pulls
in `apple-metal`, requiring a current Xcode SDK to compile). Keep
`MACOSX_DEPLOYMENT_TARGET=13.0` as the runtime minimum for release/CI builds.
`apple-cf` 0.9.3 is temporarily patched under `vendor/apple-cf` for Xcode 26
`IOSurface` imports; remove that Cargo patch once upstream ships the
equivalent compatibility fix.

The Tauri build CLI is pinned in `tauri-app/package-lock.json`:

```bash
cd tauri-app
npm ci
npm run tauri build -- --bundles app --no-sign
```

Distribution builds must omit `--no-sign`, use a trusted Developer ID identity,
and verify the final executable's Automation entitlement with native `codesign`.
The tag release workflow requires `APPLE_CERTIFICATE_P12_BASE64`,
`APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`,
`MACOS_KEYCHAIN_PASSWORD`, `APPLE_ID`, `APPLE_APP_PASSWORD`, and
`APPLE_TEAM_ID`. It signs the shell and server sidecar with hardened runtime,
submits the DMG for notarization, staples the ticket, and fails the release if
any credential, entitlement, signature, or notarization check is missing.
Manual workflow runs remain ad-hoc-signed packaging dry-runs and are not
releasable artifacts.

### Windows System Dependencies

No extra dependencies; everything is managed automatically through Cargo.

## Quick Start

### 1. Backend Development

Run the backend once to generate the config file at its platform default path,
adjust it, and restart:

```bash
cargo run -p lcxbox-agent-desk-server
```

### 2. Frontend Development

```bash
cd vite-project
npm install
npm run dev
```

## Configuration Details

### Server Configuration (config.toml)

The file lives at a startup-mode-independent platform default path — see the
[config.toml Reference](docs/config/config-toml.md) for the per-platform
locations and the full field list. `-c, --config-file-path <PATH>` selects
another profile.

#### System [system]

- `enable_ipv6`: Whether to enable IPv6 support.
- `port`: Server listening port.
- `listen_addr_ipv4`: IPv4 listening address.
- `listen_addr_ipv6`: IPv6 listening address.
- `ui_readback_initial_delay_ms`, `ui_readback_retries` and `ui_readback_batch_budget_ms` control [UI state checks](docs/config/config-toml.md#ui-readback). The daemon sends effective local values with each dispatch. Workers keep them while queued during startup. When changing the IPC layout, upgrade and restart the daemon and all workers together.

#### Log [log]

- `log_level`: Logging level (error, warn, info, debug, trace).
- `traceback`: Whether to enable Rust error backtrace.
- `log_retention_days`: Log retention in days (default 7).
- `log_cleanup_threshold_percent`: Disk usage threshold that triggers cleanup (default 90).
- `log_cleanup_interval_hours`: Interval in hours for the cleanup task (default 12).
- `tokio_console_enabled`: Enable the tokio-console subscriber (requires the `tokio_unstable` build flag, default false).

#### User [user]

- `login_user_name`: Initial login username.
- `login_password_hash`: Argon2id password hash with a fresh random salt, generated by the host.

#### TURN Server [turn]

- `realm`: TURN server realm for authentication.
- `interfaces`: Network interface configuration (`udp` / `tcp` protocols, listen and external addresses).
- `static_auth_secret`: Static authentication secret.
- `enable_turn`: Whether to run the bundled TURN service (default true). STUN and TURN relay are served by the same component, so this switch covers both.
- `relay_min_port` / `relay_max_port`: Relay port allocation range.
- `[turn.static_credentials]`: Optional static username / password credential table.

#### Desktop [desk]

- `video_fps`: Video frame rate (default 60). Lowering this value reduces CPU and bandwidth usage.
- `video_quality`: Video encoding quality (0-63, lower is better, default 22).
- `video_encoder` / `audio_encoder`: Optional; auto-selected when omitted. Video may be `X264` / `VP8` / `VP9` / `H264` / `AV1`; audio is `Opus`.
- `video_device_name`: GDI device name of the monitor to capture (`\\.\DISPLAYn`); empty string means "ask the browser to pick on first connection".
- `show_mouse`: Whether to capture and display the mouse cursor.
- `enable_dirty_rect`: Whether to enable dirty-rectangle incremental encoding.
- `[desk.private_screen]`: Privacy screen settings (`enabled`, etc.).

#### Virtual Display [virtual_display]

- `enabled`: Whether to enable the virtual display (requires an installed IddCx driver; effective only in specific modes).
- `exclusive` / `prompt_ms` / `adaptive_*`: Exclusive-mode and adaptive-resolution parameters.

### Recommended Development Config

```toml
[log]
log_level = "debug"
traceback = true

[desk]
video_fps = 30               # Reduce FPS during development to save resources
```

## Development Workflow

### Project Structure

- `server/`: Main server application (supports `default` / `signaling` / `desk-server` / `service-daemon` / `session-worker` startup modes; `daemon/` and `worker/` hold the system daemon and session worker)
- `signal/` / `signal-facade/`: WebRTC signaling, central AI orchestrator, and shared signaling protocol models
- `agent-protocol/` / `diagnose-core/` / `agent-data-store/`: Typed device capability/exec wire protocol, shared model-neutral AI agent core, and SeaORM personal agent storage rules
- `file-recovery/` / `office-batch/` / `document-conversion/`: Content-addressed file backup/restore, in-memory Office processing and iWork reads, and sandboxed document conversion
- `turn/`: TURN/STUN service
- `capture-engine/` / `input-injection/` / `ipc-protocol/` / `wayland-portal/`: Screen/audio capture & encoding, input injection & clipboard, daemon ↔ worker IPC, and Linux Wayland portal persistence
- `virtual-display/` / `virtual-display-driver-ops/`: Virtual display (IddCx) userspace wrapper and driver install/uninstall helpers
- `vite-project/`: React frontend
- `tauri-app/`: GUI desktop shell (Privacy Screen / Whiteboard)
- `browser-extension/`: Chrome Manifest V3 browser provider (non-Cargo)
- `docs/`: Bilingual VitePress documentation site
- `server-user/` / `utils/` / `server-version/`: User model, common utilities, and API version constants

## API Documentation

A running server serves no API docs UI (Swagger UI / ReDoc / RapiDoc / Scalar)
and no `/openapi.json`, so a public deployment does not publish a readable
inventory of its API surface; the frontend client is generated offline anyway.
Generate the spec locally with the offline subcommand:

```bash
cargo run -p lcxbox-agent-desk-server -- dump-openapi --out openapi.json
```

The frontend regeneration scripts instead use an automatically cleaned
temporary spec file, so generated `openapi.json` files are not tracked in Git.

## CLI Arguments

```bash
cargo run -p lcxbox-agent-desk-server -- --help
```

Available flags and startup modes:

- `-c, --config-file-path <PATH>`: Override the unified platform config profile (default follows the platform-standard path regardless of startup mode)
- `-s, --startup-mode <MODE>`: Startup mode
  - `default`: Full mode with embedded signaling and desk server
  - `signaling`: Signaling mode only (Signaling + TURN)
  - `desk-server`: Desk server mode only
  - `service-daemon`: System service daemon (SYSTEM / root) that manages session workers
  - `session-worker --pipe <NAME>`: Worker process launched by the daemon inside the user's desktop session
- `--prod-frontend` / `--dev-frontend` / `--hidden`: Frontend serving selection and hidden startup (for auto-start)
- Service management flags (Windows / Linux): `--install-service`, `--uninstall-service`, `--update-service` (Windows), `--install-path <DIR>`, `--install-idd-driver`
- One-shot subcommands: `dump-openapi [--out <PATH>]`, `access`, `reset-password`, `browser-host {register|status|uninstall}`, `ai-input-control` (Linux), and Chrome-invoked `browser-native-host`

### Adding Features

1. Define models in `server/src/model/`.
2. Implement logic in `server/src/service/`.
3. Add `utoipa`-annotated route handlers in `server/src/controller/`.
4. Register routes in `server/src/lib.rs` (`configure_api_surface`).

## Coding Standards

- **Rust**: Follow `rustfmt` (`cargo fmt --all`) and run `cargo clippy -p <crate> --all-targets -- -D warnings` (or `--workspace` cleanly).
- **Frontend**: 4-space indentation, single quotes; run `npm run build` (includes `tsc` + prebuild i18n/error-code/services/auth-contract/agent-names checks) and `npm test` (`vitest run`) inside `vite-project/`. Do not hand-edit `vite-project/src/services/` (Kubb-generated).

## Debugging Tips

### Backend Debugging

1. **Log Level**: Set `log_level = "debug"` or `"trace"` in `config.toml`.
2. **Environment Variables**: Use `RUST_LOG=debug cargo run -p lcxbox-agent-desk-server` to override log level.
3. **Error Backtrace**: Set `traceback = true` in `config.toml`.

### Frontend Debugging

1. **Dev Server**: Run `npm run dev` for hot reloading.
2. **Browser DevTools**: Use Chrome/Firefox DevTools for debugging.
3. **React DevTools**: Use the React browser extension for component inspection.

## Building and Deployment

### Production Build

```bash
# Backend
cargo build --release

# Frontend
cd vite-project
npm run build
```

### Docker

Use `./build_docker.sh` for easy building, or `docker compose up --build -d` for quick deployment.

## FAQ

### Compilation Errors

**Q: Missing system dependency libraries.**
A: Ensure all required system dependencies are installed (see [Requirements](#requirements)).

**Q: Rust version is too old.**
A: Run `rustup toolchain install` from the repository root to install the pinned toolchain.

### Runtime Errors

**Q: Port already in use.**
A: Modify the `port` setting in `config.toml`.

**Q: WebRTC connection failed.**
A: Check STUN/TURN server configuration and ensure network connectivity. For external access, verify the signaling server mode is correctly started and ports are mapped.

### Linux AI Agent development

The Linux desktop adapter targets a logged-in GNOME Wayland user session. It uses logind on the system bus and the user session bus, xdg-desktop-portal with the GNOME backend, PipeWire, and the existing AT-SPI accessibility bus. Headless builds do not prove any of these runtime capabilities. Do not run the desktop worker as root, add it to the input group, or enable accessibility settings automatically.

File changes use Linux openat2 and renameat2 without a weaker syscall fallback; runtime checks also constrain filesystem support and file ownership. No extra native AT-SPI development library is required: this adapter uses zbus directly. Retain the general capture build dependencies above even though this AI desktop scope excludes X11.

The browser extension uses Chrome Native Messaging (`native-framing.js`) and has dependency-free Node tests (`cd browser-extension && npm test`, Node 22.16.0). `Browser Agent Contract` runs these tests with mocked Chrome APIs; it does not perform a live Native Messaging or page action. The parent workspace contains opt-in GNOME probes in `pocs/poc-linux-wayland-assistant`; their README documents Python/GStreamer runtime dependencies and external timeouts. Keep live Portal tests separate from ordinary CI and never run all ignored tests indiscriminately.

Linux AI desktop writes remain gated pending GNOME input-ownership and fresh-target evidence. A successful build or generated client is not desktop acceptance.

AT-SPI event registration binds to the Registry's unique D-Bus owner. Replacing that service invalidates the subscription; readiness returns only after registration succeeds again. Connection and registration have a combined six-second deadline. The lifecycle monitor continues processing tree invalidations during periodic identity checks. A check has a six-second deadline; timeout or bus loss revokes UI observation readiness and invalidates old nodes. Event traffic cannot extend the deadline. Offline concurrency tests cover this boundary but do not replace live GNOME lock, application-exit or bus-restart acceptance.

A Mutter Notify reply can precede input processing or acknowledge an early absolute-motion request that was dropped. With that reply alone, Linux output actions retain OutcomeUnknown, publish no changed=true fact, and never replay automatically. IdleMonitor Core watches do not supply input provenance or a processing barrier.

Desktop and AT-SPI monitors share a worker monitor ownership lease. Replacing monitors or rebuilding the worker fences late results and cleanup from retired tasks. Publication and ownership changes are serialized under the same lock.

### AI execution stack budgets

Changes to agent orchestration and approval require independent checks for unboxed future size, debug/release generated stack frames, and real entry combinations on explicit 1 MiB / 2 MiB stacks. See [agent stack checks](scripts/agent-stack/README.md) for commands, baseline review and thread identity checks. Do not pass by enlarging stacks, changing optimization levels or introducing production scheduling boundaries. These engineering checks do not change configuration, storage or user behavior.
