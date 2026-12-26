# Signaling Authentication

The project has connection paths with **different authentication mechanisms** that must never be confused.

| Connection | Authentication |
|---|---|
| Desk Server → Local Signaling | `settings.system.local_signaling_token` (auto-generated; present in any mode that embeds a signaling server: `default`, `signaling`, `service-daemon`) |
| Desk Server → Remote Signaling | `?token=<settings.system.signaling_token>` in the WebSocket URL |
| Desk Server → Manager | `?token=<settings.system.manager_api_token>` in the WebSocket URL |
| Browser → Signaling / Manager | **No token parameter.** Uses Actix-Session cookie authentication only. |

## Change an outbound address or token

The outbound connection editor shows whether a token is configured. Check the destination before changing a signaling or manager address. To reuse the saved token, confirm and save the address before testing the new destination with that token. Testing a newly entered token uses the value you entered.

If the connection settings have changed elsewhere, review the latest address and confirm your draft again. Keep each token with its intended destination. You can turn off the manager link and keep its saved address and token.

## Role adjudication

The signaling server decides each connection's `remote_desk_type` itself — a client's self-reported role is never trusted:

- A node token admits only a `server` connection. A token declaring `browser` or another role is rejected with **401**; it cannot become an owner session.
- An explicitly empty, duplicate, malformed or invalid token is rejected with **401**, even when an owner Cookie is also present. Credential extraction is independent of optional version metadata.
- A connection with **no token** authenticates via the session cookie and is always a `browser`, regardless of any self-reported role.

The same contract holds on both the open-source signaling server and the enterprise manager.

## Access-grant sessions (device & support codes)

A controller reaches an online host by redeeming an **access code** in the connect box (`POST /api/desk/redeem-code`) — either a permanent **device code** or a short-lived **support code**. A support code may be redeemed again within its TTL for reconnects, with each redemption audited. A redeemed session connects to the host's **regular live connection**; there is no separate "support" upstream.

Because a redeemed session is not the owner, it is **capability-scoped** and enforced **fail-closed by the host**, not by the signaling server:

- **A per-code capability ceiling travels with the session.** The owner configures, per code, a three-state ceiling (allow / ask / deny) over remote control, clipboard, private screen, whiteboard, terminal, file browse, file delete and file transfer. File deletion requires both the browse and delete dimensions to pass; browse alone only permits listing and metadata. An unconfigured code defaults to all-ask, never to full control. See [Access Codes](/guide/access-codes).
- **The effective permission is a three-way meet.** For each action the host takes the stricter of the code's ceiling and its own global `[security]` settings, then — if that result is still "ask" — prompts the local user for live approval. `Deny` anywhere hard-denies; an unset dimension always prompts. (This replaces an earlier fixed rule that denied clipboard, file transfer and whiteboard outright.)
- **Privileged signaling is allow-listed.** Only session-establishment and control-plane frames pass on a scoped session; any frame that could leak host credentials (the `signaling_token` / `manager_api_token`) is denied at the host's signaling gate.
- **The session is time-boxed.** A support code carries a TTL; the host's local user can also end it at any time, and closing it cleans up only that connection.

Minting a support code is a **central-brain (manager) capability** — the open-source signaling server routes connections but does **not** originate support codes. Hosts request support codes over their regular `server` connection. Device-code redemption and capability-scoped enforcement are part of the open-source baseline.

Connection lists contain public metadata without node tokens. An OSS code session can enumerate only its redeemed target while its principal, expiry, revocation state and code generation remain valid. Manager lists require a browser account and current owner or organization access; node tokens cannot enumerate devices. Auxiliary terminal sockets reject connection-list requests.

## Obtaining a host token (`POST /api/tokens`)

A logged-in client that wants to connect as a host (`remote_desk_type=server`) obtains the token it must present via `POST /api/tokens` (called on the session cookie). The endpoint exists with the same request/response shape on both backends, so a client needs no server-type probe:

- **Open-source desk-server** returns the co-located `local_signaling_token` (the same secret the embedded host worker uses). It ignores the request `name` and stores nothing. Registered only in modes with an embedded signaling server (`default` / `signaling` / `service-daemon`); a pure `desk-server` does not offer it.
- **Enterprise manager** mints a per-user token in its token table.

## Outbound transport security

The tokens above authenticate the host to the signaling server / manager, but a token is only as safe as the transport carrying it. When a desk-server dials **out** to a remote signaling server or a manager, the outbound connection is guarded at **connect time** on the resolved IP:

- **Cloud-metadata floor (always blocked).** The link-local metadata range (`169.254.0.0/16`, including `169.254.169.254`) and equivalents are never dialed, under any setting. No switch weakens this.
- **Private / loopback / LAN (always allowed over plaintext).** A self-hosted signaling server on `127.0.0.1`, `192.168.x.x`, `10.x`, etc. commonly has no TLS and its traffic never crosses an untrusted network, so plaintext (`ws://` / `http://`) is permitted.
- **Public addresses (TLS required by default).** When `require_secure_signaling` is on (the default), a **public** target dialed over a plaintext scheme is **refused before any TCP connection is made**, so the access token and all signaling are never sent in the clear across the internet. Use `wss://` / `https://`, or — for a deliberate trusted-network exception — turn the switch off in the **Desk Connection** settings page (`system.require_secure_signaling = false`).

Because the check runs on the resolved IP at the moment of connection (not on the URL string), a domain that resolves to a public address cannot bypass it, and a domain that later rebinds to an internal address is caught on the next dial. The scheme is fixed per dial, so the plaintext-vs-TLS decision is made on a single authoritative DNS resolution with no second lookup. The post-login **Setup Wizard** and the **Desk Connection** page surface a public-plaintext refusal with an actionable message (switch to `wss://`/`https://`, or disable enforcement).

This outbound guard is separate from the model-provider SSRF guard (`ProviderSsrfMode`, `strict` / `relaxed`), which governs a different outbound path (the AI model API) and its own private-address posture.

## Which upstreams the host trusts

A host trusts every signaling server it is configured to connect to — the manager in `manager_url`, the signaling server in `signaling_url`, and its embedded signaling server in `default` and `service-daemon` modes — as a central that may start remote desktop, terminal, and AI operations. Configure only servers you control.

- Remote-access, terminal, and AI control frames must carry a central's stamp, which the host validates against its own identity, the request, and the expiry. Unstamped ones are dropped.
- Command template and blocklist syncs, AI Agent settings, support codes, and access-grant revocations are accepted only on the manager link.
- The host replies to the server that sent the request. It forwards browser traffic through the server that owns the browser connection and drops requests from another server using that connection ID. All connected servers receive device readiness updates. Only the manager receives audit events and support-code requests.
- Put a manager only in `manager_url`. In `signaling_url` it would bypass the credential proof and lease below.

## Notes

- **Browser connections do not carry a token.** They authenticate with the Actix-Session cookie. Handshake query parameters (token, role, and version metadata) are parsed through strict raw-query parsing (`parse_handshake_query`) so duplicate or malformed parameters are rejected rather than silently coerced, and manager signaling routes are excluded from the global Session middleware.
- Client version gate (`CLIENT_VERSION_UNSUPPORTED`, code `126`) and Manager access policy (`CLIENT_VERSION_REJECTED`, code `127`) evaluate independently after credential parsing; version failures never alter credential/role adjudication.
- The `local_signaling_token` is a host credential. It is masked in logs (the `SystemSettings` `Debug` output redacts it and the other secrets) and is never logged in plaintext.
- Tokens for remote signaling and the manager are passed in the WebSocket URL query string. Application access logs record the path without Query or Referer; signaling logs omit raw frames and grant identifiers. Configure reverse-proxy access logs to omit credential-bearing queries too.

## Manager credential proof and local lease

A host connected on the explicit Manager lane sends `SendHeartbeat` every 30 seconds. The Manager returns a correlated `HeartbeatAcknowledged` (with the same `request_id`) and a proof only while the token and owner snapshot remain fresh and valid. The host uses a monotonic 120-second credential lease; a normal OSS/local/remote-signaling acknowledgement never renews it.

- Terminal revocation closes sessions and parks same-token reconnect.
- Recoverable suspension closes sessions but retries the same token with bounded delay (at most about 330 seconds after restoration).
- A stale snapshot or backend outage returns no proof without closing the WebSocket. Existing sessions survive only until the lease; new desktop/terminal admission is retryable at adjacent 2/5/10/20-second intervals for a 37-second window.
- Deletion or expiry normally disconnects sessions within about 90 seconds, with a hard three-minute bound even if the fatal frame is lost.
- Replacing the Manager token creates a new fingerprint. Proof for it cannot renew old-token sessions; those sessions expire within 120 seconds and never resurrect.

These mechanisms are distinct on purpose; mixing them up is a security defect.
