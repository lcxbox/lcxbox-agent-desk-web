# Troubleshooting

## Troubleshooting incomplete responses

An output-token-limit error means the provider explicitly reported `length` or `max_tokens`. Check the output budget in model settings and gateway limits; the model's advertised maximum is not the request budget. Malformed responses or abnormal completion statuses are reported separately and their tool calls are never executed. Server model-call logs include the completion reason, actual request output limit and token usage.

Missing reasons appear as `missing`, unknown values as `unrecognized`; response bodies and credentials are not logged.

Screen IDs returned by desktop inspection are opaque references. When selecting a display explicitly, copy its ID unchanged into the exact screenshot permission and execution; a single attached display may be selected automatically. Native OS display names are resolved on the device. A denied request is a refusal, not a delayed approval. A mismatched exact input must be corrected to the current approved arguments; stale window references require fresh inspection and authorization for the replacement target.

On Windows, a one-shot display screenshot retries the same authorized display once using GDI when DXGI reports a removed GPU device. Permission errors do not trigger this fallback; window capture and saved desktop-streaming settings are unaffected.

Screenshot safety uses a separate native accessibility scan rather than the bounded UI results sent to the model. On Windows, both display and window capture inspect protection and visibility metadata, including WebView descendants, without reading text or values. Visible password controls block capture; traversal or property failures report an incomplete safety check and remain blocked, rather than claiming protected content was detected.

## Launch diagnostics and service queries

Application receipts distinguish authorization, target resolution, environment preparation, helper startup and native application creation. They preserve the OS error domain, code and readable message when available. On Windows, ordinary launches that require elevation fail directly; administrator launches require an already usable elevated user token. The tool never requests UAC or uses SYSTEM. Native OS refusal is not an owner-approval denial.

A disconnected submission or unconfirmed result remains unknown: inspect actual state before attempting another launch.

Failed commands retain captured, redacted output: separate stdout/stderr or combined PTY output. Receipts report whether execution started, a nullable exit code, signal information and stage-specific diagnostics. Missing exit evidence is never fabricated as exit zero. Nonzero exit, timeout, cancellation, output-read failure and process-tree cleanup failure remain distinct. Large output continues to use conversation attachments; attachment storage failure does not rerun the command.

`system_list_services` combines name keywords with platform-native filters: Windows `start_types` (such as `auto`, `manual`, `disabled`); Linux `unit_file_states` (such as `enabled`, `static`, `masked`) and `scope=system/user/all`; macOS `launch_policies` (such as `run_at_load`, `keep_alive`, `scheduled`). Values within an array are OR alternatives; names and type filters combine with AND. Omitting types selects all types. With no search conditions, explicitly set `allow_unfiltered=true`.

Linux disabled does not prohibit starting a unit; macOS policies marked disk describe configuration, not verified effective runtime policy.

Pagination counts matching results, defaulting to 50 entries and allowing up to 200, with a 32 KiB JSON page limit. Continue with unchanged filters and `next_cursor`; normal empty pages never have a continuation cursor. `complete=false` and `errors` report incomplete queries or unavailable inspected metadata, not absence. Changed candidates or scope invalidate the cursor and require restarting the query. Pages are live observations, not an atomic snapshot. Queries never change service configuration.

## Security

Device-read failures marked unsafe for the model become a generic tool failure before further model calls or conversation persistence. Internal error details are not included in that message.

The full set of invariants — server-side authority, credential replacement before model requests, server-only keys, and metadata-only audit — is documented in the [AI Security Model](/security/ai-security-model).

## Background tasks and unknown outcomes

In the Web UI, “Command result (from device)” is collapsed by default; select its title to expand it. Standard receipts show the exit code, execution time, and stdout/stderr; terminal mode retains combined output. Empty output, truncation, and redactions are labeled. The original receipt can be expanded separately. Non-JSON or unrecognized formats are shown unchanged, without altering the saved result or AI interpretation.

If review fails, check permission history to see which actions ran. The service makes one extra correction attempt by default for a malformed review response. A refusal, timeout, interrupted connection or unknown outcome does not trigger format correction. Check the device before repeating a send or write whose outcome is unknown.
