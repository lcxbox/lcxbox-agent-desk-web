//! Shared model history windows and frozen native output retention.
use crate::AgentStoreError;
use desk_agent_protocol::ai_agent::source::SourceUsePolicy;
use desk_diagnose_core::{
    ai_agent::{
        output_archive::ArchivedAgentOutput,
        retrieval_query::QuerySourceVersion,
        retrieval_state::{FrozenRetrievalQuery, FrozenRetrievalRequest, QueryCursor},
        seam::AgentDataReadUse,
    },
    native_ids::{self, Kind},
};

#[derive(Clone)]
pub struct RetainedSources {
    pub policy: SourceUsePolicy,
    pub read_roots: Vec<desk_diagnose_core::ai_agent::seam::AgentReadRoot>,
}

pub fn retained_sources(root: &ArchivedAgentOutput) -> Option<RetainedSources> {
    root.retained_policy
        .clone()
        .filter(|policy| policy.history_retention_allowed && !policy.no_copy)
        .map(|policy| RetainedSources {
            policy,
            read_roots: root.retained_roots.clone(),
        })
}

pub fn window_anchor(
    query: &FrozenRetrievalQuery,
) -> Result<(&QuerySourceVersion, &str), AgentStoreError> {
    if let FrozenRetrievalRequest::Window {
        anchor,
        conversation_id,
        ..
    } = &query.request
    {
        Ok((anchor, conversation_id))
    } else {
        Err(AgentStoreError::Inaccessible)
    }
}
pub fn page_cursor(
    query_id: &str,
    logical_call_id: &str,
    forward: bool,
) -> Result<(String, String), AgentStoreError> {
    let page = native_ids::stable(
        Kind::AgentPageCursor,
        &("window-page-v1", query_id, logical_call_id, forward),
    );
    let cursor = QueryCursor::new(query_id, &page)
        .map_err(AgentStoreError::Invalid)?
        .encode();
    Ok((page, cursor))
}

pub fn decision_use(anchor: &AgentDataReadUse) -> AgentDataReadUse {
    let mut decision = anchor.clone();
    decision.decision_roots = std::mem::take(&mut decision.roots);
    decision
}
