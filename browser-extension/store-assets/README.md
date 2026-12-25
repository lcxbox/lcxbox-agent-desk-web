# Chrome Web Store Listing Assets & Submission Guide

This directory holds store-only assets and submission copy for **LCXBOX Browser Agent**.
It is intentionally excluded from the runtime extension package produced by `../scripts/stage-extension.mjs`.

## Asset Checklist

| Asset | Specification | Status | Location |
|---|---|---|---|
| Store icon | `128×128` PNG (RGBA, `96×96` artwork centered with `16px` transparent margin) | Ready | `../icons/icon-128.png` |
| Toolbar icons | `16×16`, `32×32`, `48×48` PNG (full-bleed from app icon) | Ready | `../icons/icon-{16,32,48}.png` |
| Small promo tile | `440×280` PNG (24-bit RGB, **no alpha channel**) | Ready | `./promo-small-440x280.png` |
| Screenshots (1–5) | `1280×800` or `640×400` PNG/JPEG (no alpha) | Pending capture before CWS submission | Recommended: (1) Popup showing "Connected to LCXBOX", (2) Popup site permission grant, (3) AI Agent browser setup & confirmation card, (4) Browser task completion in remote desk |
| Marquee promo tile (optional) | `1400×560` PNG/JPEG (no alpha) | Optional | Capture if applying for featured placement |

## Store Copy

### English (`en`)

- **Name**: `LCXBOX Browser Agent`
- **Summary** (≤ 132 chars): `Connects the local LCXBOX Agent Desk app to explicitly approved browser pages via Chrome Native Messaging.`
- **Category**: `Productivity` / `Workflow & Planning`
- **Detailed Description**:

> LCXBOX Browser Agent is the companion Chrome extension for the **LCXBOX Agent Desk** desktop application (required to use this extension).
>
> It connects automatically to the running LCXBOX Agent Desk host on the same OS user account through Chrome Native Messaging (`com.lcxbox.agent_desk`), without pairing codes, local WebSocket ports, or third-party relays.
>
> What it supports:
> - Opens or navigates approved HTTP/HTTPS pages on request from your local LCXBOX AI agent
> - Captures bounded accessibility snapshots of the active page (passwords are never projected)
> - Waits for, fills, uploads verified files (up to 16 MiB) to, or activates referenced page controls under per-action authorization
> - Shows connection status and lets you explicitly allow the current site or all HTTP/HTTPS websites directly from the popup
>
> Security & privacy boundaries:
> - Accepts only a closed set of versioned typed browser actions
> - Does not expose arbitrary JavaScript execution, raw DOM, cookies, web storage, browsing history, network logs, downloads, or native filesystem paths
> - Only loopback origins (`http://127.0.0.1/*`, `http://localhost/*`) are built in; every external HTTP/HTTPS origin requires explicit Chrome host permission granted by the user
> - Each browser mutation still goes through LCXBOX Agent Desk authorization and confirmation summaries; signing in to a site does not grant automatic access
>
> Companion app requirement:
> Install and run **LCXBOX Agent Desk** on the same device. Desktop startup automatically registers the per-user Native Messaging host (`com.lcxbox.agent_desk`).

### Simplified Chinese (`zh_CN`)

- **名称**：`LCXBOX 浏览器智能体`
- **简介**（≤ 132 字符）：`通过 Chrome Native Messaging 将本机 LCXBOX Agent Desk 连接到用户明确允许的网页。`
- **详细说明**：

> LCXBOX 浏览器智能体是 **LCXBOX Agent Desk** 桌面客户端的配套 Chrome 扩展（需配合运行中的桌面客户端使用）。
>
> 扩展通过 Chrome 原生消息机制（`com.lcxbox.agent_desk`）自动连接同一操作系统用户下的本机 LCXBOX 服务，无需配对码或手动填写桥地址。
>
> 核心能力：
> - 按本机 LCXBOX AI 智能体请求打开或导航到已授权的 HTTP/HTTPS 网页
> - 获取有界页面无障碍快照（密码字段不会进入投影）
> - 在逐项授权下等待元素、填写审核过的表单、上传经校验的文件（最大 16 MiB）或激活指定控件
> - 在扩展弹窗中查看连接状态，按需授权当前站点或全部 HTTP/HTTPS 网站
>
> 安全与权限边界：
> - 仅接受封闭的版本化类型化动作，不开放任意 JavaScript 执行、原始 DOM、Cookie、Storage、历史记录、网络日志、下载或本地文件路径
> - 默认仅内置本机回环地址（`http://127.0.0.1/*`、`http://localhost/*`），其余 HTTP/HTTPS 站点必须由用户在扩展弹窗中主动授权
> - 网站登录本身不构成操作授权，每次浏览器写操作仍需经过 LCXBOX Agent Desk 的授权与确认摘要
>
> 使用前提：
> 请在同一台设备上安装并运行 **LCXBOX Agent Desk** 桌面端；桌面端启动时会自动注册用户级原生消息宿主（`com.lcxbox.agent_desk`）。

## Single Purpose Statement

> Connects the local LCXBOX Agent Desk desktop application over Chrome Native Messaging to perform bounded, user-authorized browser actions on explicitly allowed HTTP/HTTPS websites.

## Permission Justifications (Developer Dashboard Privacy Tab)

| Permission | Justification |
|---|---|
| `nativeMessaging` | Connects exclusively to the local `com.lcxbox.agent_desk` Native Messaging host installed by LCXBOX Agent Desk under the same OS user session to receive typed browser commands and return bounded results. No remote server is contacted directly by the extension. |
| `activeTab` | Reads the active tab's origin when the user opens the extension popup and clicks **Allow current site**, so the popup can request Chrome host permission only for the site the user chose. |
| `scripting` | Injects the extension's bundled `src/content-script.js` on user-approved HTTP/HTTPS origins to capture bounded accessibility snapshots and execute typed page actions (wait, fill, upload, activate). No remote code is fetched or executed. |
| `storage` | Persists minimal extension-local runtime state in `chrome.storage.local` / `chrome.storage.session` across Manifest V3 service worker restarts (such as connection metadata and profile incarnation). |
| `alarms` | Schedules periodic reconnection attempts and keepalive checks for the local Native Messaging port after the Manifest V3 service worker wakes up. |
| `host_permissions` (`http://127.0.0.1/*`, `http://localhost/*`) | Supports local web apps and development/self-hosted test pages running on loopback without requiring repeated prompts. |
| `optional_host_permissions` (`https://*/*`, `http://*/*`) | Requests access to external websites strictly at runtime after the user explicitly clicks **Allow current site** or **Allow all HTTP and HTTPS websites** in the popup and approves Chrome's native prompt. |

## Remote Code Declaration

- **Does the extension use remote code?** `No`. All JavaScript, CSS, HTML, and localization assets are bundled in the extension ZIP; no external scripts, `eval`, or `new Function` are used.

## Privacy Policy & Reviewer Test Instructions

- **Privacy policy URL (required before submission)**: Host a public HTTPS privacy policy page explaining that page snapshots and action results are sent solely over local OS IPC to the user's running LCXBOX Agent Desk host and are handled under the user's configured AI provider and retention policies.
- **Reviewer instructions**:
  1. Download and launch **LCXBOX Agent Desk** from the project's official release page on the same OS user account as Chrome (startup registers the `com.lcxbox.agent_desk` Native Messaging host automatically; manual check: `lcxbox-agent-desk-server browser-host status`).
  2. Open the extension popup and confirm **Connected to LCXBOX** appears.
  3. Navigate to a local or test HTTP/HTTPS page, click **Allow current site**, and approve Chrome's host permission dialog.
  4. Note: Because the extension operates solely as a Native Messaging companion for the local desktop app, it performs no standalone network requests and remains idle until LCXBOX Agent Desk is running and the user authorizes a browser action.

## First-Time Chrome Web Store Upload (`--strip-key` Workflow)

Chrome Web Store rejects a **new** item submission if `manifest.json` contains a pre-existing `"key"` field. Perform these steps once when creating the CWS item:

1. Build the store submission archive without `"key"`:
   ```bash
   node scripts/stage-extension.mjs --zip dist/lcxbox-browser-extension-cws.zip --strip-key
   ```
2. In the Chrome Web Store Developer Dashboard, choose **Add new item**, upload `dist/lcxbox-browser-extension-cws.zip`, and save as draft to reserve the permanent Extension ID.
3. Open **Package → View public key**, strip the `BEGIN`/`END` headers and all newlines, and replace `"key"` in `manifest.json` with the single-line base64 SPKI string.
4. Derive the matching Extension ID (first 16 bytes of SHA-256 of the decoded SPKI bytes mapped `0..15` → `a..p`, or load unpacked in `chrome://extensions` to read it directly) and update `native_manifest.rs` (`allowed_origins`) to trust the new store Extension ID (optionally keeping the legacy ID during transition).
5. Subsequent CWS updates may include the matching `"key"` field, ensuring store installs, bundled offline installs, and developer unpacked installs share the exact same Extension ID.
