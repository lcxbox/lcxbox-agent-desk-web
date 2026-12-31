# Signaling Protocol

Signaling carries SDP / ICE exchange and a set of control messages over WebSocket. The shared protocol models live in `signal-facade/`, and the signaling server itself is in `signal/`.

## Message Types

Signaling messages are modeled as the `SignalingType` enum in `signal-facade/src/model/signal.rs`. Each variant has a **unique integer value** and is handled exhaustively in `handle_message` in `signal/src/service.rs` — there is intentionally **no `_ =>` catch-all**, so the compiler enforces that every type is handled.

## Authentication

Signaling endpoints authenticate differently depending on who connects — see [Signaling Authentication](/security/signaling-auth). In short:

- Desk Server → Signaling uses a token in the WebSocket URL query string.
- Browser → Signaling uses the Actix-Session cookie, with **no token parameter**.

## Adding a New Signaling Type

1. Add a variant (with a unique integer value) to `SignalingType`.
2. Handle it in `handle_message` — add a forwarding branch or a dedicated match arm.
3. Update the frontend: regenerate the client and add an `onMessage` handler in the frontend RTC hook.

See the [Module Map](/reference/modules#adding-a-new-signaling-type) for the cross-cutting checklist.

## Connection discovery

`GET /api/desk/connections` returns the same `RestResponse` envelope on OSS and Manager: successful discovery has `success: true` and `data: []` for an empty list. A failed read has `success: false` and must not be displayed as an offline device or an empty device list. Manager reports shared-store unavailability with code `109` and corrupt records or database failures with code `1`. The WebSocket `FetchConnections` operation returns a correlated `ConnectionsFetched` on both success and failure; clients check `response_state` before decoding the list.

## Peer reports

Only `browser` and `server` are signaling roles. Host credentials authenticate `server`; authenticated Cookie identity decides browser authority and display name.

`ConnectionModel` separates `version_info` (API version, build number, commit hash and debug marker), `peer` (role, operating system and display name), `exec_capabilities`, and `ai_agent_settings`. An absent version report is `null`, and an absent OS report is `Other`. A false debug marker does not prove a release build. Capability and settings checks remain independent of API version.

Node credentials stay in the handshake query and are never part of connection metadata. The private host registration carries the client identity, verified shell names, PTY support, runtime ceiling and agent settings. Shell names use CSV only in the URL query; public capabilities use an array. Source repository URLs are not reported.

A server connection has a stable `device_id`: OSS uses the persisted client identity, and Manager uses the registered device UUID. This identifier does not authorize access. Per-connection `connection_id` changes after reconnect. Chrome extension attachment uses local Chrome Native Messaging rather than WebSocket pairing.

Browser desktop, file and terminal connections share one client build report. `ServerInfo.ai_agent.device_settings` declares whether this HTTP host implements device AI settings updates; clients do not infer that capability from the presence of a device ID.

## Protocol Version, HTTP Headers, and Handshake Gate

- **Current protocol major version**: `api_version = 1`.
- **Client version reporting**: HTTP requests (including REST, Kubb, and support SSE streams) send `X-Lcxbox-Api-Version`, `X-Lcxbox-Build-Number`, and `X-Lcxbox-Os` headers; WebSocket signaling, terminal WebSockets, and Exec-PTY WebSockets include the corresponding `api_version`, `build_number`, and `operation_system` query parameters.
- **Server header and minimum floor (`126`)**: REST and signaling endpoints return `X-Lcxbox-Server-Api-Version`. Clients below the server's supported `api_version` floor or carrying malformed version numbers are rejected with `CLIENT_VERSION_UNSUPPORTED` (`126`) and stop automatic WebSocket reconnects until upgraded or retried.
- **Manager access policy (`127`)**: On Manager, platform-admin deny rules reject matching clients with `CLIENT_VERSION_REJECTED` (`127`) and disconnect matching live sessions.

## Independent Remote Signaling Link Recovery

On open-source / standalone hosts, outbound remote signaling (`signaling_url`) exposes an independent status and recovery surface (`GET /api/desk/remote-signaling-link/status` returning `RemoteSignalingLinkStatus`, and `POST /api/desk/remote-signaling-link/retry`) separate from the Manager link status. When the remote signaling link enters a fatal refusal state (such as `126` / `127` or an authentication rejection), administrators can inspect its state and trigger manual recovery without affecting Manager link diagnostics.

## Video Encoder Capabilities and Fallback

`RemoteAccessInitializedData.video_encoder_capabilities` and `SuggestedSessionSettings.video_encoder` use forward-compatible wire items so controllers distinguish omitted capabilities (legacy fallback) from explicit empty/unknown capability sets. If the controller and host share no known compatible video encoder, the controller blocks sending an incompatible video Offer while still allowing a non-video Offer for file management.

## Desktop frames, annotations and action interruption (662–668)

The trusted central host and device use dedicated signals to verify and revoke frame access, display read-only annotations and interrupt actions. Verification replies and revocation notices carry `revocation_generation` to identify invalidated frame permissions.

| Value | Variant | Role | Direction and semantics |
| --- | --- | --- | --- |
| `662` | `VerifyDesktopObservation` | Request | Central host → device daemon: verify one live remote-desktop session still permits desktop observation |
| `663` | `DesktopObservationVerified` | Response | Device daemon → central host: reply allowed or a closed deny reason (correlated by `request_id`) |
| `664` | `DesktopObservationStateChanged` | Notification | Device daemon → central host: active revocation for session close, media pause, secure desktop, policy withdrawal, video source change, or `SensitiveContentDetected` |
| `665` | `DisplayCollaborationAnnotation` | Request | Central host → device daemon: display or clear transient read-only annotations bound to the owner's live session |
| `666` | `CollaborationAnnotationDisplayed` | Response | Device daemon → central host: reply displayed/cleared or a closed deny reason (correlated by `request_id`) |
| `667` | `InterruptDesktopActions` | Request | Central host → device, interrupt actions for the specified scope or control revision |
| `668` | `DesktopActionsInterrupted` | Response | Device → central host, success or failure with the original `request_id` |
