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

You can save up to 32 named **gateway profiles** and switch between them at the top of the model settings page. When saving a new profile, choose whether to supply a new key, save without a key as an incomplete draft, or copy the key from the active slot or another saved profile that shares the same protocol and normalized `base_url`. Probing an inactive profile or unsaved edits runs a candidate-only check without modifying the active gateway observation; activating a complete profile updates the active slot immediately for subsequent turns. Clearing an active slot's API key keeps the remaining endpoint and profile settings intact while disabling live routing until a new key is saved or another complete profile is activated. On **Settings → Settings explorer**, endpoint fields (`wire_protocol`, `base_url`, `api_key`) and unconfigured initialization remain read-only and redirect to the model settings page.

Choose `open_ai_chat_completions`, `open_ai_responses` or `anthropic_messages` to match the provider's API. The service URL and model name never select a protocol automatically. Check that existing models support a new protocol before switching.

For **Responses**, enter the API root, for example `https://api.openai.com/v1` or `https://api.deepseek.com`. The application appends only `/responses`. The gateway must support server-sent events (SSE) and `max_output_tokens`. The OpenAI Responses preset requests encrypted reasoning items for subsequent tool calls. DeepSeek Responses replays plain-text reasoning and its preset turns thinking off with `reasoning.effort` set to `none`. Enable thinking only after confirming that the provider supports the selected replay format. For a compatible endpoint that needs no reasoning, select the conservative contract. Responses rejects Chat's `reasoning_effort`, Anthropic cache breakpoints and signature binding.

New OSS configurations and presets default to a 65536-token runtime output limit. Standard uses `{}`, DeepSeek explicitly disables thinking, and Anthropic adaptive uses `display: omitted`. Connection tests use the same runtime output limit; there is no separate probe output budget. The manual preset is editable. Its thinking budget must be smaller than the effective output limit from the model runtime and terminal completion policy; the server validates this on save and use. Existing explicit output settings keep their saved values.

After a successful save, the model settings page uses the returned configuration revisions for subsequent saves. If another page or process changes the configuration, saving reports a revision conflict: refresh the page, review the latest settings, and save again. Failed saves show the backend reason and retain unsaved inputs.

The form also requires a **context window in tokens** (`max_context_tokens`) between 4,096 and 10,000,000 tokens (quick presets: `64K`, `128K`, `200K`, `256K`, `1M`). System prompts, tool definitions and request framing reserve part of this window; calibrated input tokens trigger release/compaction at the configured `compression_trigger_percent` (default 80%, leaving room for output). Inline images count at a fixed token estimate per image and have a separate limit of 400,000 decoded bytes each, at most four images per request.

Image-like strings embedded in ordinary text or tool arguments still count as text. A 16 MiB HTTP wire-body limit remains enforced internally as a transport guard. Neither the application nor the small connection probe can discover the true limit of an arbitrary compatible endpoint, so enter the nominal window from upstream model documentation. Probe observations are revision-bound and become visibly stale after configuration changes.

Reasoning/thinking is private protocol state rather than answer text. Readable reasoning in committed agent messages appears in a collapsed Thinking section; opaque replay data is not shown. When exact tool continuation requires it, the signal server may persist an opaque replay envelope (such as DeepSeek `reasoning_content` or ordered Anthropic thinking/redacted-thinking signatures and tool blocks). The opaque replay data is excluded from transcript responses, content-safety input, and logs, but can add to provider token usage.

Long conversations remain fully persisted and visible. After the configured high watermark is crossed, only a group-safe trailing window is sent to the model and that turn shows an inline notice explaining that older history was not sent. Nothing was deleted from the visible record. If the newest indivisible message/tool group alone exceeds the budget, the request fails with `AI_CONTEXT_ITEM_TOO_LARGE`; raise the configured budget or shorten the new input and retry.

Each device additionally keeps two **local** controls in its own settings: an **Allow AI to run commands** switch (while it is off, no AI command runs on that device whatever the central grant) and an **evidence collection policy** (`allow_logs` / `allow_screen`, the device's final say over what evidence may leave it).

The device allows screenshots by default (`allow_screen = true`). Container logs and raw inspection details are disabled by default (`allow_logs = false`). This switch does not affect the container list or commands. Saved choices are preserved. Each request still needs authorization.

On Linux and macOS, the same local AI policy page also controls **one-shot PTY execution** for approved commands that need standard input. It is a machine-wide setting and is enabled by default; turning it off blocks new PTY dispatches but does not terminate a command that is already running. **Interactive elevation** is a separate, default-off subordinate setting available on Linux only.

It remains disabled in the UI until the ServiceDaemon root-containment path is available. macOS does not support interactive elevation, so interactive `sudo` or `doas` commands are refused there. PTY input is relayed as ordinary bytes: the remote program controls terminal echo, and LCXBOX does not identify, retain, or add a separate password field for that input.

## Native on-demand tool loading

This option defaults to off and applies only to agent models. Anthropic Messages requires support for deferred tool references. Responses requires client-side tool search. Models with signed thinking bound to the request prefix use the standard loading mode. Approval and completion calls ignore this setting.

1. Save the connection and model. A connection test checks the basic response and any declared image capability.
2. Verify the endpoint and model in an isolated environment. On a test device with no sensitive data, ask the agent to check system information and then list processes. Ask a follow-up question and resume the task. Check that the agent can call the newly loaded tools and still use the previous result and approval records. Leave the option off if the provider ignores deferred loading or rejects the reference format.
3. After verification, edit the saved agent model, enable **Native on-demand tool loading**, and save. Changes to the connection or model profile require verification and activation again. If a save conflicts with another edit, reload and check the latest settings.

The application chooses a loading mode for a new session or model source. Changing the switch alone leaves ongoing tasks in their original mode. Context compression, tool definition changes and revoked access can require rebuilding the available tool list, which can reduce prompt cache hits. Check actual usage reported by the provider. If a request is rejected, review task receipts and endpoint compatibility before disabling the option and starting a new session.

## Output token settings

Ordinary input and its subagents have no additional cumulative token ceiling; usage is still recorded. Planning uses the pinned model's runtime output limit. Call counts, deadlines, permissions and context size bounds still apply. Goals keep their explicit finite budget or disabled-token-budget setting; scheduled runs use their frozen finite contract. A source group's allowance is frozen at creation, while goals continue applying the current policy at their existing checkpoints.

Settings / Context management exposes summary maximum output tokens (default 16384). Settings / Terminal completion exposes completion maximum output tokens (default 512). Each call uses the smaller of its positive purpose limit and the model runtime limit. Edits affect subsequent bindings or new requests. These settings live in config.toml and survive a runtime database rebuild.

If the model truncates a summary, the conversation reports that the context summary output was truncated. Original history is retained and no incomplete checkpoint is committed. Increase summary maximum output tokens in Context management and check the AI model runtime output limit before continuing; reasoning may also consume output tokens. Other compression failures keep the general compression error, and model calls are not automatically retried.

AI approval can use historical attachment references and text pages already read. References do not automatically expand the original attachment. Released pages provide only their read receipts, and historical evidence does not restore expired control references or grant new action permissions.

## Check usage

Device owners can open [Model call metrics](/features/model-metrics) from **Usage** to inspect call errors, tool parameter checks and Token usage. Statistics may be incomplete in exceptional situations and are for reference. The page does not store conversation content or recalculate earlier calls.

## Thinking replay, clearing and short references

Select an explicit reasoning contract in model settings. Standard OpenAI Chat Completions omits `reasoning_content`; DeepSeek retains complete thinking from retained turns, including final answers, and supports explicit low/high/max effort. Unknown compatible gateways use conservative replay, without model-name inference. Anthropic Messages retains original signed thinking, redacted-thinking, text and tool blocks unchanged.

Anthropic native thinking clearing is optional and disabled by default. Keep a positive number of recent thinking turns or all thinking. Requests send `clear_thinking_20251015` through `context_management` with the beta header. Visual controls and advanced JSON edit the same options; cache settings and numeric budgets are preserved. Presets preserve your runtime output limit.

Enable prefix binding only when required by the provider. Actual system, tools and message prefixes are checked. Invalid completed thinking is omitted only in the sending view; original history stays intact. A protected tool chain that requires a changed prefix stops explicitly. Dynamic tools and runtime prompts cannot guarantee this binding.

Once whole-replacement checkpoint compaction runs, the model continues from the new non-authoritative summary, original request anchors and rebuilt runtime state without being blocked by an earlier thinking-chain prefix.

The context ring shows **total input tokens / model context window**, switching to warning color and triggering release/compaction at the configured trigger threshold. Details show the usage source (provider anchored + calibrated or local calibrated estimate), reserved token shares, signed calibration delta and the latest main-agent call's actual input tokens (including applicable cache reads/writes once), output reasoning tokens, wire bytes and native clearing receipt. Missing or untrusted counters remain unknown. Cleared tokens are never subtracted again from input usage or billing.
