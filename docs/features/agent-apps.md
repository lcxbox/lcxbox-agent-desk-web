# App actions and screenshots

## Inspect applications and controls

In a multi-device conversation, ask the agent to capture a display or an application window on a selected device. For example, ask it to capture the Calendar window on your Mac. The agent looks up the window on that device before requesting capture. Independent window capture is available on Windows and macOS. Screenshots require a model that accepts images and appear as thumbnails in the conversation. To attach a file or application context yourself, open the agent from that device.

On macOS, **List applications** returns regular desktop app names and lifecycle-bound selection references. Select an app to read its windows and controls even while it is in the background. Listing does not inspect every app’s UI or activate an app. AI can use the same selection flow after read approval; actions require separate confirmation. Foreground changes preserve the selected application identity, but process restarts require a fresh selection; local policy changes still fence access.

Apps may expose incomplete Accessibility data; an empty observation does not prove an app is closed.

On Windows, click **List applications** and select an app by its executable name. Each process with a visible window on the current desktop appears once. When you select a window, the agent inspects only that window. With permission, it can also interact with controls in embedded content. Select a separate pop-up window to inspect it.

If the agent cannot reliably identify a control, it skips that control and continues looking for others. Results are marked incomplete if the agent skips controls or reaches a read limit. Select the target again if the app restarts, the window closes, or the control moves to another window.

On Windows, the agent can press a button or change a field without first moving keyboard focus to it. If you ask the agent to focus a control, it still does so explicitly. The application itself may also bring a window to the front, for example when opening a dialog.

Window screenshots on Windows require separate authorization and return a PNG of the selected window only. The safety check covers the entire window, including areas skipped during control inspection. The agent refuses capture if the window is minimized, closed, or replaced, if a password field is visible, or if the safety check cannot finish. It never switches to a full-screen capture. Background input depends on device support.

Windows controls that expose UIA semantic scrolling show Scroll content in their observed actions. Semantic scrolling targets that control without activating its window: each axis accepts 0 (none), ±1 (small), or ±2 (large), with positive values moving right/down. At least one axis must be nonzero. Unsupported axes are rejected; there is no mouse-wheel fallback. Semantic and background scrolling require separate tool approvals; background scrolling retains its pixel units.

Inspect the result after execution. macOS controls without semantic scroll support do not advertise this action.

Native UI requests have a bounded wait. Batches stop at the first error and distinguish definitely not started, partially dispatched, and unknown outcomes. Receipts count completed steps. The collapsed tool card shows whether execution never started, earlier steps were dispatched, or the outcome is unknown. Requests that expire before starting are removed from the queue and reported as definitely not started.

A timeout after execution starts does not prove cancellation or absence of effects: inspect the current UI and run result before choosing another operation, and do not replay the original operation automatically. New native UI requests are temporarily rejected while the original call is still running. Cancellation, an expired writer lease, or a local policy change prevents further UI mutations that have not yet been dispatched.

On Windows, the agent can set a slider or numeric field within its allowed range if the control supports it. Check what the number means and which units it uses. For an expandable control, ask the agent to open or close the list. After opening it, the agent can inspect and select an option. Setting a number and expanding or collapsing a control each require the corresponding permission for the app.

For example, moving to the next month in a calendar only changes the month in view. Before saving an event, check the date and start and end times selected in the form.

Setting text or numbers, expanding or collapsing controls, toggling switches, focusing and selecting items all report [the state of the target control](#ui-checks). Clicks, scrolling and background input still need a separate observation to confirm their effects.

The observation card shows focus, item selection and text selection separately when the app reports them. For example, a list item may still be selected while the title field has focus. Before deleting, check whether the action will remove the item or the selected text. Unavailable states are omitted.

By default, the agent inspects ordinary controls. Ask it to check menus or both if it cannot find the target. On macOS, select the application to inspect its menu bar. A window selection covers only menus inside that window.

App, control, process and service searches use a case-insensitive regular expression in `query` by default. For example, `^(Save|Apply)$` matches a whole field. Set `regex: false` to find a literal substring.

Specify the display for a full-screen capture. To limit unrelated content, choose an application and window instead. Both require appropriate permission.

Desktop UI action permission batches include desktop session and UI reads on the current device by default, excluding screenshots, so the agent can check the result afterward. Included reads use the action request duration and allow up to 16 calls each. They are separately displayed and selected by default; the owner may shorten, narrow, or deny them. Existing narrower read requests are preserved.

Native UI actions require an approved application scope and action set, bounded by remaining uses until revoked; exact target/action approval is no longer supported. Reads and actions can be revoked separately; every call still checks conversation authority, application ownership, and local capability.

## Conversation screenshots and context

AI Agent screenshots are stored as separate conversation attachments. Reloading, reconnecting, and context compression do not delete them. The conversation lets you view full images, load more images, or delete an individual image. The stored image is the reviewed screenshot supplied to the model for that tool call; a new capture never substitutes for a historical image. Pixels discarded by earlier versions cannot be recovered.

Images enter model context only when needed. Text history retains the original tool-call reference; compression does not clean up attachments. The agent can use `conversation_read_attachment` to retrieve an image using the `attachment_id` in its historical result. Retrieval checks the current model destination and applies image safety review again. After a model change, this conversation's images remain readable by the new model; historical images neither restore expired UI references nor count as fresh screen observations.

Each image can contain up to 400,000 bytes. Images, JSON and text share a 100 MiB limit per conversation. When space runs out, the least recently accessed attachments are removed first.

Images follow conversation retention. Deleting an image or its conversation immediately removes access. Cleanup runs in the background. Context compression and permission expiry leave images intact.

To reduce context use, the agent should prefer known element references or a `query` across native identifiers, roles and names after its initial UI read. The server sets each approval scope from the call. Inactive grants are grouped by tool and state, while active exact action arguments remain available for verification. Permission expiry does not prematurely trim historical tool results.

## Check the outcome in the app

On macOS, semantic UI actions relocate and validate the original process and element after approval. Human clicks, key presses, drags and scrolling preempt execution, while simply moving the pointer does not. Approval clicks do not erase semantic target identities. Coordinate snapshots and worker restarts retain their invalidation rules. When a native action fails or its effects are uncertain, the agent receives its error and inspects the current application state.

The agent can plan a new authorized action after reviewing the result. You do not need to acknowledge or close the earlier record. Avoid repeating an operation whose effects are uncertain.

Unresolved operation cards show the operation category, receipt uncertainty, and checking steps. Request and execution identifiers remain in collapsed troubleshooting details. The card states when no specific error reason is available.

Failed or unresolved actions show the original request reason associated with the grant actually reserved for that execution. The link uses server work and grant-use records, never timing or approximate input matching. A reason explains the intended operation, not its error cause, and grants no new authority.

### Stable UI element identities

The agent can inspect a single known control within a specific app, window or parent control. If the control has expired or falls outside that scope, the agent needs to locate it again. Retrieving an earlier screenshot does not refresh a control or grant permission to interact with it.

The agent keeps the results of control queries it requests together. A later successful query under the same app, window or control can replace older results in the model’s context with references, even if the search terms differ or the new results are incomplete. The agent can retrieve those earlier observations. Screenshots taken alongside them remain available separately. Ask the agent to check the control again for its current state.

After switching windows, verify that the app and control are still the intended targets. Inspect the interface again if the control disappears or the window is recreated.

Desktop references follow native object lifetimes, with no fixed expiry. Re-reading an unchanged application or control preserves its ID and reuses its stored mapping. Objects destroyed or recreated, applications restarted, and worker/session replacement invalidate references; current native ownership and authorization are still checked before execution. Permission duration and uses follow the owner’s approval and are never shortened by a reference deadline.

The bounded store reclaims invalid UI mappings when needed and rejects new allocations if capacity remains exhausted, preserving existing live IDs.

### Conversation grants and native value types

Grants apply to the current conversation and approved scope. Ordinary follow-up messages such as “continue” do not themselves invalidate grants. New user input starts a new tool-detail focus; continuations within the same input retain the loaded set. Usage limits, revocation and exact action inputs still apply.

When permission is missing, the agent calls the tool directly and waits for the approval card instead of asking for another confirmation in chat; calls of one step whose inputs are already known appear together as one approval group.

On macOS, `set_value` preserves the native value type: text uses strings, numbers require finite decimals, and dates accept RFC3339 with an explicit offset, `YYYY-MM-DD` (preserving local time), or `HH:MM[:SS]` (preserving the local date). Reads expose dates with their time zone offset. Invalid formats and unsupported types return actionable errors before any write.

### How to interpret the result {#ui-checks}

The device checks the value it just entered or the state of the switch it operated. For focus and selection, it checks only whether the target control has focus or the target item is selected. A switch already in the requested state stays unchanged. Each check describes that step at that moment. Matching fields usually need no further inspection. Saving or sending still requires separate confirmation.

Local comparison is part of the authorized action. It runs when the device allows observation, even if you decline a separate UI read. It reports only the comparison result, keeps the observed content on the device and consumes no separate read allowance. Viewing the actual content still requires read permission.

If the app updates slowly, the device can [recheck the same control](../config/config-toml.md#ui-readback) without repeating the write. A mismatch identifies the submitted step that differed from the requested state. If the last step cannot be checked, it remains submitted and unverified. In either case, remaining planned writes stop. Inspect the relevant control before deciding what to do next.

### Application-scoped permission and control search

When the agent runs native UI actions, the approval card grants an application scope in the current conversation for the observed application and the kinds of action in that call. The card shows the application name obtained from device observations and the permitted click, select, focus, toggle or fill actions. Owners can narrow actions and uses. Every operation still checks conversation authority, the control’s actual application and process identity.

Other applications, raw mouse/keyboard input and screenshots are outside this action permission; desktop reads appear as separate review items. Application restart requires fresh observation and approval; reference age does not shorten permission. Native UI actions exclusively use application-scoped approval.

Ordinary messages, permission continuations and conversation schedule resumes restore tools from effective database grants. A new message does not discard existing permission. A call with invalid arguments creates no approval card; the agent receives a tool error it can correct.

The agent calls the tool it needs directly. When no current approval covers that exact call, it waits for an approval card instead of running, and separate requests you send meanwhile are queued. Once approved, the server runs that same call and the agent continues with its result; the agent does not call it again. If the card is refused, expires or the request is stopped, the call is recorded as not executed. Changed arguments need a new approval. Loading tool details does not create an approval card.

When the agent makes several calls in one step, the cards for every call whose details are already known appear together as a group, labeled in the order the calls run. A call that depends on the result of an earlier call asks for approval later, when the agent reaches it. The agent continues only after every card in the group is decided. It then runs the approved calls in order. Refusing a card skips only that call; the other calls of the step still run.

Only calls on the same device form a group, and a group has a size limit; calls that do not fit ask for approval when the agent reaches them. A single request shows as a normal card, and cards in a scheduled run appear one at a time without a group. The group header shows “N approvals for this step” and “n of N decided”, and each card is labeled “Step i of N”.

The bar at the bottom of the group holds **Approve all** and **Deny all**, with a note on when the approvals take effect:

- **Approve all** sends, card by card, what each card's own approve button sends with its default selection; items a card cannot approve are denied. Interactive terminal commands and cards under AI approval are left for their own decision; the header then shows “Interactive commands still to approve on their own card: n”.
- **Deny all** denies every card you can decide, interactive commands included.
- Both decide the cards one at a time and stop at the first decision that is not accepted. The decisions already made stay, and the group shows where it stopped.

Approvals in a group take effect, and their time limits start, only when every card in the group is decided. Until then an approved card shows that it is waiting for the rest of the step. If you send a new message or stop the agent before the group is decided, its approvals grant nothing.

The server sets the scope of each card from the call. Commands, sends, file changes and other actions with side effects are approved once for their exact arguments. Read-only device tools are approved for reuse: the maximum use count for ordinary reads and three uses for screen capture. An app operation is approved for the observed application and the kinds of action in that call (for example, invoke and set value), with a use count from the **App operation approval uses** setting (default 8). Cards last 300 seconds by default.

The owner can narrow any card, and the agent cannot request a wider scope.

A card bound to exact content, such as a command, explains the binding in one sentence, “This approval covers exactly what is shown above; any change needs a new approval.”, instead of listing binding fingerprints (`<kind>:sha256:…`) in its scope; the raw values are in the collapsed **Technical details**.

When automatic approval has granted an application scope, plain button presses (`invoke` only) in that application run under the scope without another AI review. This reduces false denials, but a mistaken press inside the approved application is not stopped by a per-batch review. Other UI actions and background input are still reviewed per batch. Once the reviewer has independently denied the same operation three times within one request, the agent stops submitting it. The limit applies to the same device, target and parameters. Other operations and targets remain eligible for review. A new request starts a new count.

On a denial, including an AI review of a permission request, the agent receives the denial category, its suggested next step and the reviewer's reason. When the material the review relied on can no longer be traced to its source, for example because it was deleted or rewritten, the agent receives only the category and next step; the reason stays in the AI approval record.

Tool calls appear in conversation order as collapsed records. Expand a record to inspect the tool name, input, and returned output (including errors). Live records update when results arrive, and saved records remain available when reopening the conversation or loading earlier messages. A saved result without a durable call-success marker is labeled "Result received" rather than implying an unverified operation or confirmed success. Explicit errors, missing results, and action outcomes that are genuinely unknown remain distinct.

Only data retained by the server can be displayed.

UI receipts can confirm individual controls. The final result in the application still needs separate confirmation. An exact-send result separates a validated receipt (`receipt_status=verified`) from the business effect (`business_effect=sent`, `not_sent`, or `unknown`). Only `sent` confirms that sending was observed. A definitely-not-sent receipt is shown as a returned result rather than a successful send; an unknown outcome must not be blindly retried.

On Web and Tauri, pages open to the same conversation sync saved messages, approval records, and tool results. When the model provides reasoning, it appears before the corresponding tool call. Expand a tool card to see its inputs. Outputs appear after the tool returns a result. When a call requires approval, you can inspect the inputs before following the approval prompt.

## Review the agent’s work

Expand a desktop control query to see the compact text tree sent to the model. Each line shows a control’s name, available short reference and supported actions. Repeated static labels can share a line, with a separate reference and value for each item. To distinguish controls with the same name, ask the agent to focus on one window or control. If the result exceeds the size limit, the agent receives a prompt to narrow the search.

On Web and Tauri, adjacent reasoning and tool calls appear in order in a **Work process** group. Open the group to expand individual reasoning sections and tool details. A group at the end of the conversation opens by default and collapses by default when a reply arrives. Groups with screenshots open by default, including when screenshots arrive later. If you open or close a group yourself, the page keeps your choice. Agent prose always stays visible, including text sent with a tool call; prose and user messages separate groups.

A single activity appears on its own.

On Android and iOS, two or more thinking sections or tool calls between two non-empty agent replies form a **Work process** group, collapsed by default.

The **Work process** heading shows the total number of thinking sections and tool calls. If any tool calls fail, the heading also shows how many failed, for example **Work process · 8 items · 2 failed**.

Across Web, Tauri, Android, and iOS, readable reasoning streams live under **Thinking…** expanded by default while the model generates it, and collapses automatically to **Thinking** once the answer starts streaming or the turn finishes. If you expand or collapse it yourself, the interface keeps your choice. When output is rejected by content safety or the current step is discarded before committing, the streamed reasoning is withdrawn atomically and does not remain in the conversation history. Long reasoning is bounded for display; after reload or reconnect, the view reflects the committed collapsed record from the server.

For new screenshots, **Observation recorded** shows when the server received that screenshot result, in the browser's local time zone. It does not establish the source's exact render time or current freshness. Historical screenshots without a valid timestamp show **Time not recorded**; refreshing does not fill in a time. Device-reported frame status and receipt age appear separately.

Device capability readiness reports remain valid for 60 seconds and refresh every 25 seconds. Diagnostic logs identify delayed/slow collection, reporting channel closure, invalid or expired reports, and missing fresh readiness at execution, without recording UI contents or tool payloads.

### macOS background mouse and keyboard (experimental)

Prefer semantic UI actions. When semantic UI cannot express the operation or observations and results show it is impractical or unreliable, combine background input with a current screenshot of the target application window. Obtain that screenshot with `desktop_capture_screen` and `window_id`, refreshing it when needed. Do not default to background input when a suitable semantic UI action can accomplish the task.

`desktop_send_background_input` supports click, double click, scroll, Unicode text input or named key with modifiers to an observed application window. It accepts application/window IDs. Click/double-click accept either a control ID or original window screenshot pixel coordinates; scroll requires screenshot pixel coordinates (top-left origin; x < image width, y < image height). The server resolves PID, geometry and reference metadata. Mouse clicks currently use the primary button; dragging is not supported.

The permission card approves an application and action scope in the current conversation, with editable duration, use count and actions. Approved operations reuse that grant and include desktop/UI observation; screenshots require separate permission. Background input and semantic UI actions use separate tool grants. Existing device application access rules still apply.

Delivery does not activate the application, move the real cursor or fall back to foreground input. Keyboard input requires the requested window to be the application's keyboard input window. Minimized or ambiguous windows are rejected. Coordinate input needs a window screenshot and must refresh it after a resize; control-based input uses current control bounds. Human input in other foreground applications does not preempt background delivery. Stopping the conversation cancels subsequent events, but cannot retract events already sent.

A receipt confirms event dispatch, not application state. The AI should read the UI or screenshot afterward. Failures explain the cause and, after partial dispatch, the number of events sent; they do not require an owner outcome acknowledgement or block subsequent authorized actions. Mouse delivery probes a private macOS API at runtime; unavailable mouse support does not disable keyboard input. TextEdit was tested on macOS 15.6.1.

Background Command+A did not work in that environment; other applications and OS versions may behave differently.

### Batch UI and background input (trial)

A semantic UI batch can contain up to 20 steps and a background input batch up to 64. Check the app, window and input for each step before approving. Each batch consumes one use of the application grant. Steps run in order and stop at the first error. Completed steps are not rolled back or automatically retried.

There is no fixed inter-step delay beyond native input event timing. Split asynchronous dependencies such as opening windows or changing layouts into separate batches with a UI/window screenshot read between them. Prefer semantic UI; use background input with a window screenshot only when semantic actions are impractical.

Expand the tool record to see the original arguments and receipt. If preflight fails, no steps ran. If execution stops, check which step stopped the batch, how many earlier steps completed and whether the stopping step may have had an effect. Later steps did not run.

For macOS application tasks, first search running applications by localized and English names, then inspect controls using the returned application ID. If a complete application search finds no match, launch the app through an authorized mechanism and query again; do not repeatedly increase control search depth or equate a non-running app with an uninstalled app. An observed foreground reference already identifying the target app can be used directly.

Application discovery still requires search conditions; request an unfiltered list explicitly only when necessary.

Application entries expose `application_state`: `foreground`, `background`, or `hidden` (which takes precedence). The field is omitted when unavailable. This state does not indicate window minimization, occlusion, or visibility across desktop spaces.

Collapsed tool records show status icons: a green check for success, a cross for failure, and a spinner while running. A stopped conversation with no tool result shows a neutral unknown icon rather than an assumed outcome. Icons include accessible labels and hover descriptions.

## Troubleshoot macOS screenshots

Screenshot safety checks on macOS scan reachable Accessibility children independently of model UI response limits. The scan reads control subroles and child relationships without collecting text or adding a UI tree to model context. Protected controls block capture; an unreadable tree or a 10-second scan timeout reports an incomplete safety check instead of claiming a protected control was found.

For a macOS application screenshot, the agent first searches the running application catalog, then queries the returned application ID with `query: "窗口|window"` to discover windows, and passes the returned window ID to the screenshot tool. Application catalogs do not query windows: model results omit empty window lists and explicitly explain the next lookup.

If a screenshot safety check fails, note the error code and scan ID, then select the target window again. Diagnostic logs exclude control titles, values and calendar text.

Window captures check the selected application and window. Full-screen captures check the foreground app. The host blocks the capture if it cannot rule out sensitive input.

macOS screenshot scanning checks sensitive input controls rather than requiring optional subroles on ordinary groups or buttons. Hidden subtrees, minimized windows, and sensitive inputs with zero visible area or outside window/scroll clipping are ignored. Partially visible inputs remain checked, and missing visibility metadata does not imply invisibility. Background-window capture does not treat coverage by another application as hidden content.

After receiving a screenshot, the agent may perform authorized targeting in the next model step without taking another screenshot. Screenshot and targeting in the same agent batch remain blocked, and these rejections count toward the repeat limit. Window geometry remains available from stored screenshot receipts even after the image placeholder is appended.

Screenshots appear inline immediately after their associated tool record and before the subsequent agent reply. Earlier images whose messages are not loaded or have been compacted appear at the start of the transcript; loading earlier messages restores their inline placement. Image viewing, deletion and pagination remain available.

## Background scrolling and inspection

Background scrolling uses pixel distances. Choose a point over the content in the target window, then inspect the window again to verify the result.

Background scroll requires an explicit `position: {x,y}` in the current original window screenshot; `element_id` is rejected for scroll (click/double-click still support it). Choose a point inside the intended content, avoiding sidebars, toolbars and dividers. A successful batch optionally includes `last_scroll` with the last dispatched pixel position and distances, without returning successful step history. This receipt does not verify content movement.

Read UI or a screenshot afterward; unchanged content requires reconsidering the target before increasing distance, and repeated failure must be reported accurately.

For background input, check the current interface or a new screenshot to confirm the effect.

Select the application and controls again after switching desktop sessions.

Manual semantic UI previews under observation and troubleshooting, including delayed previews, application listing and application selection, explicitly request bounded enumeration without requiring user-entered search terms. AI tools still require search conditions or an explicit opt-in to unfiltered results.

Under observation and troubleshooting, Desktop status shows the operating system and foreground application. Semantic UI previews list application or control names, types, values and supported actions, with a notice for truncated results. Raw results for both previews are available in collapsed Technical details. Viewing results does not authorize actions.

AI inspects controls before choosing background clicks and prefers supported semantic actions. Self-only UI reads cannot be combined with search queries; invalid calls return corrected examples. Truncated searches prompt a deeper or narrower read rather than a claim of unsupported UI. Background input receipts confirm dispatch. AI checks the actual result and continues corrections within approved scope.
