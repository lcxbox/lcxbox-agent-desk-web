# LCXBOX Browser Agent extension

This Manifest V3 extension is the default controlled-edge Browser Provider for LCXBOX. It connects to the running device-local LCXBOX host through Chrome Native Messaging (`com.lcxbox.agent_desk`), exposes a closed typed action set, and never exposes arbitrary script execution, cookies, storage, history, network logs, or raw DOM access to the model.

For development, load this directory as an unpacked extension in `chrome://extensions`. The extension pins its Chrome Extension ID via `"key"` in `manifest.json` and connects automatically to the local LCXBOX Native Messaging host without pairing codes or manual bridge URLs. Only loopback origins (`http://127.0.0.1/*`, `http://localhost/*`) are built in; any other HTTP or HTTPS origin requires an explicit Chrome host-permission grant from the extension popup. Choose **Allow current site** for one site or **Allow all HTTP and HTTPS websites** for a single broad grant. The latter is optional, is requested only on click, and does not bypass AI action authorization. Manage or revoke site access in Chrome extension settings.

The Chrome extension is the only supported browser adapter. There is no external MCP browser process or development adapter.

After navigation, the `browser_take_snapshot` AI tool (wire action `take_snapshot` in `src/protocol.js`) can refresh an already known tab within its approved origin. It returns new page and element references; writes and element waits still require an exact current observation. Cross-origin navigation requires fresh authorization. A lost mutation response is never replayed: read the current page to recover, preserving an unknown outcome until independently verified.

## Packaging & Store Assets

- `icons/`: extension PNG icons (`16`, `32`, `48` full-bleed for toolbar clarity; `128` centered `96×96` artwork with `16px` transparent margin for Chrome Web Store).
- `scripts/stage-extension.mjs`: zero-dependency staging and pure-JS ZIP packager that includes only runtime files (`manifest.json`, `_locales/`, `src/`, `icons/`). Supports `--out <dir>`, `--zip <file>`, and `--strip-key` (for first-time Chrome Web Store creation):
  ```bash
  node scripts/stage-extension.mjs --out dist/browser-extension --zip dist/lcxbox-browser-extension.zip
  ```
- `store-assets/`: Chrome Web Store promo tile (`440×280` RGB PNG without alpha), bilingual listing copy, permission justifications, reviewer notes, and the `--strip-key` first-upload guide. Excluded from runtime packages.
