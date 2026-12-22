//! Worker-lifetime references for owner-selected terminal output.
//!
//! The PTY reader keeps only a bounded recent suffix in memory and issues an
//! immutable short-lived reference with each output update. The Agent can
//! later resolve only a reference the owner selected for this input; raw output
//! is never persisted in the Agent session and is redacted before it leaves the
//! edge.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};

use desk_agent_protocol::computer_use::{
    ObjectKind, ObjectRef, TerminalOutputInspectOutput, TerminalOutputInspectParams,
    TerminalOutputProjection, TerminalOutputSelection,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::redaction::{Redactor, RegexRedactor};

const TERMINAL_REF_TTL_SECS: i64 = 5 * 60;
const MAX_RECENT_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_TERMINAL_REFS: usize = 8_192;
const MAX_SELECTED_OUTPUTS: usize = 8;
const MAX_HELD_OUTPUTS: usize = 256;

struct Candidate {
    terminal: String,
    output: Arc<StoredOutput>,
}

struct HeldOutput {
    actor: String,
    device: String,
    output: Arc<StoredOutput>,
}

impl HeldOutput {
    fn active(&self, now: jiff::Timestamp) -> bool {
        self.output.expires_at
            + jiff::SignedDuration::from_millis(
                desk_diagnose_core::input_read_context::TERMINAL_HOLD_EXTENSION_MS as i64,
            )
            > now
    }
}

struct StoredOutput {
    reference: ObjectRef,
    expires_at: jiff::Timestamp,
    content: String,
    source_truncated: bool,
}

#[derive(Default)]
struct RecentOutput {
    content: String,
    truncated: bool,
}

struct StoreState {
    incarnation: String,
    sequence: u64,
    recent_by_terminal: HashMap<String, RecentOutput>,
    candidates: VecDeque<Candidate>,
    held: HashMap<String, HeldOutput>,
}

impl Default for StoreState {
    fn default() -> Self {
        Self {
            incarnation: uuid::Uuid::new_v4().to_string(),
            sequence: 0,
            recent_by_terminal: HashMap::new(),
            candidates: VecDeque::new(),
            held: HashMap::new(),
        }
    }
}

fn store() -> &'static Mutex<StoreState> {
    static STORE: OnceLock<Mutex<StoreState>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(StoreState::default()))
}

pub fn reset_worker_incarnation() {
    if let Ok(mut state) = store().lock() {
        *state = StoreState::default();
    }
}

pub fn reset_terminal(terminal_id: &str) {
    if let Ok(mut state) = store().lock() {
        state.recent_by_terminal.remove(terminal_id);
        state.candidates.retain(|c| c.terminal != terminal_id);
    }
}

pub fn close_terminal(terminal_id: &str) {
    reset_terminal(terminal_id);
}

/// Append one PTY output chunk and mint an immutable snapshot of the bounded
/// recent suffix. Terminal output delivery itself must continue if issuing a
/// reference fails, so callers may safely drop the error and omit the field.
pub fn append_and_issue(terminal_id: &str, chunk: &str) -> Result<ObjectRef, AgentError> {
    if terminal_id.trim().is_empty() || chunk.is_empty() {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "terminal output reference requires a live terminal and non-empty output",
            false,
        ));
    }
    let mut state = store().lock().map_err(|_| unavailable())?;
    let now = jiff::Timestamp::now();
    while state.candidates.len() >= MAX_TERMINAL_REFS
        || state
            .candidates
            .front()
            .is_some_and(|c| c.output.expires_at <= now)
    {
        state.candidates.pop_front();
    }
    state.held.retain(|_, held| held.active(now));
    let recent = state
        .recent_by_terminal
        .entry(terminal_id.to_string())
        .or_default();
    recent.content.push_str(chunk);
    recent.truncated |= recent.content.len() > MAX_RECENT_OUTPUT_BYTES;
    truncate_utf8_prefix(&mut recent.content, MAX_RECENT_OUTPUT_BYTES);
    let content = recent.content.clone();
    let source_truncated = recent.truncated;
    state.sequence = state.sequence.saturating_add(1);
    let snapshot_id = format!("{}:{}", state.incarnation, state.sequence);
    let token = uuid::Uuid::new_v4().to_string();
    let expires_at = now + jiff::SignedDuration::from_secs(TERMINAL_REF_TTL_SECS);
    let reference = ObjectRef {
        token,
        snapshot_id,
        object_kind: ObjectKind::TerminalOutput,
        expires_at: desk_utils::datetime::rfc3339(expires_at),
    };
    state.candidates.push_back(Candidate {
        terminal: terminal_id.to_owned(),
        output: Arc::new(StoredOutput {
            reference: reference.clone(),
            expires_at,
            content,
            source_truncated,
        }),
    });
    Ok(reference)
}

fn stale() -> AgentError {
    error(
        AgentErrorKind::InvalidInput,
        "Terminal snapshot is unavailable. Select fresh output before sending again.",
        false,
    )
}

pub(super) fn select(
    operation: TerminalOutputSelection,
    actor: &str,
    device: &str,
) -> Result<String, AgentError> {
    let mut state = store().lock().map_err(|_| unavailable())?;
    let now = jiff::Timestamp::now();
    state.held.retain(|_, held| held.active(now));
    let id = operation.selection_id();
    let existing = state.held.get(id);
    if existing.is_some_and(|held| held.actor != actor || held.device != device) {
        return Err(stale());
    }
    match operation {
        TerminalOutputSelection::Pin {
            reference,
            selection_id,
        } => {
            if let Some(held) = existing {
                return (reference == held.output.reference)
                    .then_some(selection_id)
                    .ok_or_else(stale);
            }
            if state.held.len() >= MAX_HELD_OUTPUTS {
                return Err(error(
                    AgentErrorKind::OutputLimitExceeded,
                    "Too many terminal snapshots are in use. Finish a pending request first.",
                    true,
                ));
            }
            let output = state
                .candidates
                .iter()
                .rev()
                .find(|c| c.output.reference == reference && c.output.expires_at > now)
                .map(|c| Arc::clone(&c.output))
                .ok_or_else(stale)?;
            state.held.insert(
                selection_id.clone(),
                HeldOutput {
                    actor: actor.into(),
                    device: device.into(),
                    output,
                },
            );
            Ok(selection_id)
        }
        TerminalOutputSelection::Release { selection_id } => {
            state.held.remove(&selection_id);
            Ok(selection_id)
        }
    }
}

pub(super) fn inspect(
    params: &TerminalOutputInspectParams,
    actor: &str,
    device: &str,
) -> Result<TerminalOutputInspectOutput, AgentError> {
    inspect_at(params, actor, device, jiff::Timestamp::now())
}

fn inspect_at(
    params: &TerminalOutputInspectParams,
    actor: &str,
    device: &str,
    now: jiff::Timestamp,
) -> Result<TerminalOutputInspectOutput, AgentError> {
    if params.roots.len() != params.selection_ids.len()
        || params.roots.is_empty()
        || params.roots.len() > MAX_SELECTED_OUTPUTS
        || params.max_bytes < 512
        || params.max_bytes > 64 * 1024
    {
        return Err(error(
            AgentErrorKind::InvalidInput,
            "terminal output bounds exceed the selected-reference ceiling",
            false,
        ));
    }
    let redactor = RegexRedactor::new();
    let mut entries = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;
    let selected = {
        let mut state = store().lock().map_err(|_| unavailable())?;
        state.held.retain(|_, held| held.active(now));
        params
            .roots
            .iter()
            .zip(&params.selection_ids)
            .map(|(reference, id)| {
                state
                    .held
                    .get(id)
                    .filter(|held| {
                        held.actor == actor
                            && held.device == device
                            && held.output.reference == *reference
                    })
                    .map(|held| Arc::clone(&held.output))
                    .ok_or_else(stale)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    for stored in &selected {
        let redacted = redactor.redact(&stored.content).map_err(|_| {
            error(
                AgentErrorKind::PermissionDenied,
                "terminal output could not be redacted safely",
                false,
            )
        })?;
        let remaining = (params.max_bytes as usize).saturating_sub(total_bytes);
        if remaining == 0 {
            truncated = true;
            break;
        }
        let (content, entry_truncated) = truncate_utf8_value(redacted.text, remaining);
        total_bytes = total_bytes.saturating_add(content.len());
        entries.push(TerminalOutputProjection {
            snapshot_id: stored.reference.snapshot_id.clone(),
            display_summary: "recent terminal output".into(),
            content,
            redaction_count: redacted.kinds.len() as u32,
            recent_tail: true,
            source_truncated: stored.source_truncated,
            read_truncated: entry_truncated,
            truncated: stored.source_truncated || entry_truncated,
        });
        truncated |= stored.source_truncated || entry_truncated;
        if entry_truncated {
            break;
        }
    }
    // The host acknowledges disposal only after it commits the read receipt.
    Ok(TerminalOutputInspectOutput { entries, truncated })
}

fn truncate_utf8_prefix(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut start = value.len() - max_bytes;
    while !value.is_char_boundary(start) {
        start += 1;
    }
    value.drain(..start);
}

fn truncate_utf8_value(mut value: String, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value, false);
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    (value, true)
}

fn unavailable() -> AgentError {
    error(
        AgentErrorKind::Internal,
        "terminal reference store is unavailable",
        true,
    )
}

fn error(kind: AgentErrorKind, message: impl Into<String>, retryable: bool) -> AgentError {
    AgentError {
        kind,
        message: message.into(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    fn pin(reference: &ObjectRef, id: &str) -> Result<String, AgentError> {
        select(
            TerminalOutputSelection::Pin {
                reference: reference.clone(),
                selection_id: id.into(),
            },
            "owner",
            "device",
        )
    }
    fn read(
        roots: Vec<ObjectRef>,
        max_bytes: u32,
    ) -> Result<TerminalOutputInspectOutput, AgentError> {
        let selection_ids = roots
            .iter()
            .map(|reference| pin(reference, &uuid::Uuid::new_v4().to_string()))
            .collect::<Result<_, _>>()?;
        inspect(
            &TerminalOutputInspectParams {
                roots,
                selection_ids,
                max_bytes,
            },
            "owner",
            "device",
        )
    }
    #[test]
    fn attached_terminal_snapshot_is_bounded_redacted_and_tamper_proof() {
        let _guard = test_lock();
        reset_worker_incarnation();
        reset_terminal("terminal-1");
        let object_ref = append_and_issue(
            "terminal-1",
            "build ok\nAuthorization: Bearer secret-terminal-token\n",
        )
        .unwrap();
        let output = read(vec![object_ref.clone()], 4096).unwrap();
        assert_eq!(output.entries.len(), 1);
        assert!(output.entries[0].content.contains("build ok"));
        assert!(!output.entries[0].content.contains("secret-terminal-token"));
        assert!(output.entries[0].redaction_count > 0);

        let mut tampered = object_ref;
        tampered.snapshot_id.push_str("-tampered");
        assert!(read(vec![tampered], 4096).is_err());
    }

    #[test]
    fn rolling_tail_retains_source_loss_independently_of_read_limit() {
        let _guard = test_lock();
        reset_worker_incarnation();
        let original = append_and_issue("tail", "original").unwrap();
        append_and_issue("tail", &"中".repeat(MAX_RECENT_OUTPUT_BYTES)).unwrap();
        let tail = append_and_issue("tail", "end").unwrap();
        let output = read(vec![original, tail.clone()], 64 * 1024).unwrap();
        assert!(output.truncated);
        assert!(!output.entries[0].source_truncated);
        assert!(output.entries[1].recent_tail);
        assert!(output.entries[1].source_truncated);
        assert!(!output.entries[1].read_truncated);
        assert!(output.entries[1].content.ends_with("end"));
        let limited = read(vec![tail], 512).unwrap();
        assert!(limited.entries[0].read_truncated);
        assert!(limited.entries[0].source_truncated);
        reset_terminal("tail");
        let fresh = append_and_issue("tail", "new").unwrap();
        assert!(!read(vec![fresh], 4096).unwrap().entries[0].source_truncated);
    }

    #[test]
    fn a_full_pool_does_not_leave_a_gap_in_the_next_snapshot() {
        let _guard = test_lock();
        reset_worker_incarnation();
        let first = append_and_issue("tail", "before ").unwrap();
        pin(&first, "one").unwrap();
        pin(&first, "one").unwrap();
        pin(&first, "two").unwrap();
        pin(&first, "three").unwrap();
        for _ in 0..MAX_TERMINAL_REFS {
            append_and_issue("other", "x").unwrap();
        }
        assert!(pin(&first, "late").is_err());
        let last = append_and_issue("tail", "during after").unwrap();
        assert!(pin(&last, "one").is_err());
        assert_eq!(
            read(vec![last], 4096).unwrap().entries[0].content,
            "before during after"
        );
        close_terminal("tail");
        let mut params = TerminalOutputInspectParams {
            selection_ids: vec!["one".into()],
            roots: vec![first],
            max_bytes: 4096,
        };
        let later = jiff::Timestamp::now() + jiff::SignedDuration::from_mins(10);
        assert!(inspect_at(&params, "other", "device", later).is_err());
        assert!(inspect_at(&params, "owner", "other", later).is_err());
        let release = TerminalOutputSelection::Release {
            selection_id: "one".into(),
        };
        for _ in 0..2 {
            select(release.clone(), "owner", "device").unwrap();
        }
        assert!(inspect_at(&params, "owner", "device", later).is_err());
        params.selection_ids[0] = "two".into();
        assert_eq!(
            inspect_at(&params, "owner", "device", later)
                .unwrap()
                .entries[0]
                .content,
            "before "
        );
        assert_eq!(
            inspect_at(&params, "owner", "device", later)
                .unwrap()
                .entries[0]
                .content,
            "before "
        );
        select(
            TerminalOutputSelection::Release {
                selection_id: "two".into(),
            },
            "owner",
            "device",
        )
        .unwrap();
        assert!(inspect_at(&params, "owner", "device", later).is_err());
        params.selection_ids[0] = "three".into();
        assert!(
            inspect_at(
                &params,
                "owner",
                "device",
                later + jiff::SignedDuration::from_hours(1)
            )
            .is_err()
        );
        reset_worker_incarnation();
    }

    #[test]
    fn full_selection_pool_keeps_existing_holders() {
        let _guard = test_lock();
        reset_worker_incarnation();
        let candidate = append_and_issue("tail", "selected").unwrap();
        for i in 0..MAX_HELD_OUTPUTS {
            pin(&candidate, &i.to_string()).unwrap();
        }
        assert!(pin(&candidate, "another").is_err());
        assert!(pin(&candidate, "1").is_ok());
        close_terminal("tail");
        assert!(pin(&candidate, "1").is_ok());
        reset_worker_incarnation();
        assert!(pin(&candidate, "1").is_err());
    }

    #[test]
    fn worker_reset_makes_terminal_reference_stale() {
        let _guard = test_lock();
        reset_worker_incarnation();
        let object_ref = append_and_issue("terminal-2", "hello\n").unwrap();
        reset_worker_incarnation();
        assert!(read(vec![object_ref], 4096).is_err());
    }
}
