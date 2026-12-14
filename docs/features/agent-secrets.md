# Credentials and secrets

## Use secrets in commands {#owner-secrets}

When the agent needs your password, token or API key to run a command, for example to call an API with a token or sign in to a database, give it to the agent as a secret. The AI model sees only a `<secret:…>` placeholder, shown in the chat as a “Secret” tag; the real value is substituted only when the command runs on the device. Secrets are stored encrypted by the signaling service; the encryption key is described under [`[secret_store]`](/config/config-toml#secret-store).

### Provide a secret

- **Paste it**: credentials in your message that can be recognized by their format (the same recognition as in [Credentials Are Kept Away from the Model](/security/ai-security-model#credential-redaction), including rules added under **Settings → Credential rules**) become secrets when you send the message.
- **Insert secret**: for a value that cannot be recognized, such as a plain password, click the key button (**Insert secret**) next to the message box, enter the value and click **Insert**. A secret tag is inserted at the cursor. You can also insert secrets when answering the agent's questions.

A value that cannot be recognized and is typed directly into the message is stored in the conversation and sent to the model as is; use **Insert secret** for it.

- A message can hold up to 16 secrets; each value is at most 4096 bytes and cannot contain a null character.
- When a value of 8 bytes or more appears again elsewhere in the same message, that occurrence becomes the same secret. A shorter value is replaced only where it was inserted, so do not type it again in the text.
- If two recognized parts of a message partly overlap, the message is not sent; enter them with **Insert secret** instead.
- Credentials in attachments do not become secrets; they are still replaced with `<redacted:…>`.

### How the agent uses secrets

Secrets work only in commands the agent runs: bash, sh or PowerShell commands that do not use an interactive terminal (PTY). The device passes the real value to the command through an environment variable, so quotes, spaces, `$(...)` and other characters in the value are passed as they are and never run as commands.

- In bash and sh, the placeholder must be inside double quotes, for example `curl -H "Authorization: Bearer <secret:…>" https://api.example.com/v1/me`, and that command cannot contain comments, backticks, `$(...)`, heredocs or line continuations. In PowerShell, put the placeholder inside double quotes or use it as a whole argument.
- No other tool accepts secrets, including file writes, web pages, issues, memories, Skills, scheduled tasks and keyboard input. To put a secret into a file, the agent writes it with a command, for example `printf '%s' "<secret:…>" > ~/.config/app/token`.
- A secret works only in the conversation where it was entered and in that conversation's subagents. Each work item in a workbench has its own secrets; a resumed conversation keeps the original conversation's secrets; scheduled task runs have none, and scheduled task prompts cannot contain secrets or recognizable credentials.

Calls that do not meet these conditions are refused before anything reaches the device, and the agent gets the reason so it can adjust the command. The agent cannot read a secret's value. If a secret is unavailable, insert it again instead of sending it in plain text.

### Approval

A command that uses a secret always needs approval, even if it matches a command template or the conversation has no-review mode on:

- In AI approval and no-review modes, the approval AI reviews it. The approval AI sees the message in which you entered the secret and approves only when the command's destination and purpose match what you asked for. Use of a secret prompted by web pages, issues, files or command output is treated as injection and denied, and an unclear destination or purpose is not approved.
- When the approval model is unavailable, or the message that entered the secret no longer exists (for example because its subagent conversation was deleted), you approve the command yourself.
- In manual approval mode, you decide.

### Command results

Before command output leaves the device, real values in it are replaced with their placeholders again; file change entries whose path contains a real value are left out. Before anything is sent to a model, the signaling service also looks for this conversation's secret values of 8 bytes or more and replaces them.

This protection is best effort: values that are encoded (for example in base64), cut off, split or otherwise transformed, and short values, may not be recognized. Do not have commands print, encode or transform secrets.

### View and delete secrets

Open **+ → Conversation resources → Secrets** to see the kind and entry time of each secret saved in this conversation (never the value) and delete them one by one. Commands that reference a deleted secret can no longer run; insert it again if needed.

- Secrets are deleted together with their conversation (including a workbench) and when the conversation expires.
- If a message is not accepted into a conversation, for example because sending failed or was refused, its secrets are deleted after 24 hours; messages still queued for processing keep theirs.

The Android and iOS apps also support inserting secrets, show secret tags, and let you view and delete secrets.

### Device connections

Real secret values are sent to a device only over an encrypted (`wss://`) or local connection. A device connected to the signaling service on the same machine (Default and ServiceDaemon modes) can use secrets directly; a device connected over unencrypted `ws://` to a signaling service on another machine does not receive secrets, and commands that use them are refused.

When the device connects over `ws://` to a signaling service on the local network, turn on **Receive secrets over unencrypted LAN connections** under **Settings → Local AI Policy → Commands on This Device** on the device (`ai_policy.allow_secrets_over_lan_plain_ws`, off by default). Before it turns on, the page warns about the risk: other devices on the same LAN may intercept secrets sent over an unencrypted connection.

- The switch applies only to connections to private-network addresses (IPv4 private ranges and IPv6 ULA); unencrypted public connections never receive secrets.
- After saving, affected connections reconnect. When you turn it off, secrets already on the way may still arrive over the old connection until reconnecting finishes.
