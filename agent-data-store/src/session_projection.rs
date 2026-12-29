//! Indexed projection fields derived from `PersistedAgentSession`.
//!
//! Authority remains `agent_session.state_json`; these scalar columns exist so
//! listing, attention, and approval candidate scans can filter and sort without
//! deserializing unrelated rows.

use desk_diagnose_core::chat::ChatRole;
use desk_diagnose_core::dynamic_run::PermissionRequestState;
use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};

/// Upper bound stored in `agent_session.first_question` so dynamic changes to
/// `conversation_title_max_chars` within this range retain full ellipsis parity.
pub const MAX_PROJECTED_FIRST_QUESTION_CHARS: usize = 1024;

/// Database string values of `TurnState` that represent an in-flight turn.
pub const ACTIVE_TURN_STATES: [&str; 2] = ["running", "awaiting_approval"];

/// Whether a stored `turn_state` string represents an active (non-settled) turn.
pub fn is_active_turn_state(state: &str) -> bool {
    matches!(state, "running" | "awaiting_approval")
}

/// Denormalized projection columns maintained alongside `PersistedAgentSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionProjection {
    pub first_question: Option<String>,
    pub client_conversation_id: Option<String>,
    pub surface: String,
    pub is_main: bool,
    pub is_workbench: bool,
    pub turn_state: String,
    pub has_decision_pause: bool,
    pub has_terminal_permission_wait: bool,
    pub has_open_question: bool,
    pub waiting_device_ref: Option<String>,
    pub pending_approval_count: i32,
    pub input_revision: i64,
    pub message_count: i32,
}

impl AgentSessionProjection {
    /// Derives the database projection columns from a decoded current-schema session.
    pub fn from_session(session: &PersistedAgentSession) -> Self {
        let first_question = session
            .first_question_summary
            .as_deref()
            .and_then(compact_question_prefix)
            .or_else(|| {
                session
                    .conversation
                    .iter()
                    .find(|message| {
                        message.role == ChatRole::User
                            && !desk_diagnose_core::permission_resume::is_resume_control_message(
                                message,
                            )
                    })
                    .and_then(|message| compact_question_prefix(&message.text))
            });

        let surface = match session.surface {
            AgentSessionSurface::AiAgent => "ai_agent",
            AgentSessionSurface::Unknown => "unknown",
        }
        .to_owned();

        let pending_permissions = session
            .permission_requests
            .iter()
            .filter(|request| {
                request.state == PermissionRequestState::Pending
                    && request.input_revision == session.input_revision
            })
            .count();

        let pending_directories = session
            .file_scope
            .records()
            .iter()
            .filter(|record| {
                desk_diagnose_core::directory_review::pending(session, &record.proposal.request_id)
                    .is_ok()
            })
            .count();

        let pending_total = pending_permissions.saturating_add(pending_directories);
        let msg_count = (session.archived_message_count as usize).saturating_add(
            session
                .conversation
                .iter()
                .filter(|message| {
                    !desk_diagnose_core::permission_resume::is_resume_control_message(message)
                })
                .count(),
        );

        Self {
            first_question,
            client_conversation_id: session.client_conversation_id.clone(),
            surface,
            is_main: session.agent_role.is_main(),
            is_workbench: session.agent_role.workbench_id().is_some(),
            turn_state: session.turn_state.as_str().to_owned(),
            has_decision_pause: session.decision_pause.is_some(),
            has_terminal_permission_wait: session.terminal_permission_request_id.is_some(),
            has_open_question: session
                .owner_question
                .as_ref()
                .is_some_and(|question| question.open),
            waiting_device_ref: desk_diagnose_core::subagent::wait::waiting_device_ref(session),
            pending_approval_count: i32::try_from(pending_total).unwrap_or(i32::MAX),
            input_revision: i64::try_from(session.input_revision).unwrap_or(i64::MAX),
            message_count: i32::try_from(msg_count).unwrap_or(i32::MAX),
        }
    }

    /// Safe default values for legacy/unclassified rows without current-schema state.
    pub fn legacy_default() -> Self {
        Self {
            first_question: None,
            client_conversation_id: None,
            surface: "unknown".into(),
            is_main: false,
            is_workbench: false,
            turn_state: "idle".into(),
            has_decision_pause: false,
            has_terminal_permission_wait: false,
            has_open_question: false,
            waiting_device_ref: None,
            pending_approval_count: 0,
            input_revision: 0,
            message_count: 0,
        }
    }
}

fn compact_question_prefix(question: &str) -> Option<String> {
    let prefix: String = question
        .split_whitespace()
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1)
        // Store two extra scalar chars: if char N+1 is whitespace, split_whitespace()
        // drops a trailing space, so char N+2 ensures non-whitespace overflow survives.
        .take(MAX_PROJECTED_FIRST_QUESTION_CHARS + 2)
        .collect();
    if prefix.is_empty() {
        None
    } else {
        Some(prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::AgentScope;
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
    use desk_agent_protocol::data_lineage::DestinationIdentity;
    use desk_diagnose_core::chat::{ChatMessage, ToolCallRef};
    use desk_diagnose_core::conversation_title;
    use desk_diagnose_core::dynamic_run::{PermissionRequest, PermissionRequestState};
    use desk_diagnose_core::file_scope::transaction::{
        FileScopeMutation, FileScopeUpdate, prepare,
    };
    use desk_diagnose_core::file_scope::{DirectoryConsentSource, DirectoryProposal};
    use desk_diagnose_core::permission_resume::model_bound_permission_resume_message;
    use desk_diagnose_core::proposal_review::{DecisionKind, DecisionPause};
    use desk_diagnose_core::session::TurnState;
    use desk_diagnose_core::subagent::role::AgentRole;

    fn sample_session() -> PersistedAgentSession {
        let mut session = PersistedAgentSession::new(
            "conv-1",
            "actor-1",
            "device-1",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-16T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.client_conversation_id = Some("client-1".into());
        session
    }

    #[test]
    fn first_question_preserves_truncation_parity_and_skips_resume_control() {
        let mut session = sample_session();
        let control = model_bound_permission_resume_message(
            "perm-resume-1".into(),
            DestinationIdentity::Model {
                connection_id: "conn-1".into(),
                connection_revision: 1,
                model_id: "model-1".into(),
                profile_revision: 1,
            },
            "resume control",
        )
        .expect("control message");
        assert!(desk_diagnose_core::permission_resume::is_resume_control_message(&control));

        let long_question = "word ".repeat(300);
        session.conversation = vec![
            control,
            ChatMessage::text(
                "msg-1",
                ChatRole::User,
                format!("  {long_question} \n\t tail  "),
            ),
            ChatMessage::text("msg-2", ChatRole::Assistant, "ok"),
        ];

        let proj = AgentSessionProjection::from_session(&session);
        assert_eq!(proj.message_count, 2);
        assert_eq!(proj.surface, "ai_agent");
        assert!(proj.is_main);
        assert!(!proj.is_workbench);
        assert_eq!(proj.client_conversation_id.as_deref(), Some("client-1"));

        for limit in [10, 40, 200, MAX_PROJECTED_FIRST_QUESTION_CHARS] {
            let expected = conversation_title::display(
                None,
                Some(session.conversation[1].text.clone()),
                limit,
            );
            let actual = conversation_title::display(None, proj.first_question.clone(), limit);
            assert_eq!(actual, expected, "mismatch at limit={limit}");
        }
    }

    #[test]
    fn workbench_root_keeps_both_is_main_and_is_workbench() {
        let mut session = sample_session();
        session.agent_role = AgentRole::Coordinator {
            workbench_id: "wb-1".into(),
            request_id: None,
            issue_source: None,
        };
        let proj = AgentSessionProjection::from_session(&session);
        assert!(proj.is_main);
        assert!(proj.is_workbench);
    }

    #[test]
    fn approval_counts_track_pending_permissions_directories_and_pauses() {
        let mut session = sample_session();
        session.input_revision = 3;
        session.control_revision = 2;
        session.turn_state = TurnState::Running;
        session.current_turn_id = Some("turn-1".into());
        session.current_request_id = Some("req-1".into());

        let dir_req_id = desk_diagnose_core::native_ids::stable(
            desk_diagnose_core::native_ids::Kind::DirectoryRequest,
            &(
                "directory-proposal",
                &(&session.conversation_id, 3_u64, "call-1"),
            ),
        );
        let mut agent = ChatMessage::agent_tool_calls(
            "assistant-1",
            "",
            vec![ToolCallRef {
                id: "call-1".into(),
                name: desk_agent_protocol::tool_names::DIRECTORY_REQUEST.into(),
                arguments_json: r#"{"path":"/work","purpose":"report"}"#.into(),
            }],
        );
        agent.turn_id = Some("turn-1".into());
        session.conversation = vec![
            ChatMessage::text("user-1", ChatRole::User, "inspect /work"),
            agent,
        ];

        let update = FileScopeUpdate {
            subject: session
                .file_scope_subject("actor-1", "device-1", &session.conversation_id)
                .unwrap(),
            client_conversation_id: "client-1".into(),
            client_request_id: dir_req_id.clone(),
            expected_revision: 0,
            mutation: FileScopeMutation::Propose {
                proposal: DirectoryProposal {
                    source_directory_handle: None,
                    request_id: dir_req_id.clone(),
                    requested_path: "/work".into(),
                    canonical_path: "/work".into(),
                    purpose: "report".into(),
                    source: DirectoryConsentSource::ModelProposal,
                    directory: ObjectRef {
                        token: "tok".into(),
                        snapshot_id: "snap".into(),
                        object_kind: ObjectKind::Directory,
                    },
                },
            },
        };
        let (mut session, _) = prepare(&session, &update, 1000).unwrap();
        session.turn_state = TurnState::Idle;
        session.decision_pause = Some(DecisionPause {
            kind: DecisionKind::Directory,
            id: dir_req_id.clone(),
            turn_id: "turn-1".into(),
            call_id: "call-1".into(),
            input_revision: 3,
            requested_at_unix_ms: 1000,
        });
        session.permission_requests = vec![
            PermissionRequest {
                schema_version: 1,
                request_id: "perm-1".into(),
                input_revision: 3,
                state: PermissionRequestState::Pending,
                items: vec![],
                created_at: "2026-12-16T00:00:00Z".into(),
                input_source: None,
                group: None,
            },
            PermissionRequest {
                schema_version: 1,
                request_id: "perm-stale".into(),
                input_revision: 2,
                state: PermissionRequestState::Pending,
                items: vec![],
                created_at: "2026-12-16T00:00:00Z".into(),
                input_source: None,
                group: None,
            },
        ];

        let proj = AgentSessionProjection::from_session(&session);
        assert!(proj.has_decision_pause);
        assert_eq!(proj.pending_approval_count, 2);
        assert_eq!(proj.input_revision, 3);
        assert!(!is_active_turn_state(&proj.turn_state));
        assert!(is_active_turn_state("running"));
        assert!(is_active_turn_state("awaiting_approval"));
    }

    #[test]
    fn subagent_status_projections_match_session_state() {
        let mut session = sample_session();
        let baseline = AgentSessionProjection::from_session(&session);
        assert!(!baseline.has_open_question);
        assert!(!baseline.has_terminal_permission_wait);
        assert_eq!(baseline.waiting_device_ref, None);

        session.terminal_permission_request_id = Some("perm-wait-1".into());
        session.owner_question = Some(Box::new(
            desk_diagnose_core::owner_question::OwnerQuestionWait {
                view: desk_agent_protocol::ai_agent::owner_question::OwnerQuestionView {
                    wait_id: "q-1".into(),
                    prompt: desk_agent_protocol::ai_agent::owner_question::OwnerPrompt::FollowUp {
                        text: "Need detail".into(),
                    },
                    deadline_unix_ms: None,
                },
                open: true,
                resumed_from: None,
                needs_adjustment: false,
                issuing_message_id: "msg-1".into(),
                goal: None,
            },
        ));
        session.subagent_wait = Some(desk_diagnose_core::subagent::wait::SubAgentWait {
            wait_id: "w-1".into(),
            tool_call_id: "call-2".into(),
            result_message_id: "msg-2".into(),
            target: desk_diagnose_core::subagent::wait::WaitTarget::Device {
                target_ref: "dev-alpha".into(),
            },
        });
        let waiting = AgentSessionProjection::from_session(&session);
        assert!(waiting.has_open_question);
        assert!(waiting.has_terminal_permission_wait);
        assert_eq!(waiting.waiting_device_ref.as_deref(), Some("dev-alpha"));

        // Closed question, cleared permission wait, and unmatched numeric device ID all clear.
        session.owner_question.as_mut().unwrap().open = false;
        session.terminal_permission_request_id = None;
        session.subagent_wait.as_mut().unwrap().target =
            desk_diagnose_core::subagent::wait::WaitTarget::Device {
                target_ref: "12345".into(),
            };
        let cleared = AgentSessionProjection::from_session(&session);
        assert!(!cleared.has_open_question);
        assert!(!cleared.has_terminal_permission_wait);
        assert_eq!(cleared.waiting_device_ref, None);
    }
}
