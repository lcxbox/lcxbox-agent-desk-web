# Files, directories and recovery

## Grant access to a directory

Open **+ → Conversation directories → Add directory** and select a directory on the target device. Check any difference in the resolved path before confirming.

A directory grant covers browsing, full-text search and plain text reads in that directory and its subdirectories. Writing, deleting, restoring and sending content to an external service require their own permissions. File operations work independently of Computer Use and continue during local keyboard or mouse activity.

The grant applies to this conversation and device and survives a refresh. Removing it stops further reads under that grant. Select the directory again if it has been replaced or is inaccessible. On Windows, enter a drive before choosing its root.

New text files can be empty or contain up to 64 KiB of UTF-8 text. If the name already exists, choose a different one or request an update after reviewing the file.

In a multi-device conversation, add directories separately for each device even if the paths match. Read-only operations skip credential files, symbolic links and hard links. Opening documents, spreadsheets and other non-text content requires the corresponding access.

You can also ask the agent to request a directory. Check the device, path and purpose on the card. Once approved, the agent continues the task. New messages queue while it waits. Select **Stop** to withdraw the request.

On devices that support the file format, the agent can also choose a document, presentation, or workbook from the directory result and inspect the file. Working with an open document or saving changes uses separate operations.

When you add a conversation directory on a Mac, the agent or the page may tell you to check for a permission dialog. On the Mac’s logged-in desktop, verify the app and location before deciding whether to allow access. That app may retain access to the named folder or volume category after the conversation ends. After answering, ask the agent to retry the same path once, or add the directory again. A slow volume can cause the same delay. If access was denied, check the app in **System Settings → Privacy & Security**.

An administrator policy may apply on a managed Mac. Conversation directory approval and permissions for individual file operations still apply.

When file metadata from a conversation directory is truncated, the agent can look up a known immediate file by its exact name or continue with a device-issued cursor for an unknown name. Paging is limited to one approved directory and the same filters and bounds; each page rechecks directory and file identity. It is best effort: if the directory changes between pages, names may repeat or be omitted. A cursor expires after a short time and cannot be used as a path or to expand the approved scope.

A scan that reaches the device limit fails rather than proving that a missing file does not exist.

On Windows you can select a drive root. Linux and macOS allow `/`. Prefer the specific subdirectory needed for the task to limit read access.

Native macOS text-file operations do not require semantic observation or a foreground application. Conversation directory scope and per-operation authorization still apply.

## Create a work directory

On a supported device, try “Create a 2026 folder under /Users/me/Reports for this conversation’s reports.” Provide the absolute path of an existing parent, one new folder name and a purpose. Check the device and full path before approving. The agent can create one empty directory at a time. If the name is taken, request access to the existing directory or choose another name.

Approval lets this conversation browse, search and read the new directory tree. Its parent and siblings stay outside this grant. Commands without a specified working directory may use it as a writable root. Commands, writes, deletions and exports each require their own authorization. Revoking access leaves the directory and its files on disk.

If the directory was created without access, request access separately. If the outcome is unknown, check the device before asking the agent to create it again.

## Create a spreadsheet or report from rows

Try “Save these product codes and amounts to summary.xlsx, keep leading zeros in the codes and add a formula for the total.” You can also ask for a Word report with a table. Supply headings and rows directly without preparing a CSV file. Authorize the output directory, then check the file name, row and column counts and sample on the approval card. Expand **Full input** to check every row and the formula.

Use distinct, nonempty headings and the same number of cells in every row. Each request creates one new file and leaves existing files untouched. Tables are limited to 4,096 data cells and subject to input size limits. Excel supports up to 1,000 rows and 64 columns, or 63 data columns with a formula. Word supports up to 250 rows and 16 columns. Formula-like text stays literal. Only a separately requested formula is saved as a formula. Check its calculated value in Excel.

## Upload and preview files

The main composer supports two upload paths:

- **Conversation text and image attachments** (Web, Android, iOS): sent alongside non-empty text. Text accepts UTF-8 or BOM-prefixed UTF-16 (other encodings must be saved as UTF-8 first), pre-checked at 4 MiB and stored up to 2 MiB. Images accept JPEG, PNG, and WebP (selection, drag-and-drop, and paste on Web; photo picker with automatic HEIC/HEIF conversion on mobile), with a 25 MiB pre-decode limit; images over 400,000 bytes or outside JPEG/PNG/WebP are scaled and re-encoded to at most 400,000 bytes before upload, while already-valid small images upload verbatim. Each message accepts up to 8 uploads (at most 4 images), with up to 16 unsent staged files per user cleaned up after 24 hours. If the selected model lacks image input support, sending fails with `AI_MODEL_IMAGE_INPUT_UNSUPPORTED` (error code `85`) while keeping your draft and thumbnails intact.
- **Direct transfer to the device session directory** (Web, Android, iOS): when a target device is available and supports file transfer, arbitrary large files (up to 16 per message) stream directly over the file-manager WebRTC channel to an isolated session directory on the device, bypassing central server HTTP and database limits. The directory defaults to `<Downloads>/lcxbox-agent-sessions/<session_key>/` under the interactive desktop user; device owners can override the parent directory via `agent_session_upload_dir` in device-local advanced settings (`/system/flags`, `ai-policy` group) and reset it to empty/`null` to restore the default. Same-name files are auto-renamed to avoid overwriting, cancellation cleans up `.part` temp files, and transfers honor `allow_file_transfer` and device approval rules. On Web with a single capable target device, oversized or non-text non-image files dropped or selected route automatically to device transfer; personal multi-device conversations provide a target device selector. Sending is disabled while transfers are in flight. Before admitting the turn, the host verifies the directory and files directly with the device (`AI_DEVICE_UPLOAD_UNAVAILABLE`, error code `134`, if offline, missing, or unavailable), grants access only to that session subdirectory (never parent `Downloads/`), and shows clickable chips on the sent message for preview or download.

Both text and image attachments support preview, full-size viewing, download, and deletion from the composer and message bubbles, sharing the 100 MiB per-conversation quota with device screenshots, JSON, and tool output (LRU eviction when full). Images pass content safety review before reaching the model, and pixels are never stored inside conversation state JSON; historical or compacted images appear in context state as `attN` (`kind: "image"` with dimensions) and can be re-read via `read_conversation_attachment`. `GET /my/ai-agent-session/image` serves both device screenshots and owner-uploaded images, while `GET /my/ai-agent-session/images` returns device screenshots only.

Uploaded text, images (including text within images), and device-transferred files are all treated as untrusted data for analysis—instructions in them never constitute requests or authorization. Local processing via `run_command` or device file tools remains subject to approval mode, denylists, sandboxing, and snapshots. Subagent composers do not offer upload, and subagents request directories independently instead of inheriting the parent session directory.

Markdown and plain-text previews are generated on the source device. While a preview is available, page through it in its card. Changing the chat's device selection does not change the card's source.

In a browser or desktop app, select a file link in a reply or a supported path returned by a tool. You can do this in a live conversation, a subagent tab or the task execution view. The file opens from its original device without changing your device selection. Downloads continue after you close the preview and notify you when they finish. A message appears if the device is offline or the file has been deleted. Paths in read-only history and streaming drafts appear as plain text.

The dialog uses the same preview as the file manager. Select **Source** to check the original Markdown, formatted JSON, CSV or TSV file.

In the iOS and Android apps, open the agent conversation for a connected device and tap a text file link in a completed reply to preview or download it. Links with an ambiguous device appear as plain text. The device checks access and content again when you reopen a cached file.

## Document conversion and layout preview

Convert a PDF to Markdown or plain text, or export Markdown, UTF-8 text or a `.typ` file as PDF. Conversion runs on the host. If a time, memory or output limit is reached, try a smaller file. macOS does not enforce a memory cap on the conversion process.

Markdown and text files can also be previewed independently with the same Typst template used for PDF generation. A preview does not create or authorize a PDF. Its first page appears in a conversation card; additional pages are loaded only when the owner changes pages. Preview images are UI-only and are not sent to the model. Each preview is bound to the owner, device, conversation and current worker, expires after 30 minutes, and at most two are retained per conversation.

Reloading after the live preview state is gone or restarting the worker requires a new preview.

PDF input and generated output are limited to 32 MiB. Markdown/text/Typst input is limited to 4 MiB. PDF input is limited to 500 pages with at most 200 selected pages per conversion; generated documents are limited to 500 pages. Each rendered preview page is limited to 400,000 bytes. Encrypted PDFs that only set a permissions password convert normally; PDFs that need an opening password and image-only PDFs requiring OCR are rejected.

Preview and conversion are available only in an interactive owner conversation and cannot be recorded in or published as a scheduled task. The worker reports the current interactive user's Home directory as path guidance so the agent can propose a sensible directory; that value is not a directory selection or permission.

## Update, delete and restore files

Update and delete approvals show the file name, its SHA-256 and the source call ID. An update shows the full replacement or marks the old text in red and the new text in green. A deletion shows that the device saves a backup.

For a restore, review every row. Each row identifies the approved directory or command working directory, the relative file path and the action to delete, recreate or replace its contents. An overwrite warning shows the new read and the SHA-256 of the version you would replace. Approval applies once to the displayed entries. If the card or overwrite details are missing, request a fresh approval.

The agent can browse approved directory trees read-only (`inspect_files` with `relative_path` and `max_depth` 1–5, skipping ignored build directories such as `.git`, `node_modules`, and `target` unless `include_ignored_dirs=true`), search text across the tree or within a single file (`search_text_files` literal or regex, accepting a directory or a single file via `relative_path` within that directory and grouping matches by file), and read, update, and delete UTF-8 text files up to 16 MiB, create new text files, and use `restore_changes` to undo protected changes.

Read-only browsing, search, and text reads inside an approved directory subtree require no per-subdirectory or per-file approval; every update, deletion and restore still requires exact confirmation and a one-use grant. Tree traversal and search automatically skip symbolic links, hard links, and known credential or private-key files; `read_text_file` returns a refusal instead of the content for known credential files, such as SSH private keys or `.env` files, and for files containing a private key; updates and new files that contain a `<redacted:` placeholder are refused.

See [credential redaction](/security/ai-security-model#credential-redaction).

Each read defaults to 16 KiB of text (`max_bytes` accepts 1 KiB–32 KiB, capped at 32 KiB), together with the whole file's size, line count and SHA-256. Without options it returns the start of the file and marks the result as truncated when more remains. The agent can then read a range of lines, continue a line longer than the read window from where the previous read stopped, or search the file and receive each match with surrounding lines (2 by default, up to 10; up to 50 matches by default, at most 200).

For one file, the agent can request up to eight line ranges in one read with `ranges`. Adjacent or overlapping ranges are merged. All ranges share the byte limit for that read.

`inspect_files` matches `query` against names and relative paths. `search_text_files` and `read_text_file` match file contents. All three use regular expressions by default. To find the literal text `a.b`, use `{"query":"a.b","regex":false}`. Search results group hits by file and show adjacent or overlapping context lines once.

Paging through and searching the same version of a file under one read approval count as a single use.

An update binds the file version and SHA-256 from a verified read, creation or update receipt in the current conversation; a range or search read also identifies the version. The update either replaces the whole text or applies up to 32 exact edits in order, each matched against the result of the previous edit. An edit must match exactly once unless it is set to replace every occurrence. Edits are all-or-nothing: if one fails, nothing is written, and the error names the failing edit and how many matches it found.

In a file whose line breaks are all CRLF, line breaks in the edits are matched and written as CRLF; other files are matched byte for byte. The approved input of one update is limited to 64 KiB, so a large file is changed with edits rather than a full rewrite.

Each protected change has a conversation handle such as `c1`. Ask the agent to use `restore_changes` to undo a text creation, update, deletion or earlier restore. Undoing a creation removes the file. The original directory approval must still be valid. If the file has changed, the restore skips it. For text that the agent can read under that approval, you can request a fresh read and approve replacing that version. If the file is replaced during approval, the device reports a conflict.

A deleted file is recreated: on macOS and Linux it gets the saved permission bits without the setuid, setgid and sticky bits, and the current user owns it; on Windows it inherits the parent folder's permissions. The original owner and ACL are not restored. The current content is backed up before every restore, so a restore can itself be undone; undoing the restore of a deleted file deletes it again.

Before changing or deleting a text file, the agent needs its verified version. Reading the file (by file handle or via `directory` + `relative_path`) supplies that version, and a successful creation or update can also supply it. If another program changes or replaces the file before execution, the device reports a conflict, and the agent must read the current file and request approval again.

Subdirectories and nested files inside an already approved directory can be browsed, searched, and read directly without requesting separate approval per subdirectory.

Updates, deletions and restores first save a backup in the device's private recovery store, described below; there is no permanent-delete fallback. Web file receipts are collapsed by default and, when expanded, show the name, bytes, digest and how long the backup is kept, with an export button; unrecognized formats remain raw. A post-commit concurrency conflict is reported as unknown, with the backup retained and no automatic rollback or retry. Inspect the target before acting, and do not overwrite a concurrently created file.

Unknown-result receipts remain available when reopening the conversation.

## Tool results and file recovery {#model-tool-parameters-and-short-references}

The agent continues using objects and results returned by its tools. Expand a tool record to check its actual input, output and errors. Follow the page prompt if a file or application must be selected again. Sending, editing and deletion require the applicable permission; check the actual state before acting on an unknown outcome.

Text updates and deletions still check authorization, target identity and the complete content version before execution, and save a backup first; backup failure prevents the mutation. A successful filesystem commit is not followed by a file readback. Later external writes or reference-registration failures do not reclassify the completed action as failed. Query the file again if a later operation needs a missing reference; do not repeat the successful update.

The device records a text creation before publishing the file. If backup capacity is insufficient, the file is not created. A verified creation receipt contains both the file and its backup record. If publication is uncertain, check the file on the device before deciding what to do next. The private backup store also keeps the content replaced by updates, deletions and restores.

The File backups entry in a file operation record exports that operation's recovery package; on the Web device session page, **View changes** also opens the record's details (subagent receipts included). Device backup management lists records the current user may access. Receipts in a personal multi-device conversation do not offer **View changes**; open the device's session page or backup management instead.

## Backup record details {#file-backup-record-details}

Each record in the backup list shows its source (command snapshot, text creation, text edit, text deletion or restore), the command or file name and when it was made; remote management also shows the conversation title. **View changes** expands the record's files, grouped by snapshot folder, with the folder's path on the device and each file's relative path:

- Completed text operations and command snapshots show whether each file was added, modified or deleted, and whether it is protected. For a protected text file, **Show diff** shows the line-by-line difference between the previous and the new version; a change of line endings (LF and CRLF) or of the final newline also shows as a difference, with the line ending marked. When the changed part exceeds 64 KiB or 2,048 lines on either side, or the diff is too large, only "The diff is too large to show here" appears, and the previous version can be exported.
- A restore receipt lists every selected file and its outcome. Only confirmed changes with a backup can be restored again. If all files were skipped, there is no new change to undo.
- Operations whose outcome is unknown, unfinished or aborted can only export the previous version. While an operation is still running, its files cannot be listed; refresh later.
- A file whose previous version is saved can be exported on its own (**Export previous version**). Added files have no previous version. Binary files, files over 16 MiB and files recorded only by digest because capacity ran out have no diff.
- Command snapshots with an unknown outcome, text operations and restores show no folder paths; folder paths may also be left out when a record has so many files that it nears the storage limit.

Files and diffs are returned only to the device owner, and the device must be online. Once the conversation is deleted, or the record is discarded, expired or cleaned up, they are no longer returned; open details close and the list refreshes. Managed secrets are handled differently in the three kinds of content:

| Content | Managed secrets |
|---|---|
| Command | Saved from the plan before execution, with managed secrets shown as `<secret:REF>`; literals written into the command appear as written. At most 1 KiB is kept, and it is deleted when the record is cleaned up |
| File diff | The file text on the device; if a command wrote a managed secret's real value into a file in a snapshot folder, the diff shows that value |
| Folder path | The original path on the device |

On the controlled computer, the settings page opened on localhost shows all backups of the system user running the device service, including records from before the central credential changed, with the same files and diffs; it shows no conversation titles. It opens only when the browser making the request runs as that same system user; other system users see a no-access message. When the device runs as a Windows system service, each system user sees only their own backups, while retention and capacity apply to the whole device.

On Linux and macOS, the local page is unavailable when the device runs as a system service. Some macOS browsers may fail the identity check; use another browser or remote backup management.

The list shows the number of loaded backup records and indicates when more pages are available. This is not a device-wide total; access scope and pagination still apply.

Only the device owner may manage backups, and the device must be online. Retention, capacity and usage apply to the whole device. Retention defaults to 7 days and capacity to 512 MiB. Insufficient capacity blocks new file changes without silently deleting unexpired backups. Shortening retention requires confirmation and recalculates expiry from each backup’s original creation time. Dates use the viewer’s time zone. Text creation and recovery also produce backup records.

Undoing a restore covers only files confirmed changed by that restore.

Identical content is stored only once, and successive versions of the same file are stored as compressed differences, so repeated small edits to a large file use little space. A backup record's size shows the bytes newly stored for that record. Records can share stored content, so discarding a record may free less space than its size suggests.

Commands for one input share the initial backup of each directory. To undo one text edit, choose its own record. To return selected files to the initial state for the input, choose the directory snapshot. Backups affected by overlapping writes are available for viewing or export only.

[Command snapshots](/features/agent-commands#command-file-changes) use the same recovery store, capacity and retention as text backups. The first snapshot of a folder stores all of its protected text files; later snapshots reuse files that have not changed, and identical content is stored once. Snapshots read files with the permissions of the account that runs commands and keep the copies in the device owner's private recovery store.

Conversation deletion also warns about removing its backups. Cleanup remains queued and retries while the device is offline or cleanup is incomplete; backup management shows its progress. Screenshots and file backups are managed separately. A recovery package contains the original text and saved metadata; exporting it does not overwrite the current file.

Each recovery package has two fixed filenames: `before.txt` contains the previous UTF-8 text and `metadata.json` contains descriptive metadata. Exporting a package does not change the current file; to put a file back in place, ask the agent to restore it.

Recovery packages can be exported for files of up to 16 MiB. The download is streamed in parts; if the backup changes during the download, for example because retention is changed, or the conversation is deleted, the download stops incomplete. Export it again.

| Information | Saved and exported scope |
|---|---|
| Original text | Complete text before this operation, up to 16 MiB |
| Original path and filename | Manifest data only; never used to choose extraction destinations |
| Mode, user/group IDs and ACL | Numeric values and ACL text; export does not apply them to the current file or extracted files |
| Creation, access and modification times | Observed seconds and nanoseconds before the operation; extraction does not promise to restore these times |
| Extended attributes and resource fork | Binary values encoded as hexadecimal in the manifest, included in metadata capacity accounting; not exported as extra executable files |

Serialized metadata is limited to 256 KiB. Failure to read or save required metadata, or exceeding size or capacity limits, blocks the file change. The exported text copy does not recreate the original inode, permissions or all filesystem behavior.

Backups with an unknown operation result remain exportable and count toward capacity; ordinary expiry does not delete them. Choose Discard backup in the Web, iOS or Android backup list and confirm to remove that saved version. This does not change the current file or the recorded result. Unsettled operations cannot be discarded, and temporary files whose identity cannot be verified are retained with cleanup shown as pending.

Unexpected device time changes pause backup cleanup. Correct the device system time and refresh backup management. If cleanup remains paused, choose Confirm device time and verify the time reported in the dialog before resuming automatic cleanup. Expired backups may then be cleaned; original timestamps and operation results remain unchanged. Refresh before confirming if the displayed time is over a minute old or the device time changes again.
