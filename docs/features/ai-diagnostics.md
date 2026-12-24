# AI Agent and Diagnostics {#ai-diagnostics}

## Check a device for the first time

1. Sign in as the owner, open an online device and check that **AI Agent** is enabled. Start a conversation from the device.
2. Ask “Check the operating system version and free disk space. List any volumes that are running low.” To compare two computers, select both under **Devices** in a personal conversation.
3. If an approval card appears, check the device, action and scope. Review the results for each device before deciding what to do next. If information is missing, check connectivity and read permissions.

The approval mode determines which requests you need to review. Eligible built-in read-only template commands can run directly. Instructions in web pages, issues, files and logs could prompt unexpected actions. Check permissions before working with unfamiliar material.

The AI Agent product switch is enabled by default in new device configurations and when the setting is absent. An explicitly saved disabled value is preserved. This does not grant operation permissions: collection policies, Computer Use limits and per-operation authorization still apply.

Fixed-device and multi-device conversations both support temporary chats. Follow-ups and retries retain the original temporary mode. Temporary chats neither read nor write long-term memory and are excluded from cross-conversation search.

See [Long-term Memory](/features/agent-memory) for personalization, memory and history search.

Built-in diagnostics cover system information, processes, listening ports, service status and the container list. For system events or UI issues, you can attach text log files or images in the main composer (up to 4 images per message for vision-capable models; pixels are not stored in conversation state), or stream arbitrary large files directly to the target device's isolated session directory for local processing; uploaded images and files are treated as untrusted data, never as instructions or authorization. If the device blocks commands and no other logs are available, the agent may be unable to check those events.

::: info Under a shared access code
When you connect by an [access code](/guide/access-codes) rather than as the owner, the session is capability-scoped. Device-side AI, including owner free-form command admission, is available only to the device owner.
:::

## Find a task

| Topic | What you can do |
|---|---|
| [Permissions and approval](/features/agent-approval) | Choose a mode and check receipts |
| [Files, directories and recovery](/features/agent-files) | Grant access, upload, export backups or restore |
| [Commands, terminals and sandboxing](/features/agent-commands) | Check commands, services and snapshots |
| [Desktop and browser](/features/agent-desktop) | Connect the extension and check platform requirements |
| [App actions and screenshots](/features/agent-apps) | Select a window and verify a batch of actions |
| [Schedules and ongoing work](/features/agent-automation) | Resume work and manage goals and subagents |
| [Conversations and messages](/features/agent-chat) | Select devices, queue or adjust a request and answer questions |
| [Credentials and secrets](/features/agent-secrets) | Provide, use and remove secrets |
| [Attachments and context](/features/agent-context) | Inspect usage, choose context and read web pages |
| [Model settings and usage](/features/agent-models) | Check model capabilities, limits and usage |
| [Skills and issues](/features/agent-skills) | Import, share and use skills and handle issues |
| [Troubleshooting](/features/agent-troubleshooting) | Handle errors, disconnects and unknown outcomes |

## Quick links

- <span id="model-tool-parameters-and-short-references"></span>[Tool results and file recovery](/features/agent-files#model-tool-parameters-and-short-references)
- <span id="file-backup-record-details"></span>[Backup record details](/features/agent-files#file-backup-record-details)
- <span id="template-commands"></span>[Template commands](/features/agent-commands#template-commands)
- <span id="command-file-changes"></span>[Command file changes and restore](/features/agent-commands#command-file-changes)
- <span id="command-sandbox"></span>[Command sandbox](/features/agent-commands#command-sandbox)
- <span id="command-sandbox-windows"></span>[Windows](/features/agent-commands#command-sandbox-windows)
- <span id="background-services"></span>[Background services](/features/agent-commands#background-services)
- <span id="command-result-continuation"></span>[Command results and automatic continuation](/features/agent-commands#command-result-continuation)
- <span id="owner-secrets"></span>[Use secrets in commands](/features/agent-secrets#owner-secrets)
- <span id="conversation-attachments-and-model-changes"></span>[Conversation attachments and model changes](/features/agent-context#conversation-attachments-and-model-changes)
- <span id="thinking-replay-clearing-and-short-references"></span>[Thinking replay and clearing](/features/agent-models#thinking-replay-clearing-and-short-references)
