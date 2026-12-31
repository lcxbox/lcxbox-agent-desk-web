//! Stop signal before applying. The default operation reports counts only.
desk_agent_data_store::retire_collaboration_cli!(
    desk_signal::entity::agent_session,
    desk_signal::entity::agent_permission_resume,
    State,
    utc_now
);
