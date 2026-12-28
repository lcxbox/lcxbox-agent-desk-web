pub mod agent_action_item;
pub mod agent_approval_delegation;
pub mod agent_approval_review;
pub mod agent_capability_dispatch_outbox;
pub mod agent_capability_grant;
pub mod agent_exec_task;
pub mod agent_goal_open_request;
pub mod agent_goal_run;
pub mod agent_grant_reservation;
pub mod agent_permission_resume;
pub mod agent_run_event;
pub use desk_agent_data_store::entity::agent_schedule;
pub use desk_agent_data_store::entity::agent_schedule_run;
pub mod agent_session;
pub use desk_agent_data_store::entity::agent_owner_question;
pub use desk_agent_data_store::entity::agent_session_history_chunk;
pub use desk_agent_data_store::entity::agent_view_clock;
pub mod approval_model_probe_observation;
pub mod device_code;
pub mod host_remote_access_state;
pub mod model_egress_receipt;
pub mod model_probe_observation;
pub mod turn_usage;

pub use desk_agent_data_store::entity::agent_task_budget_reservation;

pub use desk_agent_data_store::entity::agent_secret;
pub use desk_agent_data_store::entity::agent_upload;

pub use desk_agent_data_store::entity::{
    agent_decision_resume, agent_skill, agent_skill_fetch, agent_skill_proposal, agent_skill_scan,
    agent_skill_scope, agent_skill_version,
};

pub mod agent_file_recovery_cleanup;
pub mod agent_file_recovery_scope;

pub mod agent_attachment;
pub mod agent_skill_asset;

pub use desk_agent_data_store::entity::agent_delegation_group;

pub use desk_agent_data_store::entity::{
    agent_subagent, agent_subagent_mailbox, agent_subagent_task,
};

pub use desk_agent_data_store::entity::agent_delegation_reservation;

pub mod agent_approval_trace;
pub mod agent_approval_trace_part;

pub mod agent_approval_attempt;

pub use desk_agent_data_store::entity::agent_citation;
pub use desk_agent_data_store::entity::agent_control_receipt;
pub mod agent_device_binding;
pub use desk_agent_data_store::entity::agent_history;
pub use desk_agent_data_store::entity::agent_history_conversation;
pub use desk_agent_data_store::entity::agent_history_coverage;
pub use desk_agent_data_store::entity::agent_origin;
// Signal also owns native maintenance cleanup cursors in this table.
pub mod agent_quota;
pub use desk_agent_data_store::entity::agent_memory;
pub use desk_agent_data_store::entity::agent_memory_commit;
pub use desk_agent_data_store::entity::agent_memory_revision;
pub use desk_agent_data_store::entity::agent_memory_source;
pub use desk_agent_data_store::entity::agent_memory_tombstone;
pub use desk_agent_data_store::entity::agent_memory_use;
pub use desk_agent_data_store::entity::agent_runtime;
pub use desk_agent_data_store::entity::agent_search_document;
pub use desk_agent_data_store::entity::agent_search_term;
pub use desk_agent_data_store::entity::agent_source_use;

pub use desk_agent_data_store::entity::agent_data_authorization;
pub use desk_agent_data_store::entity::agent_device_roster;
pub use desk_agent_data_store::entity::agent_main_request;
pub use desk_agent_data_store::entity::agent_model_input_item;
pub use desk_agent_data_store::entity::agent_model_output;
pub use desk_agent_data_store::entity::agent_read_projection;
pub use desk_agent_data_store::entity::agent_retrieval_query;
pub use desk_agent_data_store::entity::agent_snapshot_input;
pub use desk_agent_data_store::entity::agent_snapshot_root;
pub use desk_agent_data_store::entity::agent_source_suppression;
pub use desk_agent_data_store::entity::{
    agent_issue_admission, agent_issue_event, agent_issue_reply, agent_issue_source,
    agent_issue_subscription,
};
