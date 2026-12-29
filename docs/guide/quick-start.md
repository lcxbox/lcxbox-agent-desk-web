# Quick Start

There are three ways to get LCXBOX Agent Desk running. Pick the one that matches your network.

## Option 1: Download and Run the Host (Recommended) {#desktop-install}

**Best when the controlled device is on your LAN or has a public IP of its own.** The host bundles signaling, STUN / TURN, and the web console, so no extra server is involved and the browser connects to it directly.

1. Download the host package for your platform from the [Releases page](https://github.com/lcxbox/lcxbox-agent-desk-web/releases):

   | Platform | Package |
   |---|---|
   | Windows x86_64 | `tauri-windows-x86_64.zip` |
   | Linux x86_64 | `tauri-linux-x86_64.zip` |
   | macOS Apple Silicon | `tauri-macos-aarch64.dmg` |
   | macOS Intel | `tauri-macos-x86_64.dmg` |

   Every package is the Tauri desktop shell. It embeds the host server in-process — running in [`default` mode](/guide/startup-modes), with signaling, STUN / TURN and the web console — and adds the locally-rendered [Privacy Screen and Whiteboard](/features/privacy-whiteboard).

2. Run it:

   - **Windows / Linux** — unpack the zip and launch `lcxbox-agent-desk-tauri`. The archive holds that executable plus `lcxbox-agent-desk-server` and a `static/` directory (the web console assets); **keep all three side by side**.
   - **macOS** — open the `.dmg` and drag **LCXBOX Agent Desk** into Applications, then launch it.

3. In the console opened by the desktop app, create the administrator account, accept the agreements, and choose telemetry consent. After signing in, open the **Setup Wizard** (offered once on first entry and always available under **Settings → General → Setup Wizard**) to complete setup inline without leaving the wizard: refresh and grant desktop permissions, optionally connect either Enterprise Manager or a standalone signaling server (and adjust the TLS requirement), configure remote access permissions (fail-closed `ask` by default), approval timeout, the device's **Allow AI to run commands** switch (off by default) with collapsible execution policy limits, set up both the main and independent approval AI models, edit TURN relay ports and interfaces directly, and optionally install the OS system service in the final **Summary & Service** step. If a permission is set to ask, a local user must approve the request; without a local approval interface the request is denied.
4. On another machine on the same LAN, open `http://<host-address>:8081`. Sign in and search for settings in [`/system/flags`](/config/config-toml#advanced-settings) or use the individual settings pages.

::: tip No public IP, but the device can reach the internet?
In the post-login **Setup Wizard** outbound step — or the **Outbound Connection** settings page afterwards — set the manager domain to the public server `lcxbox.app` and paste an API token created in its console. It handles signaling and NAT traversal, and control ends then reach the device through `https://lcxbox.app`.

That public server currently runs in the United States, so **access from outside the US may be slow or fail outright**. If latency matters or the link is unreliable, self-host signaling with Option 2 instead.
:::

## Option 2: Self-Hosted Signaling Server

Use this when the controlled device has no public IP and you want to own the whole path: rent a VPS with a public IP, run signaling on it, and point the host at that address.

1. On the VPS, clone the repository and start the service. The image starts in `signaling` mode, hosting the web control plane, signaling, and optional TURN relay; capture and input injection stay on the controlled devices outside the container:

   ```bash
   git clone https://github.com/lcxbox/lcxbox-agent-desk-web.git
   cd lcxbox-agent-desk-web
   printf 'LAD_BOOTSTRAP_TOKEN=%s\n' "$(openssl rand -hex 32)" > .env
   docker compose up -d
   ```

2. Open `http://<vps-address>:8081`. Enter the deployment token saved in `.env`, create the admin account, accept the agreements, and choose telemetry consent. Keep `.env` after initialization because Compose validates the required variable on every startup. After signing in, the **Setup Wizard** automatically hides host-only steps in standalone `signaling` mode and focuses on AI & approval models and TURN relay. Configure Manager connection and device permissions on each device running the host.

3. Harden the endpoint before relying on it: TLS on a reverse proxy, TURN interfaces and relay ports, and the `LAD_*` variables are all covered in [Deployment](/guide/deployment).

4. Copy the token from the signaling server's **Signaling Access Token** page. Run the host as in Option 1, then on its **Outbound Connection** settings page set the signaling URL to `wss://<your-domain>/api/desk/signaling` and paste that token. The host then treats this server as its central: remote desktop, the terminal, and the AI Agent all run through it.

::: warning
Hosts refuse plaintext `ws://` dials to **public** signaling addresses by default (`require_secure_signaling` in the [config.toml reference](/config/config-toml)). Loopback, private, and LAN addresses are exempt, so a LAN-only deployment without TLS can use `ws://<vps-address>:8081/api/desk/signaling`.
:::

## Option 3: Run from Source (For Developers)

### Prerequisites

- Install the repository-pinned [Rust](https://www.rust-lang.org/) toolchain (Edition 2024, Rust 1.100.0).
- Install [Node.js](https://nodejs.org/) 22.16 or higher.
- **AV1 Encoding (Optional)** — requires [nasm](https://www.nasm.us/) on Windows:

  ```bash
  $NASM_VERSION="2.15.05"
  $LINK="https://www.nasm.us/pub/nasm/releasebuilds/$NASM_VERSION/win64"
  curl --ssl-no-revoke -LO "$LINK/nasm-$NASM_VERSION-win64.zip"
  7z e -y "nasm-$NASM_VERSION-win64.zip" -o "C:\nasm"
  set PATH="%PATH%;C:\nasm"
  ```

For platform-specific system dependencies (Linux / macOS), see [Deployment](/guide/deployment) and the project's `DEVELOPMENT.md`.

### Start the Frontend First

A debug build of the desktop shell loads the Vite dev server, so it opens a blank window if the frontend is not up yet:

```bash
cd vite-project
npm ci
npm run dev
```

The dev server listens on `http://localhost:5174`.

### Then Start the Host Shell

```bash
cargo run -p lcxbox-agent-desk-tauri
```

It embeds the full server and adds the Privacy Screen and Whiteboard. For a headless backend without the GUI shell, run `cargo run -p lcxbox-agent-desk-server` instead and open `http://localhost:5174` in a browser.

## Next Steps

- Learn how the pieces fit together in [Core Concepts](/guide/concepts).
- Understand the different process layouts in [Startup Modes](/guide/startup-modes).
- Tune behavior via the [config.toml Reference](/config/config-toml).

## Bookmark a device and reconnect

Pages opened from the device list use a stable device address. After a reboot or network reconnect, refresh the same page once the device is online again. Resetting the device identity creates a new device; the previous address does not follow that new identity. The address grants no access: the current account and device authorization are checked whenever the page is opened.

A changed connection closes the previous desktop, file and terminal channels and clears pending confirmations and upload queues. Unfinished transfers and commands are not replayed. Check their actual outcome before starting again. If device discovery temporarily fails, refresh later; a failed status query does not establish that the device is offline.

OSS signaling distinguishes a registered device that is offline from an unknown device. A reboot or network interruption keeps the registration, so the page shows the device as offline. If the owner deletes its record from device-code management while it is offline, the old bookmark points to an unknown device. Resetting an identity leaves the old address offline while its registration remains; the new identity has its own address.

Code redemption opens a limited session bound to one connection. Redeem a still-valid code again after a reconnect; that session address is not a permanent device entry.

Android and iOS device pages also retain the stable device identity. Once the device is online again, use the page’s refresh button. A terminal on a new connection shows the shell list for you to choose again. Agent sessions from the previous connection remain available through recovery; their pending operations do not automatically continue on the new connection.
