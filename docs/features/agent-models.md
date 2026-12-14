# Model settings and usage

## Configuration

Configure the provider, base URL, model, API key and output format on the **central signaling server**. You can also set **Allow AI to run commands**, the command approval timeout and app operation approval uses here. The server keeps the saved API key out of browser responses, logs and public settings.

| Per-turn limit | Default | Range | How it works |
| --- | --- | --- | --- |
| Reasoning rounds | 200 | 1–1000 | Each model response counts as one round. The limit must be at least the same-tool call limit. |
| Same-tool calls | 100 | 1–500 | Most calls count by tool name. Text reads count separately for each file and starting line, byte offset or search condition. |

Reading a different file or moving to the next page starts a separate count. Changing only the page size, match count or number of context lines counts toward the original limit. Total text reads cannot exceed the reasoning-round limit for the turn. The Desk Server limits concurrent command processes separately.

The **command approval timeout** controls how long a newly suggested AI command waits for owner confirmation. It defaults to **120 seconds** and accepts **30–1800 seconds**. The signaling server freezes the value when it creates the approval, so changing the setting affects only later suggestions. The confirmation card shows this approval window separately from the device-enforced **command runtime limit**, which starts only after approval. Remote access requests have a separate approval timeout.

**App operation approval uses** sets how many times one approval of an app operation can be used. When the agent operates an app, the approval covers that app and the kinds of action in the call. It defaults to **8** and accepts **1–16**; the owner can lower it on each approval card. Changing the setting affects only later approval cards.

A **Test connection** button next to Save probes the provider fields currently shown in the form, including unsaved edits, without persisting them. A text-only provider receives a tiny one-word chat probe; when **Supports image input** is enabled, the same button sends the repository-owned visual probe and succeeds only when the model reads its marker. The result reports the validated `text` / `image_input` capabilities.

A blank API-key field reuses the stored secret; a newly entered key is used only for the probe until Save is selected. The API key stays server-side throughout.

The wire protocol is explicit and fail-closed: select `open_ai_chat_completions` or `anthropic_messages`; an empty, unknown, or reserved value is shown as unsupported and cannot be saved or tested. Standard, DeepSeek, Anthropic adaptive/manual, and Custom presets only populate explicit request options. The runtime never guesses behavior from a model or vendor name.

New OSS configurations and presets default to a 65536-token runtime output limit. Standard uses `{}`, DeepSeek explicitly disables thinking, and Anthropic adaptive uses `display: omitted`. Connection tests use the same runtime output limit; there is no separate probe output budget. The manual preset is editable. Its thinking budget must be smaller than the effective output limit from the model runtime and terminal completion policy; the server validates this on save and use. Existing explicit output settings keep their saved values.

After a successful save, the model settings page uses the returned configuration revisions for subsequent saves. If another page or process changes the configuration, saving reports a revision conflict: refresh the page, review the latest settings, and save again. Failed saves show the backend reason and retain unsaved inputs.

The form also requires a **history context byte budget** (`max_context_bytes`) between 4 KiB and 16 MiB. System prompts, tool definitions and request framing reserve part of this value; the remainder bounds serialized history, including tool calls/results and required replay state. Server-only metadata and inline image data-URL/Base64 payloads do not consume the text budget. Images have a separate limit of 400,000 decoded bytes each, with at most four images per model request.

Image-like strings embedded in ordinary text or tool arguments still count as text. This byte budget is not the provider's token context window. Neither the application nor the small connection probe can discover the true limit of an arbitrary compatible endpoint, so enter a conservative value from the upstream model documentation and actual request composition. Probe observations are revision-bound and become visibly stale after configuration changes.

Reasoning/thinking is private protocol state rather than answer text. Readable reasoning in committed agent messages appears in a collapsed Thinking section; opaque replay data is not shown. When exact tool continuation requires it, the signal server may persist an opaque replay envelope (such as DeepSeek `reasoning_content` or ordered Anthropic thinking/redacted-thinking signatures and tool blocks). The opaque replay data is excluded from transcript responses, content-safety input, and logs, but can add to provider token usage.

Long conversations remain fully persisted and visible. After the configured high watermark is crossed, only a group-safe trailing window is sent to the model and that turn shows an inline notice explaining that older history was not sent. Nothing was deleted from the visible record. If the newest indivisible message/tool group alone exceeds the budget, the request fails with `AI_CONTEXT_ITEM_TOO_LARGE`; raise the configured budget or shorten the new input and retry.

Each device additionally keeps two **local** controls in its own settings: an **Allow AI to run commands** switch (while it is off, no AI command runs on that device whatever the central grant) and an **evidence collection policy** (`allow_logs` / `allow_screen`, the device's final say over what evidence may leave it).

The evidence collection policy allows screenshots by default (`allow_screen = true`) and disables logs by default (`allow_logs = false`). Explicitly saved opt-outs are preserved. Allowing screenshots does not grant a conversation permission; actual collection still requires the applicable authorization.

On Linux and macOS, the same local AI policy page also controls **one-shot PTY execution** for approved commands that need standard input. It is a machine-wide setting and is enabled by default; turning it off blocks new PTY dispatches but does not terminate a command that is already running. **Interactive elevation** is a separate, default-off subordinate setting available on Linux only.

It remains disabled in the UI until the ServiceDaemon root-containment path is available. macOS does not support interactive elevation, so interactive `sudo` or `doas` commands are refused there. PTY input is relayed as ordinary bytes: the remote program controls terminal echo, and LCXBOX does not identify, retain, or add a separate password field for that input.

## Output token settings

Ordinary input and its subagents have no additional cumulative token ceiling; usage is still recorded. Planning uses the pinned model's runtime output limit. Call counts, deadlines, permissions and context size bounds still apply. Goals keep their explicit finite budget or disabled-token-budget setting; scheduled runs use their frozen finite contract. A source group's allowance is frozen at creation, while goals continue applying the current policy at their existing checkpoints.

Settings / Context management exposes summary maximum output tokens (default 16384). Settings / Terminal completion exposes completion maximum output tokens (default 512). Each call uses the smaller of its positive purpose limit and the model runtime limit. Edits affect subsequent bindings or new requests. Window mode retains the summary value without generating summaries. These settings live in config.toml and survive a runtime database rebuild.

If the model truncates a summary, the conversation reports that the context summary output was truncated. Original history is retained and no incomplete checkpoint is committed. Increase summary maximum output tokens in Context management and check the AI model runtime output limit before continuing; reasoning may also consume output tokens. Other compression failures keep the general compression error, and model calls are not automatically retried.

AI approval can use historical attachment references and text pages already read. References do not automatically expand the original attachment. Released pages provide only their read receipts, and historical evidence does not restore expired control references or grant new action permissions.

## Check usage

Device owners can open [Model call metrics](/features/model-metrics) from **Usage** to inspect call errors, tool parameter checks and Token usage. Statistics may be incomplete in exceptional situations and are for reference. The page does not store conversation content or recalculate earlier calls.

## Thinking replay, clearing and short references

Select an explicit reasoning contract in model settings. Standard OpenAI Chat Completions omits `reasoning_content`; DeepSeek retains complete thinking from retained turns, including final answers, and supports explicit low/high/max effort. Unknown compatible gateways use conservative replay, without model-name inference. Anthropic Messages retains original signed thinking, redacted-thinking, text and tool blocks unchanged.

Anthropic native thinking clearing is optional and disabled by default. Keep a positive number of recent thinking turns or all thinking. Requests send `clear_thinking_20251015` through `context_management` with the beta header. Visual controls and advanced JSON edit the same options; cache settings and numeric budgets are preserved. Presets preserve your runtime output limit.

Enable prefix binding only when required by the provider. Actual system, tools and message prefixes are checked. Invalid completed thinking is omitted only in the sending view; original history stays intact. A protected tool chain that requires a changed prefix stops explicitly. Dynamic tools and runtime prompts cannot guarantee this binding.

Once whole-replacement checkpoint compaction runs, the model continues from the new non-authoritative summary, original request anchors and rebuilt runtime state without being blocked by an earlier thinking-chain prefix.

The context ring shows the local request byte budget, rather than a provider-window percentage. Details separately show the latest main-agent call's actual input tokens (including applicable cache reads/writes once), output reasoning tokens, wire bytes and native clearing receipt. Missing or untrusted counters remain unknown. Previous observations show their time/stale state and do not block new messages. Cleared tokens are never subtracted again from input usage or billing.
