# Terminal, Files & Clipboard

Beyond screen control, LCXBOX Agent Desk combines WebRTC data-channel features with a separately authenticated remote terminal.

::: info Under a shared access code
When you connect by redeeming an [access code](/guide/access-codes) (a device or support code) rather than as the device owner, the terminal, file and clipboard capabilities below are subject to that code's capability ceiling, the host's global access settings, and live approval — not automatically available.
:::

## Remote Terminal

A built-in [xterm.js](https://xtermjs.org/) terminal supports full shell interactions over its own authenticated WebSocket, separate from the WebRTC data channels. Use it for command-line work without leaving the browser session.

The shell selector shows each discovered command once, even when PATH repeats a directory. Commands with different executable paths or arguments remain separate, so distinct Python installations and virtual environments are still selectable.

The terminal displays an LCXBOX Agent Desk welcome banner while connecting. After
the host confirms that the terminal session has started, closing or reloading the
page triggers the browser's leave confirmation because disconnecting ends that
remote shell and any processes running inside it. The shell-selection page and a
terminal that has already closed do not trigger this prompt.

Open the remote terminal in your phone’s browser and select a shell. The shortcut bar appears by default on touch-first devices once connected. Swipe the bar to reach the arrow keys. To show or hide it manually, choose **More → Terminal shortcut bar**. If there’s no **More** menu, tap the keyboard icon in the toolbar.

- Tap **Ctrl+C** to interrupt a command. For other shortcuts, tap **Ctrl** and select a letter. For example, tap **L** to send Ctrl+L once. Ctrl+J and Ctrl+M can submit the current command.
- Tap **Esc** to leave insert mode in Vim. Use ↑ and ↓ for command history and ← and → to move the cursor.
- On your own device, you can toggle **AI Completion** in the toolbar. Tap **Accept** or press **Tab** to fill in a suggestion. Review the command before pressing Enter to run it. When there’s no suggestion, Tab goes to the shell.

Open a remote terminal on your own device and choose **Terminal AI Agent** to continue its single-device conversation. New questions [include current terminal output](/features/agent-context) by default. Deselect it before sending to omit the output.

In a browser, opening personalization, skills or schedules from the terminal agent opens a separate tab or window. Your terminal stays connected.

To use AI command completion on Android or iOS, clear the current terminal line first. Enter the start of the command in the completion panel, for example `git ` with a trailing space. Review the suggestion and tap **Fill** to insert the entire command at the cursor. Press Enter when you are ready to run it.

On narrow screens, Terminal AI Agent fills the terminal area. Close the panel to return to your session. To change shells, choose **Switch Shell** in the toolbar or under **More**. Save your work first because switching ends the current session.

On wide screens, resize the Terminal AI Agent panel by dragging its left
edge. Its conversation follows new streaming text only while the reader remains
at the bottom; after the reader scrolls up, a down-arrow button returns to the
latest content instead of forcibly moving the current view.

Agent renders both streaming and completed agent prose as GitHub-flavored
Markdown, including headings, lists, code, and tables. Raw HTML is ignored and
model-supplied image URLs are not loaded.

## File Management

Manage files on the remote device directly from the browser.

The file manager initially opens the home directory of the user in the selected
remote desktop session. If that directory cannot be resolved or read, it falls
back to the Windows drive list or the filesystem root on other platforms.
The house icon (**User home**) opens the user directory again. The separate
disk icon (**My Computer**) returns directly to the root entry; refreshing or changing pages
keeps the current directory. Android, iOS, and the Manager console behave the same way.

- **Upload** files to the remote machine.
- **Download** files back to the controller.
- **Create folders**.
- **Delete** files or folders. By default they go to the **trash** so they can be recovered; choosing **Delete Permanently** asks for a second confirmation.

The list only shows actions that can be carried out. The host decides from the device settings, the access grant and the remote user's file permissions: a file that cannot be read has no download button, an entry that cannot be deleted (such as a drive root or a file in a read-only folder) has no delete button, and a folder that cannot be written shows neither upload nor **New folder**. Creating folders uses the same file-transfer permission as uploads. Actions that need approval still appear; after a click the controller shows that it is waiting for the device owner.

When the host finds that the current location may have no trash (for example a network drive, a USB drive, or Linux without a usable trash folder), the delete dialog shows a warning icon next to **Delete Permanently**. Deleting without that option then reports an error and keeps the file.

Mount points, and folders that contain one, cannot be deleted. Deleting a symbolic link removes only the link; on Linux, a link that is not on the same device as the trash can only be deleted permanently.

### Preview files

Select a readable filename to preview it. For Markdown, formatted JSON, CSV and TSV, switch between **Preview** and **Source** without reading the file from the device again.

- Markdown displays headings, lists, code blocks and tables. Images show their alternative text and links appear as plain text.
- JSON is indented and highlighted. Use the arrows beside the line numbers to collapse or expand objects and arrays.
- CSV and TSV appear as tables. The first row stays visible as you scroll. Scroll horizontally to see more columns.
- Use line numbers, wrap long lines or select **Find in file** when reading source code and logs. Press Enter for the next match or Shift + Enter for the previous one. Common programming languages, YAML, TOML and XML support syntax highlighting.

The copy button copies the original text. If formatting fails or the content is too complex, you can still read the original.

Text files can be up to 1 MiB and must use UTF-8 or UTF-16 with a byte order mark. Images and PDFs can be up to 16 MiB. If the mobile preview shows only the first page of a PDF, select **Open PDF in browser** to view the remaining pages.

Open the controller over HTTPS or localhost to play audio and video formats your browser can decode, such as MP4, WebM and MP3. Seeking reads from the selected position on the remote device. Preview uses the file transfer permission. If approval is required, wait for the host to approve. Choose **Download** if the file exceeds the limit or the browser cannot display it.

In the iOS and Android apps, tap a supported text file in the file manager to preview it. You can read formatted Markdown, JSON and tables or search source code and logs. Use the download button to save a copy. Download other file types to open them.

**When you reopen a file**, the device must be online and checks your access again. If the file is unchanged and still cached, the device sends only a confirmation. If it changed, you receive the new content. If the file was deleted or access is denied, the old content stays hidden. Downloads always fetch the file from the device.

Each page keeps up to eight previews in memory and removes the least recently used files first. Browsers and desktop apps can cache up to 24 MiB of text, images and PDFs per page. The mobile apps can cache up to 8 MiB of text. Leaving the page clears its cache.

### Drop files onto the remote desktop

On a Windows, Linux, or macOS host, drag ordinary files onto the remote picture and release to upload them to that session user's **Downloads** folder. You can drop several files; they upload one at a time. Folders are not supported. Android hosts do not currently support file transfer.

The upper-right upload panel shows each file's state and the host-confirmed save location. Existing names in Downloads are preserved: a new file receives a name such as `report (1).txt`. Collapse the panel to keep using the desktop; uploads continue in the background. In narrow or short views it starts collapsed, and the expanded list scrolls.

File transfer has its own permission. If approval is required, **Waiting for remote approval** remains until the owner answers or the host's configured approval period ends. Regular waiting updates keep this distinct from an unresponsive connection; 30 seconds without a response or progress ends the transfer.

**Waiting for remote confirmation** means the file has been sent and may still be in transit or being saved. Cancel is available before this stage. Uploads, including empty files, show success only after the host confirms saving. If the connection or final confirmation is lost, check the remote folder before retrying: an unconfirmed result may already have been saved.

Downloads must be on a filesystem that supports publishing a new file without replacing an existing name. Some network or FUSE mounts lack this operation; uploads there report an error. Choose a supported Downloads location or upload to an explicit path in the file manager.

### Uploading to a selected folder

The file manager uploads to the selected remote folder and replaces an existing file of the same name after the whole upload is received and saved. Two simultaneous uploads to the same path are refused rather than replacing each other's results. Android and iOS controllers also wait for the host's save confirmation before reporting success.

During upload, a temporary `.<name>.<id>.part` file sits beside the destination; its dot prefix does not hide it on Windows. Cancelling before submission or a failure known to occur before publication removes it and preserves the existing file. An unconfirmed publication can leave a temporary or final file for inspection.

### Uploading to an AI session directory

From the AI Agent main composer (Web, Android, iOS), when a target device is available and supports file transfer, large or arbitrary files stream over the same file-manager WebRTC data channel into an isolated session directory on the device, bypassing central server HTTP and database limits. The directory defaults to `<Downloads>/lcxbox-agent-sessions/<session_key>/` under the interactive desktop user; device owners can override the parent directory via `agent_session_upload_dir` in device-local advanced settings (`/system/flags`, `ai-policy` group) and reset it to `null` to restore the default.

Transfers honor `allow_file_transfer` and device approval rules, auto-rename colliding filenames without overwriting, and remove `.part` temp files on cancel. Before admitting the turn, the host verifies the directory and files directly with the device and grants access only to that session subdirectory (never parent `Downloads/`). See [Files, directories and recovery](/features/agent-files#upload-and-preview-files) for details.

### When file transfers are unavailable

Browsing and deleting travel over the signaling connection, while the file bytes
themselves need a WebRTC data channel. The two are established independently, so
a device the browser cannot reach over WebRTC — most often because the TURN relay
is unreachable — still lists its files: only uploads and downloads are withdrawn,
and a banner says why.

The banner also carries the connection diagnostics behind that verdict: which ICE
servers the server advertised, how many candidates of each type the browser
managed to gather, and where negotiation stopped. A relay server in the list with
**zero relay candidates** gathered means the browser cannot reach the relay, which
is worth passing on to whoever operates it — the panel's copy button produces
exactly that summary. TURN credentials are never part of it.

### Mapped network drives on a Windows service host

A host running as the Windows system service browses files from an elevated
account in a different logon session than the desktop user, and Windows scopes
mapped network drives to a logon session. Drive letters the user mapped in
Explorer are therefore missing from the drive list. Reach those locations by
their UNC path (`\\server\share`) instead, or map them for both sessions by
setting `EnableLinkedConnections` to `1` and restarting the machine.

The file manager says so on the drive-list page when the host reports itself as
a service host — it asks the host, so the note appears when browsing remotely
through a signaling server or a manager, not only when the browser and the host
are the same machine.

## Clipboard Sync

**Bidirectional** synchronization for text clipboards keeps copy/paste seamless between the controller and the remote device.

## System Audio

When requested by the controller and allowed by the host's independent system-audio permission, remote playback is captured and sent live to the controller as Opus. It is separate from controller-microphone uplink and is not recorded or persisted by this feature. See [Remote Control & Streaming](/features/streaming#audio).

Edit completion output in Settings / Terminal completion. The default is 512 and each request uses the smaller of this value and the model runtime limit. A thinking budget must be smaller than the effective output limit; incompatible settings produce an explicit error. Configuration is saved in config.toml.
