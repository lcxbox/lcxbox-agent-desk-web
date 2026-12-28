# Attachments and context

## Check context usage

Older conversation history does not expire with time. Model destination and source authorization are still checked before disclosure. New terminal errors are saved with the conversation, so refreshing or reopening displays the same specific reason; a new turn clears the previous error. Errors not saved before upgrading cannot be reconstructed.

In long conversations, the agent can replace large tool outputs it has seen with short receipts. It can also read an excerpt of some large new results and retrieve saved details later. Retrieval requires an available source, current access and enough read budget. It does not rerun commands or confirm the current device state.

When the agent checks the same part of a window again, it keeps the latest complete view. If it can retrieve earlier views, it may replace them with short references. Once the device confirms that a window has closed or an app process has exited, the agent can also shorten the related views. The original conversation stays intact. Ask the agent to check again for the current state.

The device still reads the file on each request. When the file version is unchanged and the previous text is still in context, the agent may receive just the line numbers for overlapping text and the contents of the remaining lines. The first read after compaction includes the selected text again.

If the request still exceeds the limit, the agent calls the model to summarize the history. This can incur additional charges. The original conversation is retained. You can request several line ranges in one file or ask for a literal match such as `a.b` to narrow the results. Adjust the summary output limit and history budget target in System settings → Context management. Changes apply from the next turn.

Isolated background command interpretation does not reset the regular conversation's context meter baseline; new results and replies still count. Summary compaction produces a short system notice in the conversation area, also restored with the session. These notices do not mean the original chat was deleted. While a summary is being created, the conversation shows that context is being compacted.

Open a compaction notice to view the summary it produced, grouped into goals, constraints, observations, completed actions (prefixed with `[requested]`, `[verified]`, or `[failed]` to separate issued actions from verified and failed outcomes), open questions, next steps, key identifiers (retaining compact non-handle details such as ports, addresses, paths, config keys, and memory IDs), and omitted evidence. In the web interface, each item links to the original messages it cites.

A later compaction folds earlier summaries into its own, so an older notice then says its summary was folded into a later one. A baseline overwritten by an older version's isolated interpretation refreshes on the next regular model preparation.

AI natural-language replies use the interface language supplied when sending a message. Permission resumes and background follow-ups inherit the saved conversation language. This preference does not change tools, commands, JSON fields, or permissions. Existing conversations without a saved preference record it on the next normal message.

On continuation, AI retrieves history on demand. Elapsed time does not make historical content unavailable; disclosure must still be authorized for the current model. Historical commands are not automatically replayed.

The ring at the left of the Send row shows the share of **available conversation budget** in use. Click it, or focus it and press Enter/Space, to open details. The panel first shows the total context budget and the bytes reserved for system instructions, tool definitions and other content, each with its **share of total budget**. It then shows the conversation budget after these reservations, conversation usage and its categories, remaining space, and the estimated draft increase.

Tool definitions describe tools and their parameters for the AI; they are separate from tool calls and results in the conversation.

Reservations use the latest request preparation and are not added to conversation usage again. Replies and tool results increase conversation usage; compaction updates it from retained content. Different tools or attached content can change reservations on the next call. These are content-size estimates, not the model’s token limit or exact request size, and remaining bytes are not an exact character allowance. Unmeasured values display “—”, not zero.

An existing conversation updates its request details after the next normal AI call.

On the bottom row of the composer, alongside Send, the left side contains the context ring, Task details icon, then Permission request history icon. Hover to see their names and select an icon to open its panel. The top-right Task details text button is no longer shown. When the agent maintains a task checklist, a compact collapsible progress bar appears directly above the composer in both main and subagent conversations; click it to expand the full list.

Compaction notices stay at their recorded message boundary and display the server-recorded time; later messages do not move them. Unlocated older records appear in collapsed history, with missing times marked as unrecorded rather than replaced by refresh time.

A subagent interpreting a background result in isolation cannot call tools. Automatic continuation in the main conversation uses the current request’s permissions.

When a model returns readable reasoning, it appears under **Thinking…**, expanded by default and streamed live separately from the answer. It collapses automatically to **Thinking** once the answer starts streaming or the turn finishes, and remains collapsed by default (and expandable) after reload and in conversation history. If you manually expand or collapse it, the interface keeps your choice. If content safety rejects the output or the current step is discarded before committing, the streamed reasoning is withdrawn atomically and does not remain in the conversation history. Long reasoning is bounded for display. No section is shown when readable reasoning is absent, and signatures, encrypted content, and internal protocol replay fields are never displayed.

Completed tool results and agent replies remain part of the conversation when a later message has no new context selection or a tool grant is exhausted. New reads and actions still require authorization. History is summarized when the context budget requires it, and attachment pages the model has already read are replaced with short receipts at an answer, a goal decision, a child task's report or before a summary (see [Conversation attachments and model changes](#conversation-attachments-and-model-changes)); restoring an interrupted conversation preserves unknown action outcomes as unknown.

## Conversation attachments and model changes

The agent preserves completed tool calls and results. Ordinary tool history does not expire with time. Operation references and execution grants retain their own deadlines: a historical result is not a new action authorization. A conversation continues after changing the model, or the model service address, API key or wire protocol: history, device results, screenshots, attachments, subagent reports, queued messages, long-running goals and scheduled continuations all continue with the new configuration.

After an address, API key or protocol change, the first answer does not continue the previous turn's reasoning. Incompatible images or insufficient context capacity produce an explicit error instead of silently removing history. Explicit context compression produces a summary.

Structured (JSON) results and text bodies over 32 KiB are stored as conversation attachments; smaller results are returned inline. The model receives references and reading instructions, without partial previews. JSON must remain valid and fit within 32 KiB; larger results fail explicitly and require supported source filters or ranges. Never repeat an already executed action merely to obtain a smaller result. Tool-output text attachments retain up to 400,000 bytes at a UTF-8 boundary, with original size and truncation metadata.

Command stdout and stderr are separate text bodies; PTY output is combined. Text files uploaded by the owner in the main composer are stored as conversation attachments as well (up to 2 MiB each after conversion, 8 per message), can be opened from the message or managed (viewed, downloaded, deleted) in the attachments panel, and are deleted with the conversation.

Attachment buttons in the conversation header and beside tool results offer filtering, pagination, explicit viewing, downloading, deletion and batch deletion. Listing metadata does not read bodies. Viewing and downloading update last access. Images, JSON, tool text output and owner-uploaded files share the 100 MiB conversation quota.

When space is needed, the least recently accessed attachments (including uploaded files) are evicted: the file entry under the message stays visible as evicted, and the agent is informed that the attachment is unavailable so you can upload it again if needed.

The model reads with `conversation_read_attachment`. Text supports line ranges and literal OR keyword searches with context lines. JSON supports sequential pages without keyword search. A line-range page returns the selected text as one block that fills the requested page size; a search page returns the matching lines with their line numbers. Page bodies are limited to 32 KiB and the model's remaining context budget.

Once the model has used a page, it can keep a short receipt when it answers, reports a goal decision, or a child task finishes or asks for input. When context is tight, it first tries to release eligible pages before requesting a summary. Pages required for an active tool exchange stay available. An error, cancellation or approval wait leaves the current pages as they are. The agent can reread a page while the attachment is available and read budget remains.

Only the latest image retains active pixels; historical images are read from attachments as needed.

Context details separate the complete request budget and reserved costs, prepared request/context bytes, signed protocol adjustment, local estimation state and recent provider token observations. Missing observations remain unknown. The protocol adjustment is already included in prepared usage and is not added twice; the local history percentage is not a provider-window percentage.

## Web search

The agent can use your task and earlier messages to choose, rephrase or translate public search terms. After discussing two apps, you can ask “Search the web to see which works better on this computer” without repeating their names.

The search provider receives the query. Each search requires authorization for the actual query and provider. If you review requests manually, check the search terms for private information.

## Web fetching and host authorization

AI can choose public HTTP or HTTPS URLs for your task, including links from search results or earlier messages. The URL does not need to appear in your current message. The first permission card authorizes the complete hostname, such as `example.com`.

Within that conversation and until revoked, other paths, query parameters, HTTP/HTTPS schemes and ports on the same host can be accessed repeatedly without consuming uses. Other subdomains, such as `docs.example.com`, require separate authorization. Hostname case, internationalized names and trailing dots are normalized. Revoked grants require fresh authorization. A read returns converted Markdown.

Web pages keep headings, paragraphs, lists, tables, code blocks and links (as absolute URLs), drop navigation, scripts and other non-content parts, and prefer the text in `<main>` or `<article>`. Public PDF, Markdown and plain-text files can be read as well. Common non-UTF-8 encodings such as GBK and Shift_JIS are decoded by the declared character set.

Each read returns at most the configured amount of text (128 KiB by default; an administrator can set it from 16 KiB to 1 MiB under **Settings → Advanced settings** (`/system/flags#web_research_policy.max_fetch_bytes`)); text beyond the limit is left out and marked as truncated. A PDF may be at most 16 MiB and only its first 200 pages are read; PDFs that need an opening password cannot be read, and scanned PDFs may have no text.

The fetcher reads bounded public text and checks connection addresses and redirects. Redirects within the approved host are allowed; redirects to another host return an error. Local/private addresses, URL credentials and other schemes are unavailable. Returned content is treated as external source material.

## Attach terminal output

Open a remote terminal on your own device and choose **Terminal AI Agent** to continue the single-device conversation. On the web and desktop, **Current terminal output** is selected each time you open the panel. Click it before sending to leave output out until you select it again or reopen the panel.

On Android and iOS, close the chat and reopen it in the same terminal to continue editing your draft. If a message is accepted while the chat is closed, its attachments are removed from the draft.

You can attach the latest terminal output from the past five minutes, up to 16 KiB. Once the device confirms the selection, queued questions, approval waits and retries use that snapshot even if more output arrives or the terminal closes. The snapshot is available for up to one hour from capture. A device service restart or an earlier data deadline can end access sooner. You can still ask a question when no snapshot is available. If the snapshot expires or the read fails after sending, generate fresh output or deselect the option and ask again.

Check the output first. The shell may echo commands or sensitive data, and credential masking can miss secrets. Reading the output requires permission and may prompt for approval. The snapshot applies only to that question. Normal conversation history rules still apply. The agent never types or submits commands in your current terminal.
