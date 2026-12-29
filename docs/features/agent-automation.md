# Schedules and ongoing work

## Choose a schedule

| What you want to do | Choose | When it becomes active |
|---|---|---|
| Continue with the current conversation history | Conversation continuation | Set it yourself or let the agent schedule it directly |
| Start from the task instructions each time | Independent task | Create it yourself or have a proposal approved by you or the AI reviewer |

An enabled schedule runs at the planned time. Scheduling grants no new device permissions. Check run history for the outcome, especially whether a message was sent.

## Manage tasks scheduled by the agent

When the agent proposes an independent task, check its instructions and run time in the conversation or on the scheduled tasks page. Select **Approve and enable** or **Reject**. With AI review enabled, the reviewer can decide first. **Stop** withdraws a pending proposal. Rejection deletes it. The agent resumes after the decision. New messages queue while it waits.

Relative requests such as “in five minutes” count from when the timer is enabled. The server stores an absolute UTC instant, displayed in the selected timezone. The receipt is preserved in the original conversation without creating new user input or granting tool permissions.

Ask the agent to list this conversation’s scheduled tasks, their status, who created them and when they run next. The agent can cancel tasks it created, including proposals you approved. Cancel tasks you created manually on the task management page. Cancellation prevents future runs. Check the outcome of actions already started.

After a service restart or interrupted execution, an expired execution lease no longer keeps the conversation marked as running. Refreshing the server snapshot clears a pending stop and allows a new conversation while retaining history. Background commands retain their independent lifecycle and are not cancelled by this recovery.

Open **Scheduled tasks** beside the conversation directories to see all schedules for this conversation, including completed tasks.

## Set a continuation time

1. Select **Schedule this conversation** in the original conversation. Enter the instructions and a one-time run time in the selected time zone. For recurring work, tell the agent the interval and end condition.
2. In a multi-device conversation, choose one device from the current request. A fixed-device conversation keeps its original device.
3. Confirm to enable the schedule. Manage it under **Conversation continuations** and see results in run history or the original conversation. Rename or delete completed tasks. To run again, create a new schedule from the conversation.

Times are stored in UTC. If the request changed, return to the conversation and schedule it again. Leave the indicated margin before the conversation expires. If an administrator shortens retention and the conversation expires, its schedules expire too.

A conversation timer retains its confirmed execution device and read selection. Its subagents use that same device. Changing or clearing devices in later chat does not retarget an enabled timer. Device access, connectivity and resource availability are rechecked on execution. After the timer finishes, later work uses the current owner input’s device selection and retrieval scope.

An enabled conversation timer survives ordinary follow-up chat, including “confirmed”; only an explicit pause or cancellation stops scheduling. When due, it waits for the conversation to become idle and executes the approved task text in the latest conversation context. The conversation is busy while it handles your message, waits for an approval or an automatic continuation, or still has an ordinary command running; running [background services](/features/agent-commands#background-services) do not hold a continuation back.

A one-time continuation keeps retrying for one hour after its scheduled time and, if it still cannot start, is recorded as **Missed** because the task did not start before its deadline. This does not count as a device-offline failure; schedule it again from the conversation if needed. Dispatch pins the current input revision, so new input during execution still fences the older turn. Permissions are rechecked without extending expiry or scope.

**Recurring continuations**: the agent can create a recurring continuation when you ask, for example “every 10 minutes, read the service log and sample its memory and CPU, 3 times, and stop the service on the last run”. It runs in the original conversation at a fixed interval of at least 1 minute and needs a run limit, an end time, or both. The end time cannot be later than the conversation's retention window: it is cut to the window at creation, and the window's end is used when none is given. The timer is enabled at once without approval. A **Recurring conversation timer enabled** card appears in the conversation with the interval, limits and first run time as created; **View task** opens the task page.

- **Busy conversations do not skip runs**: when a run falls due while the conversation is busy, it waits until the conversation is idle. Further due times during the wait merge into that one run and appear as its missed occurrences in run history.
- **Limits and end**: the run limit counts only runs that actually start. No new run starts at or after the end time; a run that has not started by then is recorded as missed. The task becomes **Completed** when the runs are used up or the end time is reached.
- **Last run**: each run tells the agent which run it is and whether it is the last, so the agent can wrap up on the last run, for example by stopping a background service that is no longer needed.
- **Ended by the agent**: during a scheduled run the agent can view and end its own task. The current run finishes normally and no further runs start; tasks you created by hand can only be ended by you. A scheduled run cannot create or change tasks, and cannot end any other task.

On the task page, the Conversation continuations tab shows a recurring continuation's interval, end time, run limit, runs so far and runs remaining, the next run time and the following run times. While a run waits, it shows **Waiting for the conversation to be idle** or **Waiting for the device**. The card in the conversation shows only what was created; the task page has the current count and waiting state.

After creation, a recurring continuation offers only **Cancel this run** and delete. It cannot be renamed, edited, rescheduled, paused or resumed, and its failure threshold cannot be changed; to adjust it, delete it and ask the agent to create a new one. Cancelling the current run also discards due times that have not started yet; the next run follows the schedule. When consecutive failures reach the failure threshold, or a run has an unknown outcome, the task ends and the task page shows why.

An action with an unknown outcome is shown as unknown in the original conversation; a late real result follows the original conversation's delivery rules and appears when it qualifies to be written back.

During a scheduled run the agent can view, read and stop your background services on the run's execution device, but cannot start a new one. Service output it reads is sent to the model under the run's authorization, like any other material in the run. A service that exits during the run has its result added to the conversation after the run ends, and then follows the rules in [Command results and automatic continuation](/features/agent-commands#command-result-continuation).

Stopping the main conversation ends a scheduled run in progress. Later continuations of this conversation pause together with queued messages until you select **Resume queue** or send a new message. Due times during the pause merge into one run, which runs once after you resume; the schedule then continues. A one-time continuation keeps its original latest start time and is recorded as missed once that passes.

While a durable goal runs, the end of each goal segment first tries one due conversation continuation. If it can start, it runs first and the goal continues with its next segment afterwards; if it cannot start, for example because the device is offline, the goal continues as usual. Queued automatic continuations, and waits for an approval or for subagents, come before a scheduled continuation.

## Independent tasks and run history

An independent task starts a new conversation from its instructions on each run. Device actions are subject to current policy and granted scope. Where approval is needed, the AI reviewer handles eligible requests by default. Decisions requiring your attention appear in run history. A one-time approval covers only that call.

In run details, check the directory and purpose before approving, denying or removing access. The grant covers browsing, search and plain text reads in scope. Changes, restores and external sends require separate authorization. Directory access has no fixed expiry, but the run deadline limits approval waits. Removing access ends the wait and blocks further reads. Completed changes remain in place.

Use “Resume future runs” on a paused task to recheck the current device and model conditions. Resuming does not catch up paused occurrences. “Run once now” creates a fresh occurrence for an active independent task without changing its calendar. “Cancel this run” in history targets only that occurrence; a cancellation request does not mean a dispatched operation has been undone.

Paused one-time conversation continuations can also be resumed. The original requirement revision must remain unchanged, execution outcomes must be resolved, and the one-shot time must still be in the future; reschedule an elapsed time first. Recurring continuations cannot be paused or resumed. Resuming adds no conversation permissions, and execution rechecks current authorization.

You can also choose a device and an existing conversation from task management to create a one-time continuation. The list contains conversations available to the current owner; saving and enabling recheck the original requirement revision. An independent automation you create manually is enabled at once. One proposed by AI in a conversation waits in that turn until the AI reviewer or you approve or reject it.

The task list shows consecutive failures and the pause threshold. You can change the threshold while no run is active (default: 3). Raising it does not resume a paused task. Ordinary failures below the threshold allow the next scheduled occurrence; unknown outcomes or invalid authorization require resolution and explicit resumption. A recurring continuation's threshold cannot be changed, and the task ends when it is reached.

An enabled task uses revised instructions on subsequent runs. Rescheduling does not expand permissions.

The OSS owner can configure server-wide independent task limits in **Settings → Scheduled task budgets**. Initial ceilings are 24 occurrences per UTC day, 64 tool calls, 100,000 model tokens and 900 seconds per run. Changes use a persisted revision check. Each run uses the limits current when it starts; changes apply to later runs. Higher ceilings do not grant task permissions or resume paused tasks. Reload after a save conflict or uncertain response.

When rescheduling, the editor displays the existing rule in the selected time zone. Saving unchanged values preserves the UTC rule; changing the display zone projects the original rule again. After changing the timing, preview up to five future occurrences and confirm before saving. The server checks the conversion input and version again; changed results require renewed confirmation. Interval anchors are also converted by the server, then run at fixed elapsed intervals.

Future times shown for paused tasks are a rule preview, not an indication that the task is enabled.

## Ongoing work and goals

In a personal conversation, select one device for **Continue working**. If several devices are selected, choose the goal device before sending. The goal keeps that device and its original request authority when you change the selection for later messages. Device-page conversations use their fixed device.

Open **+** below the input and select **Continue working** when sending a request to start a bounded, durable goal. On desktop, Web, iOS and Android, the goal panel above the conversation defaults to a single row with a goal preview and current status. Select it to expand the full text, progress and controls; the expanded area has a height limit and scrolls. Switching to a subagent keeps the main goal visible; controls belong to the main conversation. Details show usage and deadline.

When waiting for you, reply to the displayed question; paused goals have resume or retry controls. Pause and cancellation are separate owner actions. After disconnection, the card labels its state as last known. The platform controls goal budget switches and values; owners cannot increase the budget of one goal. Running goals use changes at their next budget check. The AI can also propose a goal from a normal conversation, but the proposal does not run until you or the enabled approval AI approve its exact text.

Completion is reported by the AI. If work remains, select **Goal is still incomplete** in the completed goal details, edit the new request and send it, or ask the AI to propose a new goal. The new goal references the earlier completion summary and evidence while the old goal remains completed with its original usage; the server verifies that both goals belong to the same conversation. A new message during an active goal stops its planning without silently changing the approved goal text.

If the goal needs a different scope, the AI asks for clarification, then proposes the complete revised text for approval by you or the enabled approval AI. Approval keeps the same goal ID and spent budget. Device actions remain subject to their own permissions.

If a goal pauses because the agent policy changed, cancel it in the goal details and send the request again.

If the next segment of a goal cannot start with its current input, the goal and its subagents pause with that reason; retry or cancel it in the goal details. Temporary connection or storage faults instead delay the next attempt, with longer waits after repeated failures.

While a background task runs, the agent can work on independent steps. If it needs a result, the goal panel shows that it is waiting. The agent can continue when the result arrives.

When a segment reaches its step limit, the goal can continue within the remaining budget. Check the goal card if it reaches the overall budget, time limit or limit on consecutive segments without progress.

You or the AI reviewer can approve a new or revised goal. Approval lets the agent continue within the current budget. The conversation mode and device policy still govern individual actions. If the original task runs out of time or calls while the request is pending, send a new message to propose the goal again.

The default model token total for a long-running goal is 10,000,000. Model calls, tool calls and segments default to 1,000, 2,000 and 200, with settings-page ceilings of 10,000, 20,000 and 2,000; an enabled cumulative active-time limit accepts up to 168 hours (7 days). Main-agent calls, compaction and report corrections share the original goal's usage; subagents are counted on their own. Pausing and resuming do not reset usage. The owner can configure the server-wide total in **Settings → Long-running goal budget**.

### When a goal ends

Active time and goal lifetime are unlimited by default and can be configured separately. Active time counts model, summary and review calls, including concurrent calls individually. Lifetime starts at creation and includes waiting and downtime. Disabling a limit preserves usage, other budgets and device availability limits.

## Subagents

Try “Have two subagents check one device each, then summarize their findings when both finish.” Subagents can cite tool results from their own conversations. The main agent receives a result summary and the evidence count. Open the corresponding subagent tab to inspect the original records. Each subagent needs its own directory and action permissions.

For work you request directly, the main agent need not wake again for the same progress or result after reading it in full. Opening the task list yourself does not acknowledge messages for the main agent. Questions, blockers, new updates and your actions still reach it. History and unread markers are preserved.

The main agent can keep persistent subagents for a conversation and assign them tasks. Each subagent has its own conversation and a task list; it decides how to complete its tasks and records each task as to do, in progress, blocked, done, could not finish or cancelled. The main agent and a subagent can also send each other ordinary messages, for example to clarify a task. A subagent keeps its conversation across tasks, so follow-ups to earlier work go to the subagent that did it.

Subagents appear as tabs at the bottom of the conversation, next to the main conversation. A tab shows the subagent's name, its number of unfinished tasks, a dot for ended tasks you have not seen, status cues while it is running or waiting for an offline device, and a highlighted title while it waits for your approval or answer. Opening a tab shows:

- **Tasks**: each task's title, state and current result summary (stale summaries are cleared when the state changes without a new summary). Expand a task to see its details and acceptance criteria. Select **Cancel task** to cancel an unfinished one; both the subagent and the main agent are told. When that was the last unfinished task with no other pending input, the subagent's current turn also stops (running background services stay up).
- The subagent's conversation: its messages, reasoning, tool calls and screenshots.
- Its questions and approvals. Answer and decide them in the tab, as in the main conversation.
- **Delete subagent**: cancels its unfinished tasks, stops its current work and tells the main agent. A deleted subagent disappears from every client; actions still open in another client are rejected after it refreshes.

The **+** menu of a tab opens the subagent's attachments, context, working directories, permission history and background tasks. When subagents wait for you, a notice above the main input links to each of them. Only the ended tasks actually displayed in the tab are marked read on your clients; unloaded older tasks remain unread.

When a task changes state or a subagent sends a message, the update reaches the main agent. An idle main conversation starts a turn when an update still needs attention. The main agent reads the results and decides whether the work is done. While a goal or scheduled run is working, updates arrive with its next step instead. The main agent can also wait for updates of selected tasks. Updates and their results are information from the subagent: they never grant permissions.

If a subagent stops while tasks are still unfinished, or uses up its allowance, the main agent is told and can send it a message to continue.

A subagent works like the main agent, except that it cannot create subagents, propose goals or schedule a conversation to continue. When the main conversation may use them, it uses your personal instructions, memories and conversation history, and can request web search or page reads under the conversation's approval mode. It can read the attachments sent with its tasks while they remain in the main conversation. To access a folder approved in the main conversation, the subagent needs separate permission.

Permissions granted in the main conversation do not carry over: subagent actions follow the conversation mode and device policy. Work from external sources, such as an issue subscription, does not use your memories or conversation history.

A subagent uses all of the main conversation's devices, or only those the main agent chose when creating it. When a later message removes a device from the main conversation, the subagent can no longer use it. If further work needs an offline device, the subagent can wait for that device and continue when it reconnects.

Stopping the main conversation asks whether to stop the subagents too, which stops their current work and cancels their unfinished tasks. Stopping only the main agent leaves the subagents working on their tasks. When a goal or scheduled run ends, the unfinished tasks it assigned are cancelled; tasks assigned before it continue.

The device owner sets subagent limits under **Settings → Subagent policy**:

| Setting | Meaning | Default |
|---|---|---|
| Subagents per conversation | How many subagents one main conversation can keep, 1–64. Deleting one makes room. | 16 |
| Model calls per task or message | Model calls a subagent can make after each task or message it receives. | 1000 |
| Tool calls per task or message | Tool calls a subagent can make, counted the same way. | 2000 |

A subagent's usage is counted on its own and does not use the budget of the main conversation, a goal or a scheduled run. When a subagent of a scheduled run is still working after the run's own answer, the run waits for its tasks and continues with their updates within its original deadline.
