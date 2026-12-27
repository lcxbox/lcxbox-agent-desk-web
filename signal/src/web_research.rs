//! OSS central Web Research adapters over the shared validated connectors.

use desk_agent_protocol::AgentError;
pub use desk_agent_protocol::tool_names::{WEB_FETCH_PAGE, WEB_SEARCH};
use desk_diagnose_core::seam::ToolRunOutput;
pub use desk_diagnose_core::web_research::{
    ValidatedFetch, ValidatedSearch, validate_fetch_arguments, validate_search_arguments,
};
use desk_signal_facade::web_search::SearchConfig;

pub(crate) async fn fetch_public_web_page(
    validated: ValidatedFetch,
    max_fetch_bytes: usize,
) -> Result<ToolRunOutput, AgentError> {
    desk_signal_facade::web_fetch::fetch_public_web_page(validated, max_fetch_bytes).await
}

pub(crate) async fn search_public_web(
    config: &SearchConfig,
    validated: ValidatedSearch,
    server_call_id: &str,
) -> Result<ToolRunOutput, AgentError> {
    desk_signal_facade::web_search::search_configured_web(config, validated, server_call_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_diagnose_core::chat::ToolCall;

    #[test]
    fn fetch_and_search_preserve_the_selected_public_inputs() {
        let url = "https://example.com/report?q=1";
        let fetch = ToolCall {
            id: "fetch-1".into(),
            name: WEB_FETCH_PAGE.into(),
            arguments_json: serde_json::json!({"url":url}).to_string(),
        };
        assert_eq!(
            validate_fetch_arguments(&fetch)
                .unwrap()
                .initial_url()
                .as_str(),
            url
        );

        let search = ToolCall {
            id: "search-1".into(),
            name: WEB_SEARCH.into(),
            arguments_json: serde_json::json!({"query":"Rust language","max_results":5})
                .to_string(),
        };
        let input = validate_search_arguments(&search).unwrap();
        assert_eq!(input.query(), "Rust language");
        assert_eq!(input.max_results(), 5);
    }
}
