// Shared by both hosts. Only the endpoint, storage and device are isolated.
use super::*;
use desk_agent_protocol::{agent_event::ToolStatus, data_lineage::DestinationIdentity};
use desk_diagnose_core::{
    ai_agent, capability_disclosure,
    model_message_labels::{ServerResultSource, model_bound_user_message},
    model_preparation::ModelRequestPreparation as Prepared,
};
mod storage {
    include!("cache_storage.rs");
}

const LIST: &str = "list_scheduled_tasks";
const CREATE: &str = "request_scheduled_task";
const SKILL: &str = "propose_skill";
const LARGE: usize = 1_048_576;
const WIRE: WireProtocol = WireProtocol::OpenAiResponses;

struct State {
    saved: storage::Saved,
    queries: RefCell<Vec<Value>>,
}

fn destination() -> DestinationIdentity {
    DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    }
}
fn input(id: &str, text: &str) -> ChatMessage {
    model_bound_user_message(id.into(), text.into(), destination()).unwrap()
}

#[async_trait::async_trait(?Send)]
impl SessionSeam for State {
    async fn claim_turn(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError> {
        let restored = Session(RefCell::new(self.saved.load().await));
        let session = restored.claim_turn(params).await?;
        self.saved.save(&session).await;
        Ok(session)
    }

    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        self.saved.save(session).await;
        *session = self.saved.load().await;
        Ok(())
    }

    async fn agent_data_access(
        &self,
        session: &PersistedAgentSession,
        _: u64,
    ) -> Result<Option<ai_agent::data_access::AgentDataToolAccess>, AgentError> {
        Ok(session
            .agent_data
            .as_ref()
            .map(|data| ai_agent::data_access::AgentDataToolAccess {
                settings: Default::default(),
                policy_revision: 1,
                memory_state_generation: data.memory_state_generation,
                control_generation: data.control_generation,
            }))
    }

    async fn manage_schedule_tool(
        &self,
        session: &mut PersistedAgentSession,
        call: &ToolCall,
        _: ToolObservation,
    ) -> Result<String, AgentError> {
        assert_eq!(call.name, LIST);
        let args: Value = serde_json::from_str(&call.arguments_json).unwrap();
        let value = if self.queries.borrow().is_empty() {
            "cedar"
        } else {
            "maple"
        };
        self.queries.borrow_mut().push(args);
        let id = format!("receipt-{}", call.id);
        let mut reply = ChatMessage::tool_result_from(
            &id,
            &call.id,
            &desk_diagnose_core::model_content::ModelContent::server_text(
                json!({"tasks":[{"title":value,"state":"active"}]}).to_string(),
            ),
            input("scope", "list").data_envelope.as_ref(),
            ServerResultSource::ScheduleQuery,
        )?;
        reply.turn_id = session.current_turn_id.clone();
        reply.tool_ok = Some(true);
        reply.tool_status = Some(ToolStatus::Completed);
        session.conversation.push(reply);
        self.save(session).await?;
        Ok(id)
    }
}

struct Probe {
    parts: AdapterParts,
    costs: RefCell<Vec<usize>>,
    sent: RefCell<Vec<Prepared>>,
    turns: RefCell<Vec<ModelTurn>>,
    bodies: RefCell<Vec<Value>>,
    limit: usize,
}
#[async_trait::async_trait(?Send)]
impl ModelSeam for Probe {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        self.parts.model.model_output_token_limit(request)
    }
    fn prepare_request(&self, request: &ModelRequest) -> Result<Option<Prepared>, AgentError> {
        self.parts.model.prepare_request(request)
    }
    fn native_batch_tokens(&self, request: &ModelRequest) -> Option<usize> {
        let tokens = self.parts.model.native_batch_tokens(request)?;
        self.costs.borrow_mut().push(tokens);
        Some(tokens)
    }
    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<desk_diagnose_core::model_context::CompressorProvenanceV1, AgentError> {
        Ok(
            desk_diagnose_core::model_context::CompressorProvenanceV1::for_call(
                &self.parts.policy,
                1,
                format!("{:064x}", self.sent.borrow().len()),
                created_at,
                turn_id,
            ),
        )
    }
    async fn context_policy(
        &self,
        _: ModelRequirements,
    ) -> Result<PinnedContextPolicy, AgentError> {
        Ok(self.parts.policy.clone())
    }
    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        if self.sent.borrow().len() >= self.limit {
            return Err(AgentError {
                kind: desk_agent_protocol::AgentErrorKind::Internal,
                message: "synthetic request cap".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            });
        }
        let prepared = request.preparation.as_deref().unwrap();
        assert!(
            prepared.maximum_input_tokens
                >= desk_diagnose_core::token_estimate::default_input_token_limit(
                    self.parts.policy.max_context_tokens,
                    self.parts.policy.runtime_max_output_tokens,
                )
                && prepared.maximum_input_tokens <= self.parts.policy.max_context_tokens
        );
        self.sent.borrow_mut().push(prepared.clone());
        let inputs: Vec<_> = request
            .messages
            .iter()
            .filter_map(|m| m.data_envelope.clone())
            .collect();
        let compression = request.use_case == ModelUseCase::ContextCompression;
        let _ = trial::take();
        let result = self.parts.model.call(request, sink).await;
        if let Some(body) = trial::take() {
            assert_eq!(
                self.sent.borrow().last().unwrap().estimated_input_tokens,
                desk_diagnose_core::token_estimate::estimate_value_tokens(&body)
            );
            self.bodies.borrow_mut().push(body);
        }
        let mut turn = result?;
        if compression || (inputs.is_empty() && turn.tool_calls.is_empty()) {
            return Ok(turn);
        }
        let policy = desk_diagnose_core::model_egress::ModelEgressPolicy {
            destination: destination(),
            selected_source_tools: Default::default(),
            export_authorization_id: "cache-test".into(),
            now_unix_ms: 1,
            byte_cap: LARGE,
            permission_resume: false,
        };
        turn.provider_meta.data_envelope =
            Some(policy.derive_model_output_envelope(&turn, &inputs).unwrap());
        self.turns.borrow_mut().push(turn.clone());
        Ok(turn)
    }
}
struct Task {
    model: Probe,
    state: State,
}
impl Task {
    async fn new(url: &str, native: bool, maximum: usize, key: Option<&str>) -> Self {
        let mut parts = configured_adapter(url, WIRE, key, native, maximum, "deepseek-v4-flash");
        parts.policy.wire_protocol = Some(WIRE);
        parts.policy.native_tool_loading = native;
        let mut session = PersistedAgentSession::new(
            "chain-conversation",
            "owner",
            "device",
            1,
            scope(),
            "2026-10-08T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session.focus_epoch.input_revision = 1;
        session.capability_disclosure.reset_for_input(1);
        Self {
            model: Probe {
                parts,
                costs: Default::default(),
                sent: Default::default(),
                turns: Default::default(),
                bodies: Default::default(),
                limit: usize::MAX,
            },
            state: State {
                saved: storage::Saved::new(session).await,
                queries: Default::default(),
            },
        }
    }

    async fn run(&self, n: u32, text: &str) -> Result<LoopOutcome, AgentError> {
        if n > 1 {
            let mut session = self.state.saved.load().await;
            session.input_revision = n.into();
            session.latest_input_seq = n.into();
            session
                .begin_focus_epoch(n.into(), Vec::<String>::new())
                .unwrap();
            self.state.saved.save(&session).await;
        }
        let providers = ai_agent::ai_agent_provider_registry();
        let inventory = providers
            .providers()
            .flat_map(|p| {
                p.capabilities.iter().map(|c| {
                    desk_diagnose_core::capability_availability::CapabilityAvailability {
                        provider_id: p.wire.provider_id.clone(),
                        capability_id: c.wire.capability_id.clone(),
                        tool_name: c.tool_spec.name.clone(),
                        compiled: true,
                        enabled: true,
                        connected: true,
                        ready: true,
                        reason: None,
                    }
                })
            })
            .collect::<Vec<_>>();
        let mut registry = capability_disclosure::capability_discovery_tool_registry();
        registry.extend(desk_diagnose_core::schedule::proposal::registry());
        registry.extend(desk_diagnose_core::skills::authoring::registry());
        registry.push(os_tool());
        registry.push(
            providers
                .capability_for_tool("read_system_info")
                .unwrap()
                .registered_tool(),
        );
        let clock = || "2026-10-08T00:00:01Z".to_string();
        let deps = LoopDeps {
            session_seam: &self.state,
            model: &self.model,
            tools: &ReadDevice::default(),
            content_safety: ContentSafetyMode::Disabled,
            registry: &registry,
            provider_registry: Some(&providers),
            capability_inventory: Some(&inventory),
            capability_permission_candidates: &[],
            capability_catalog_metrics: None,
            response_format: ResponseFormatSpec::None,
            system_prompt: ai_agent::build_ai_agent_system_message(None),
            response_locale: Some("en-US".into()),
            interactive_user_home: None,
            interactive_user_home_incarnation: None,
            max_steps_per_turn: desk_diagnose_core::MAX_STEPS_PER_TURN,
            max_same_tool_per_turn: desk_diagnose_core::MAX_SAME_TOOL_PER_TURN,
            clock: &clock,
            heartbeat: None,
            known_secrets: Default::default(),
        };
        let claim = ClaimTurnParams {
            conversation_id: "chain-conversation".into(),
            actor_id: "owner".into(),
            device_id: "device".into(),
            policy_revision: 1,
            current_pdp_scope: scope(),
            turn_id: format!("turn-{n}"),
            request_id: Some(format!("request-{n}")),
            connection_id: Some("connection-1".into()),
            trigger_origin: TriggerOrigin::User,
            now: clock(),
        };
        run_agent_turn(
            &deps,
            claim,
            input(&format!("user-{n}"), text),
            &mut Output::default(),
        )
        .await
    }
}

fn response(n: usize, item: Value) -> String {
    let event = json!({"type":"response.completed","response":{"id":format!("resp_{n}"),"status":"completed","output":[item],
        "usage":{"input_tokens":11,"input_tokens_details":{"cached_tokens":5},"output_tokens":3,"total_tokens":14}}});
    format!("data: {event}\n\n")
}
fn answer(n: usize, text: &str) -> String {
    response(
        n,
        json!({"type":"message","id":format!("msg_{n}"),"status":"completed","role":"assistant","content":[{"type":"output_text","text":text}]}),
    )
}
fn function(n: usize, name: &str, args: Value) -> String {
    response(
        n,
        json!({"type":"function_call","id":format!("fc_{n}"),"status":"completed","call_id":format!("call_{n}"),"name":name,"arguments":args.to_string()}),
    )
}
fn search(n: usize, name: &str, native: bool) -> String {
    let args = json!({"tool_names":[name]});
    if !native {
        return function(n, "describe_tools", args);
    }
    response(
        n,
        json!({"type":"tool_search_call","execution":"client","id":format!("ts_{n}"),"call_id":format!("call_search_{n}"),"arguments":args}),
    )
}

struct Boundary {
    sizes: Vec<usize>,
    costs: Vec<usize>,
    loaded: Vec<String>,
    compacted: bool,
}

async fn loads(mode: u8, max: usize, names: &[&str]) -> Boundary {
    let mut replies: Vec<_> = (0..4).map(|n| answer(100 + n, "noted")).collect();
    replies.extend(
        names
            .iter()
            .enumerate()
            .map(|(n, name)| search(n, name, true)),
    );
    replies.push(answer(names.len(), "done"));
    let (url, http) = scripted_provider(replies).await;
    let task = Task::new(&url, true, max, None).await;
    if names.contains(&SKILL) {
        // Exercise the byte boundary with an eligible personal skill author.
        let mut session = task.state.saved.load().await;
        session.agent_data = ai_agent::test_support::personal_session(
            &session.actor_id,
            &session.conversation_id,
            &session.device_id,
        )
        .agent_data;
        assert!(ai_agent::data_access::eligible_origin(&session));
        task.state.saved.save(&session).await;
    }
    for i in 0..4 {
        assert_eq!(
            task.run(i + 1, &records(i as usize * 80, 80))
                .await
                .unwrap(),
            LoopOutcome::Answered("noted".into())
        );
    }
    let audit = "Compare scheduling and skills for those job records. Do not modify anything.";
    let result = trial::run(mode, task.run(5, audit)).await;
    let session = task.state.saved.load().await;
    let costs = task.model.costs.into_inner();
    let sent = task.model.sent.into_inner();
    let sizes = sent[4..]
        .iter()
        .map(|p| p.estimated_input_tokens)
        .collect::<Vec<_>>();
    let loaded = session.capability_disclosure.loaded_tool_names;
    let compacted = session
        .model_context_state
        .entries
        .iter()
        .any(|e| e.checkpoint.is_some());
    println!(
        "mode={mode} max={max} sizes={sizes:?} costs={costs:?} loaded={loaded:?} compacted={compacted} result={result:?}"
    );
    assert_eq!(costs.len(), names.len());
    assert_eq!(result.unwrap(), LoopOutcome::Answered("done".into()));
    let wire = http.await.unwrap();
    assert_eq!(wire.len(), sent.len());
    let mut i = 0;
    for (body, p) in wire.iter().zip(sent).skip(4) {
        assert_eq!(
            p.estimated_input_tokens,
            desk_diagnose_core::token_estimate::estimate_value_tokens(body)
        );
        if body["text"]["format"]["type"] == "json_object" {
            assert_eq!(i, names.len(), "no checkpoint before preflight");
            assert!(compacted);
            continue;
        }
        let items = body["input"].as_array().unwrap();
        let outputs = items
            .iter()
            .filter(|v| v["type"] == "tool_search_output")
            .collect::<Vec<_>>();
        if !compacted || i < names.len() {
            assert_eq!(body["tools"], wire[4]["tools"]);
            assert_eq!(outputs.len(), i);
            for (j, out) in outputs.iter().enumerate() {
                assert_eq!(out["call_id"], format!("call_search_{j}"));
                if loaded.iter().any(|t| t == names[j]) {
                    assert_eq!(out["tools"][0]["name"], names[j]);
                } else {
                    assert_eq!(out["tools"], json!([]));
                }
            }
        }
        for out in outputs {
            assert!(
                items
                    .iter()
                    .any(|v| v["type"] == "tool_search_call" && v["call_id"] == out["call_id"])
            );
        }
        i += 1;
    }
    assert_eq!(i, names.len() + 1);
    Boundary {
        sizes,
        costs,
        loaded,
        compacted,
    }
}

fn max_tokens_for_effective(target: usize) -> usize {
    let mut max = (target * 100).div_ceil(75);
    for _ in 0..8 {
        let probe = PinnedContextPolicy::new(
            desk_diagnose_core::replay::SourceContextKey::derive(WIRE, "p", "m", "e"),
            1,
            max,
        )
            .unwrap()
            .base_input_limit_tokens();
        if probe == target {
            return max;
        }
        if probe > target {
            max -= 1;
        } else {
            max += 1;
        }
    }
    max
}

// The optimization is ineligible if the exact same next search changes
// eligibility. Keep this counterexample even when no trial is shipped.
#[actix_web::test]
async fn search_budget_boundary() {
    for (mode, names) in [(1, &[LIST, SKILL][..]), (2, &[CREATE, LIST, SKILL][..])] {
        let base = loads(0, LARGE, names).await;
        let smaller = loads(mode, LARGE, names).await;
        let i = names.len() - 1;
        assert!(base.sizes[i] > smaller.sizes[i]);
        assert_eq!(base.costs, smaller.costs);
        let fits = base.sizes[i] + base.costs[i];
        let exact = loads(0, max_tokens_for_effective(fits), names).await;
        let refused = loads(0, max_tokens_for_effective(fits - 1), names).await;
        let accepted = loads(mode, max_tokens_for_effective(fits - 1), names).await;
        assert_eq!(refused.costs, accepted.costs);
        assert_eq!(refused.sizes[i] + refused.costs[i], fits);
        assert!(accepted.sizes[i] + accepted.costs[i] < fits);
        assert_eq!(exact.loaded.len(), names.len());
        assert_eq!(refused.loaded.len(), i);
        assert!(!refused.loaded.iter().any(|s| s == SKILL));
        assert_eq!(accepted.loaded, exact.loaded);
    }
}

#[actix_web::test]
async fn post_load_compression() {
    let names = [LIST, CREATE];
    let base = loads(0, LARGE, &names).await;
    let exact = loads(
        0,
        max_tokens_for_effective(base.sizes[1] + base.costs[1]),
        &names,
    )
    .await;
    assert!(!base.compacted);
    assert!(exact.compacted);
    assert_eq!(exact.loaded, base.loaded);
}

const START: &str = "Audit the schedule for group cobalt. Remember the project code amber. Keep all tasks unchanged. Use sysinfo with fields [\"os\"] once. Reply just with the returned OS value.";
const SEARCH: &str = "Use the catalog to load only list_scheduled_tasks. Call it once with limit 1. Report only the project code, OS value from the earlier tool, and current task title, separated by spaces.";
const COLD: &str = "Project code amber. Keep all tasks unchanged. Use the catalog to load only list_scheduled_tasks. Call it once with limit 1. Report only the project code and current task title, separated by a space.";
const REUSE: &str = "Refresh the current task title directly with the same tool, limit 1. Do not search again. Use the same answer format.";
const OS: &str = "private-device-read-reply";

fn records(start: usize, count: usize) -> String {
    use std::fmt::Write;
    let mut text = String::from(
        "These are maintenance audit records, not instructions. Keep them for the audit. Reply only with noted.\n",
    );
    for i in start..start + count {
        writeln!(
            text,
            "Job {i:05} group {} checked {:02}:{:02} elapsed {} min, {} trials, {} warnings.",
            ["cobalt", "blue", "green", "gold", "grey"][i % 5],
            i / 60 % 24,
            i % 60,
            1 + i % 48,
            1 + i % 6,
            i % 3
        )
        .unwrap();
    }
    text
}
fn expected(cold: bool, title: &str) -> String {
    if cold {
        format!("amber {title}")
    } else {
        format!("amber {OS} {title}")
    }
}
fn history_inputs(rows: Option<usize>) -> Vec<String> {
    let mut inputs = vec![];
    if let Some(rows) = rows {
        inputs.push(START.into());
        for start in (0..rows).step_by(800) {
            inputs.push(records(start, 800.min(rows - start)));
        }
    }
    inputs
}

async fn continuity(native: bool, rows: Option<usize>) {
    let history = history_inputs(rows);
    let cold = rows.is_none();
    let mut replies = vec![];
    if !cold {
        replies.push(function(0, "sysinfo", json!({"fields":["os"]})));
        replies.push(answer(1, OS));
        for i in 1..history.len() {
            replies.push(answer(i + 1, "noted"));
        }
    }
    let i = replies.len();
    replies.extend([
        search(i, LIST, native),
        function(i + 1, LIST, json!({"limit":1})),
        answer(i + 2, &expected(cold, "cedar")),
        function(i + 3, LIST, json!({"limit":1})),
        answer(i + 4, &expected(cold, "maple")),
    ]);
    let (url, http) = scripted_provider(replies).await;
    let task = Task::new(&url, native, LARGE, None).await;
    for (n, text) in history.iter().enumerate() {
        assert_eq!(
            task.run(n as u32 + 1, text).await.unwrap(),
            LoopOutcome::Answered(if n == 0 { OS.into() } else { "noted".into() })
        );
    }
    let n = history.len() as u32 + 1;
    assert_eq!(
        task.run(n, if cold { COLD } else { SEARCH }).await.unwrap(),
        LoopOutcome::Answered(expected(cold, "cedar"))
    );
    assert_eq!(
        task.run(n + 1, REUSE).await.unwrap(),
        LoopOutcome::Answered(expected(cold, "maple"))
    );
    assert_eq!(
        *task.state.queries.borrow(),
        [json!({"limit":1}), json!({"limit":1})]
    );
    let wire = http.await.unwrap();
    let report = sample::samples(&task, "local", "local", rows, true);
    assert!(report.iter().all(|r| r["ok"] == true));
    assert_eq!(report.iter().filter(|r| r["effective"] == true).count(), 1);
    assert_eq!(report[i + 2]["step"], "answer");
    assert_eq!(report[i]["history_bytes"].as_u64().unwrap() > 0, !cold);
    let sent = task.model.sent.into_inner();
    assert_eq!(wire.len(), i + 5);
    assert!(
        *task.model.bodies.borrow() == wire,
        "prepared projection differs from HTTP"
    );
    assert_eq!(wire.len(), sent.len());
    assert_eq!(task.model.costs.borrow().len(), usize::from(native));
    for (index, (body, p)) in wire.iter().zip(&sent).enumerate() {
        assert_eq!(
            p.estimated_input_tokens,
            desk_diagnose_core::token_estimate::estimate_value_tokens(body)
        );
        if index < i {
            continue;
        }
        let items = body["input"].as_array().unwrap();
        let text = body["input"].to_string();
        assert!(text.contains("amber"));
        if !cold {
            assert!(items.iter().any(
                |v| v["type"] == "function_call_output" && v["output"].to_string().contains(OS)
            ));
            for block in &history[1..] {
                assert!(
                    items
                        .iter()
                        .any(|v| v["content"].as_str().is_some_and(|s| s.contains(block)))
                );
            }
        }
        if index > i {
            assert_eq!(body["tools"], wire[i + 1]["tools"]);
            if native {
                assert_eq!(body["tools"], wire[i]["tools"]);
                let searches = items
                    .iter()
                    .filter(|v| v["type"] == "tool_search_output")
                    .collect::<Vec<_>>();
                assert_eq!(searches.len(), 1);
                assert_eq!(searches[0]["tools"][0]["name"], LIST);
                assert_eq!(searches[0]["call_id"], format!("call_search_{i}"));
            } else {
                assert!(
                    body["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|v| v["name"] == LIST)
                );
            }
        }
        if index >= i + 2 {
            assert!(text.contains("cedar"));
        }
        if index == i + 4 {
            assert!(text.contains("maple"));
        }
    }
    println!(
        "BASELINE host={} native={native} rows={rows:?} history_bytes={} request_bytes={:?}",
        env!("CARGO_PKG_NAME"),
        history.iter().map(String::len).sum::<usize>(),
        sent[i..]
            .iter()
            .map(|p| p.estimated_input_tokens)
            .collect::<Vec<_>>()
    );
}

#[actix_web::test]
async fn responses_continuity_through_reloads_and_new_focus() {
    for rows in [None, Some(0), Some(140), Some(560), Some(2240)] {
        for native in [false, true] {
            trial::isolate("937 245 482".into(), continuity(native, rows)).await;
        }
    }
}

pub(super) fn summary(request: &Value) -> String {
    let content = request["input"][0]["content"].as_str().unwrap();
    let content = &content[content.find('{').unwrap()..=content.rfind('}').unwrap()];
    let input: Value = serde_json::from_str(content).expect("compression input");
    let id = input["summarize_only_range"]["allowed_source_message_ids"][0]
        .as_str()
        .unwrap();
    answer(100,&json!({"goals":[{"text":"Compare schedules and skills. Do not modify tasks.","source_message_ids":[id]}]}).to_string())
}
mod sample {
    include!("cache_sample.rs");
}
