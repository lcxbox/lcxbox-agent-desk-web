//! Signal redacts the inline context and calls the configured model once per completion.

use crate::config::connection::DatabaseConnection;
use actix_web::web;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use desk_agent_protocol::provenance::AiProvenance;
use desk_agent_protocol::terminal_complete::{TerminalCompleteAsk, TerminalCompleteResult};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::chat::ModelTurn;
use desk_diagnose_core::redaction::RegexRedactor;
use desk_diagnose_core::seam::{ModelRequest, ModelSeam, NullTurnSink};
use desk_diagnose_core::terminal_complete::{
    CompletionRedaction, build_completion_model_request, parse_completions_observed,
    redact_completion_ask, validate_completion_raw_input,
};
use desk_signal_facade::model::connection::{ConnectionState, SharedConnectionMap};
use desk_signal_facade::model::signal::{SignalingModel, SignalingType};

use crate::agent_runtime::record_metered;
use crate::model_dial::SignalModelSeam;
use crate::model_provider;

fn redaction_failed_error() -> AgentError {
    AgentError {
        kind: AgentErrorKind::RedactionFailed,
        message: "failed to redact terminal context".to_string(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

/// Send one notification-style signaling frame to a connection, if it is still in
/// the map. Best-effort: a gone connection or a write error is logged, not
/// surfaced.
async fn send_to_browser<T: serde::Serialize>(
    connection_map: &SharedConnectionMap,
    browser_connection_id: &str,
    request_id: &str,
    signaling_type: SignalingType,
    payload: &T,
) {
    let conn: Option<ConnectionState> = {
        let map = connection_map.read().await;
        map.get(browser_connection_id).cloned()
    };
    let Some(conn) = conn else {
        log::warn!("[terminal] browser {browser_connection_id} gone; dropping frame");
        return;
    };
    let frame = SignalingModel::new(
        request_id,
        signaling_type,
        None,
        Some(browser_connection_id.to_string()),
        serde_json::to_value(payload).ok(),
        None,
    );
    let text = match serde_json::to_string(&frame) {
        Ok(t) => t,
        Err(e) => {
            log::warn!("[terminal] failed to encode frame for {browser_connection_id}: {e}");
            return;
        }
    };
    if let Err(e) = conn.session.write().await.text(text).await {
        log::warn!("[terminal] failed to send frame to {browser_connection_id}: {e}");
    }
}

/// Answer a rejected completion ask with a failed result, as a dial failure is.
pub(crate) async fn reject_completion(
    connection_map: &SharedConnectionMap,
    browser_connection_id: &str,
    request_id: &str,
    error: AgentError,
) {
    let result = TerminalCompleteResult::failed(request_id.to_string(), error);
    send_to_browser(
        connection_map,
        browser_connection_id,
        request_id,
        SignalingType::TerminalCompletionsGenerated,
        &result,
    )
    .await;
}

async fn dial_configured_request(
    db: &DatabaseConnection,
    config: &model_provider::ModelProviderConfig,
    mut request: ModelRequest,
) -> Result<
    (
        ModelTurn,
        Option<String>,
        Option<desk_diagnose_core::model_observability::ObservationContext>,
    ),
    AgentError,
> {
    let seam = SignalModelSeam::from_config(config)?.with_context_db(db.clone());
    request.observation = seam.observation_context(
        request.use_case,
        desk_diagnose_core::model_observability::Origin::User,
    );
    if let Some(context) = &mut request.observation {
        context.attribution.surface = desk_diagnose_core::model_observability::Surface::Terminal;
    }
    let observation = request.observation.clone();
    let turn = seam.call(request, &mut NullTurnSink).await?;
    record_metered(observation.as_ref());
    // Return the model name so the caller can stamp AI provenance on the answer.
    Ok((turn, config.model.clone(), observation))
}

/// Run one completion turn: redact fail-closed, make a single tool-free model call,
/// and parse the answer into server-classified candidates. Returns the
/// [`TerminalCompleteResult`] streamed back (one frame per ask). A sensitive prefix
/// declines cleanly (empty, non-error); a redactor failure is a terminal error.
async fn run_completion_turn(
    db: &DatabaseConnection,
    request_id: &str,
    mut ask: TerminalCompleteAsk,
) -> TerminalCompleteResult {
    if validate_completion_raw_input(&ask).is_err() {
        return TerminalCompleteResult::ok(request_id, Vec::new());
    }
    let redactor = RegexRedactor::new();
    match redact_completion_ask(&redactor, &mut ask) {
        CompletionRedaction::Ready => {}
        CompletionRedaction::DeclineSensitivePrefix => {
            // Never dial the model with a prefix that carries a secret: decline
            // silently with no candidates.
            return TerminalCompleteResult::ok(request_id, Vec::new());
        }
        CompletionRedaction::Failed(reason) => {
            log::warn!("[complete] redaction failed, aborting before model dial: {reason}");
            return TerminalCompleteResult::failed(request_id, redaction_failed_error());
        }
    }

    let default_shell = ask.context.shell.clone();
    let prefix = ask.prefix.clone();
    let (gateway, max_output_tokens) = {
        use crate::config::ConfigConnection;
        let snapshot = db.config_read().await;
        (
            model_provider::project_from_snapshot(&snapshot),
            snapshot.terminal_completion.max_output_tokens,
        )
    };
    let request = build_completion_model_request(&ask, max_output_tokens);
    // Completion has no progressive UI: the candidates render together, so the
    // model text is not streamed.
    match dial_configured_request(db, &gateway, request).await {
        Ok((turn, model, observation)) => {
            let completions = parse_completions_observed(
                &turn,
                &prefix,
                &default_shell,
                observation.as_ref(),
                jiff::Timestamp::now().as_millisecond(),
            );
            mark_completions(TerminalCompleteResult::ok(request_id, completions), model)
        }
        Err(transport) => TerminalCompleteResult::failed(request_id, transport),
    }
}

/// Stamp the AI marking onto a completion result that carries candidates
/// (Art.50(2)). The completions are novel model-generated command suggestions, not
/// an assistive edit of the operator's input, so they are marked; an empty result
/// shows nothing AI-generated and is left unmarked. `model` is the resolved model
/// name when known (the desk-server config may leave it unset).
fn mark_completions(
    result: TerminalCompleteResult,
    model: Option<String>,
) -> TerminalCompleteResult {
    if result.completions.is_empty() {
        return result;
    }
    result.with_provenance(AiProvenance::stamp(
        model,
        Some(desk_utils::datetime::rfc3339(jiff::Timestamp::now())),
    ))
}

/// Drive a terminal completion centrally and stream the result to the browser.
/// Spawned by the control-frame authorizer (the model dial is `!Send`).
pub async fn run_completion(
    connection_map: web::Data<SharedConnectionMap>,
    db: DatabaseConnection,
    request_id: String,
    browser_connection_id: String,
    ask: TerminalCompleteAsk,
) {
    let result = run_completion_turn(&db, &request_id, ask).await;
    send_to_browser(
        connection_map.as_ref(),
        &browser_connection_id,
        &request_id,
        SignalingType::TerminalCompletionsGenerated,
        &result,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::terminal_complete::TerminalCompletionContext;

    /// A runtime probe table and an unconfigured file gateway; seam creation
    /// fails because the default configuration has no API key.
    async fn provider_db() -> DatabaseConnection {
        use sea_orm::{ConnectionTrait, Schema};
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        let schema = Schema::new(db.get_database_backend());
        db.execute(&schema.entity_table(crate::entity::model_probe_observation::Entity))
            .await
            .unwrap();
        db
    }

    fn complete_ask(prefix: &str, recent: &str) -> TerminalCompleteAsk {
        TerminalCompleteAsk {
            prefix: prefix.into(),
            context: TerminalCompletionContext {
                os: "linux".into(),
                shell: "bash".into(),
                cwd: Some("/srv".into()),
                recent_output: recent.into(),
            },
            model_id: None,
            org_id: None,
        }
    }

    #[actix_web::test]
    async fn completion_dials_saved_policy_capped_only_by_the_model_runtime_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let db = provider_db().await;
        model_provider::save(
            &db,
            model_provider::ModelProviderConfig {
                wire_protocol: Some(
                    desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
                ),
                base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
                model: Some("completion-test".into()),
                api_key: Some("synthetic-key".into()),
                runtime_max_output_tokens: 128000,
                max_context_tokens: Some(131072),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let capture = actix_web::rt::spawn(async move {
            let mut requests = Vec::<serde_json::Value>::new();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buffer = [0; 8192];
                    let n = socket.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buffer[..n]);
                    if let Some(head) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let length = String::from_utf8_lossy(&bytes[..head])
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if bytes.len() >= head + 4 + length {
                            requests.push(
                                serde_json::from_slice(&bytes[head + 4..head + 4 + length])
                                    .unwrap(),
                            );
                            break;
                        }
                    }
                }
                let answer = serde_json::json!({"choices":[{"delta":{"content":"{\"completions\":[{\"command\":\"echo hi\",\"note\":\"print\"}]}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}});
                let body = format!("data: {answer}\n\ndata: [DONE]\n\n");
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        for (revision, cap) in [32768, 256, 200000].into_iter().enumerate() {
            crate::terminal_completion_config::update(
                &db,
                &desk_signal_facade::terminal_completion::UpdateTerminalCompletionRequest {
                    expected_revision: revision as u64,
                    max_output_tokens: cap,
                },
            )
            .await
            .unwrap();
            let result = run_completion_turn(&db, "completion", complete_ask("echo ", "")).await;
            assert_eq!(result.completions.len(), 1, "{result:?}");
        }
        let requests = tokio::time::timeout(std::time::Duration::from_secs(5), capture)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|request| request["max_tokens"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [32768, 256, 128000]
        );
    }

    /// The completion redactor leaves a clean prefix `Ready`, so the turn would
    /// proceed to dial; the helper itself is pure, so we assert the classification
    /// branch directly (a secret in the prefix declines without dialling).
    #[test]
    fn completion_redaction_declines_sensitive_prefix() {
        let redactor = RegexRedactor::new();
        let mut ask = complete_ask("aws configure set secret AKIAIOSFODNN7EXAMPLE", "");
        assert!(matches!(
            redact_completion_ask(&redactor, &mut ask),
            CompletionRedaction::DeclineSensitivePrefix
        ));
    }

    fn sample_completion() -> desk_agent_protocol::terminal_complete::CommandCompletion {
        use desk_agent_protocol::RiskLevel;
        use desk_agent_protocol::exec::ExecDecision;
        desk_agent_protocol::terminal_complete::CommandCompletion {
            completion: "ctl status nginx".into(),
            note: "Show the nginx service status.".into(),
            risk: RiskLevel::Low,
            decision: ExecDecision::NotExecutable,
        }
    }

    /// A result carrying candidates is marked AI-generated with the resolved model;
    /// an empty result shows nothing AI-generated and stays unmarked.
    #[test]
    fn mark_completions_marks_only_nonempty_results() {
        let marked = mark_completions(
            TerminalCompleteResult::ok("r", vec![sample_completion()]),
            Some("gpt-4o".into()),
        );
        let prov = marked.provenance.expect("candidates carry a marking");
        assert_eq!(prov.model_id.as_deref(), Some("gpt-4o"));
        assert_eq!(
            prov.marking_scheme.as_deref(),
            Some(desk_agent_protocol::provenance::AI_MARKING_SCHEME_V1)
        );

        let empty = mark_completions(
            TerminalCompleteResult::ok("r", Vec::new()),
            Some("gpt-4o".into()),
        );
        assert!(empty.provenance.is_none());
    }

    /// The desk-server config may not surface a model name; the candidates are still
    /// marked (the marking scheme establishes AI-generation; the model is optional).
    #[test]
    fn mark_completions_marks_even_without_a_model_name() {
        let marked = mark_completions(
            TerminalCompleteResult::ok("r", vec![sample_completion()]),
            None,
        );
        let prov = marked.provenance.expect("candidates carry a marking");
        assert!(prov.model_id.is_none());
        assert_eq!(
            prov.marking_scheme.as_deref(),
            Some(desk_agent_protocol::provenance::AI_MARKING_SCHEME_V1)
        );
    }

    #[actix_web::test]
    async fn completion_keeps_config_instance_across_restart_and_allows_nonblocking_config_save_while_dialing()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let db = provider_db().await;
        model_provider::save(
            &db,
            model_provider::ModelProviderConfig {
                wire_protocol: Some(
                    desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
                ),
                base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
                model: Some("completion-test".into()),
                api_key: Some("synthetic-key".into()),
                runtime_max_output_tokens: 4096,
                max_context_tokens: Some(131072),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let (entered_dial, mut dial_started) = tokio::sync::mpsc::channel::<()>(1);
        let release_dial = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_clone = release_dial.clone();
        let server_task = actix_web::rt::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let _ = entered_dial.send(()).await;
            release_clone.notified().await;
            let answer = serde_json::json!({"choices":[{"delta":{"content":"{\"completions\":[{\"command\":\"ls\",\"note\":\"list\"}]}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}});
            let body = format!("data: {answer}\n\ndata: [DONE]\n\n");
            sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });

        let db_for_call = db.clone();
        let call_fut = actix_web::rt::spawn(async move {
            run_completion_turn(&db_for_call, "nonblock", complete_ask("l", "")).await
        });
        dial_started.recv().await.unwrap();

        // Mutate an unrelated gateway setting while dial is in flight: must complete without waiting on HTTP.
        use crate::config::ConfigConnection;
        let update_res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            db.config_context().update::<_, sea_orm::DbErr, _>(|cfg| {
                cfg.ai_gateway.exec_enabled = !cfg.ai_gateway.exec_enabled;
                Ok(Some(()))
            }),
        )
        .await
        .expect("config update must not be blocked by in-flight completion HTTP call");
        update_res.unwrap();

        release_dial.notify_one();
        let result = call_fut.await.unwrap();
        assert_eq!(result.completions.len(), 1, "{result:?}");
        server_task.await.unwrap();
    }

    #[actix_web::test]
    async fn profile_switch_during_queue_fails_closed_with_zero_upstream_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let server = actix_web::rt::spawn(async move {
            while listener.accept().await.is_ok() {
                hits_clone.fetch_add(1, Ordering::SeqCst);
            }
        });
        let db = provider_db().await;
        model_provider::save(
            &db,
            model_provider::ModelProviderConfig {
                wire_protocol: Some(
                    desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
                ),
                base_url: Some(url.clone()),
                model: Some("before-switch".into()),
                api_key: Some("sk-before".into()),
                max_context_tokens: Some(131_072),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let before = model_provider::load(&db).await.unwrap();
        let seam = SignalModelSeam::from_config(&before)
            .unwrap()
            .with_context_db(db.clone());
        // Simulate another request switching the active profile while this completion was queued.
        use crate::config::ConfigConnection;
        db.config_context()
            .update::<_, sea_orm::DbErr, _>(|cfg| {
                cfg.ai_gateway.model = Some("after-switch".into());
                cfg.ai_gateway.connection_revision += 1;
                Ok(Some(()))
            })
            .await
            .unwrap();
        let req = build_completion_model_request(&complete_ask("git ", ""), 256);
        let err = seam.call(req, &mut NullTurnSink).await.unwrap_err();
        assert!(!err.message.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        server.abort();
    }
}
