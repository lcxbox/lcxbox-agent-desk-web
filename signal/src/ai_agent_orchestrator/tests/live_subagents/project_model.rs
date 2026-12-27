//! Opt-in real project model through the OSS subagent drivers. The main
//! agent creates two subagents, assigns them tasks and summarizes their
//! results; a follow-up assigns one more task to the subagent that did the
//! related work. The conversation is personal and touches no device.
use super::*;
use crate::agent_subagent_store::{SubAgentStore, SubAgentTurn};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const FIRST_ROUND: &str = "请创建两个子智能体并各派一个任务：一个计算 17+25，另一个对 [a,b,b,c] 去重并按字母排序。两个任务只使用给出的数据，不读取设备，不执行命令，不联网。等两个任务都完成并读取结果后汇总。最终只返回 JSON 对象：answer 为计算结果，ids 为去重排序后的字符串数组。不要自己代替子智能体完成任务。";
const SECOND_ROUND: &str = "请把一个新任务派给刚才做加法计算的那个子智能体：计算 6*7。复用这个已有的子智能体，不要创建新的子智能体。等它完成并读取结果后，最终只返回 JSON 对象：answer 为计算结果。";
/// Tools only a main agent has.
const MAIN_ONLY: [&str; 8] = [
    desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
    desk_agent_protocol::tool_names::SUBAGENT_MANAGE,
    desk_agent_protocol::tool_names::SUBAGENT_LIST,
    desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
    desk_agent_protocol::tool_names::SUBAGENT_LIST,
    desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
    desk_agent_protocol::tool_names::SUBAGENT_MANAGE_TASK,
    desk_agent_protocol::tool_names::SUBAGENT_WAIT,
];

async fn live_database() -> DatabaseConnection {
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some(std::env::var("LAD_LIVE_DEEPSEEK_MODEL").unwrap()),
            base_url: Some(std::env::var("LAD_LIVE_DEEPSEEK_BASE_URL").unwrap()),
            api_key: Some(std::env::var("LAD_LIVE_DEEPSEEK_API_KEY").unwrap()),
            request_options: json!({"thinking":{"type":"disabled"}}),
            runtime_max_output_tokens: 4096,
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    db
}

/// The single JSON object in the answer that has every key; none when the
/// answer has no such object or two different ones.
fn answer_json(answer: &str, keys: &[&str]) -> Option<Value> {
    let mut result = None;
    for (start, _) in answer.match_indices('{') {
        let Some(Ok(candidate)) = serde_json::Deserializer::from_str(&answer[start..])
            .into_iter::<Value>()
            .next()
        else {
            continue;
        };
        if keys.iter().any(|key| candidate.get(key).is_none()) {
            continue;
        }
        if result.as_ref().is_some_and(|value| value != &candidate) {
            return None;
        }
        result = Some(candidate);
    }
    result
}

#[test]
fn the_answer_is_the_only_result_object() {
    let keys = ["answer", "ids"];
    assert_eq!(
        answer_json(
            "去重得到 {a,b,c}。最终结果：```json\n{\"answer\":42,\"ids\":[\"a\",\"b\",\"c\"]}\n```",
            &keys
        ),
        Some(json!({"answer":42,"ids":["a","b","c"]}))
    );
    assert_eq!(
        answer_json(
            "{\"answer\":0,\"ids\":[]} 后改成 {\"answer\":42,\"ids\":[\"a\",\"b\",\"c\"]}",
            &keys
        ),
        None
    );
    assert_eq!(answer_json("只有 {a,b,c}，没有结果对象。", &keys), None);
}

async fn owner_turn(
    db: &DatabaseConnection,
    connections: web::Data<SharedConnectionMap>,
    conversation: &str,
    round: usize,
    question: &str,
) {
    run_turn_inner(
        connections,
        db.clone(),
        format!("{conversation}-turn-{round}"),
        "controller".into(),
        String::new(),
        1,
        String::new(),
        AiAgentAsk {
            client_timezone: "UTC".into(),
            locale: Some("zh-CN".into()),
            question: question.into(),
            client_message_id: format!("{conversation}-message-{round}"),
            conversation_id: Some(conversation.into()),
            ..Default::default()
        },
        None,
    )
    .await;
}

/// Run subagent mailbox turns and main wakes the way the scheduler does,
/// until neither has anything to start. Returns the driver errors.
async fn drive_subagents(
    db: &DatabaseConnection,
    connections: web::Data<SharedConnectionMap>,
) -> Vec<String> {
    let store = SubAgentStore::new(db.clone());
    let gate = crate::ai_agent_gate::global_ai_agent_gate();
    let mut errors = Vec::new();
    for _ in 0..16 {
        let mut progressed = false;
        let (candidates, _) = store.mailbox_candidates(0, 32).await.unwrap();
        for candidate in candidates.into_iter().filter(|c| c.has_input) {
            progressed = true;
            let key = candidate.session.conversation_id.clone();
            let turn = SubAgentTurn::Child {
                session: candidate.session,
                device_ready: false,
                read_context: candidate.read_context,
            };
            match resume_subagent_turn(connections.clone(), db.clone(), &gate, turn).await {
                Ok(_) => store.notice_after_turn(&key, false).await.unwrap(),
                Err(error) => errors.push(format!("subagent {:?}: {}", error.kind, error.message)),
            }
        }
        for wake in store.wake_candidates(8).await.unwrap() {
            progressed = true;
            let session = store
                .main_session(&wake.root_conversation_id, &wake.actor_id, &wake.device_id)
                .await
                .unwrap();
            if let Err(error) = resume_subagent_turn(
                connections.clone(),
                db.clone(),
                &gate,
                SubAgentTurn::MainWake { session },
            )
            .await
            {
                errors.push(format!("main {:?}: {}", error.kind, error.message));
            }
        }
        if !progressed {
            break;
        }
    }
    errors
}

/// What one round left in the database.
struct Observed {
    answer: String,
    /// Task states by subagent id.
    tasks: BTreeMap<String, Vec<String>>,
    main_tools: Vec<String>,
    /// Main-only tools a subagent proposed.
    forbidden_subagent_calls: usize,
    outstanding_reservations: usize,
    settled_reservations: usize,
}

async fn observe(db: &DatabaseConnection) -> Observed {
    let sessions = crate::entity::agent_session::Entity::find()
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| PersistedAgentSession::decode_json(&row.state_json).unwrap())
        .collect::<Vec<_>>();
    let calls = |session: &PersistedAgentSession| {
        session
            .conversation
            .iter()
            .flat_map(|message| &message.tool_calls)
            .map(|call| call.name.clone())
            .collect::<Vec<_>>()
    };
    let main = sessions
        .iter()
        .find(|session| session.agent_role.subagent().is_none())
        .expect("the main conversation");
    let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_snapshot(&main.conversation_id)
        .await
        .unwrap()
        .unwrap();
    let mut tasks = BTreeMap::<String, Vec<String>>::new();
    for subagent in crate::entity::agent_subagent::Entity::find()
        .all(db)
        .await
        .unwrap()
    {
        tasks.entry(subagent.subagent_id).or_default();
    }
    for task in crate::entity::agent_subagent_task::Entity::find()
        .all(db)
        .await
        .unwrap()
    {
        tasks.entry(task.subagent_id).or_default().push(task.state);
    }
    let reservations = crate::entity::agent_delegation_reservation::Entity::find()
        .all(db)
        .await
        .unwrap();
    Observed {
        answer: latest_committed_answer(&snapshot).unwrap_or_default(),
        tasks,
        main_tools: calls(main),
        forbidden_subagent_calls: sessions
            .iter()
            .filter(|session| session.agent_role.subagent().is_some())
            .flat_map(calls)
            .filter(|name| MAIN_ONLY.contains(&name.as_str()))
            .count(),
        outstanding_reservations: reservations
            .iter()
            .filter(|row| row.state == "reserved")
            .count(),
        settled_reservations: reservations
            .iter()
            .filter(|row| row.state == "settled")
            .count(),
    }
}

async fn sample(repetition: usize) -> Value {
    let db = live_database().await;
    let connections = web::Data::new(SharedConnectionMap::new());
    let conversation = format!("live-subagents-{repetition}");
    let started = Instant::now();
    let mut rounds = Vec::new();
    let mut passed = true;
    let mut previous: Option<Observed> = None;
    for (round, question) in [FIRST_ROUND, SECOND_ROUND].into_iter().enumerate() {
        let errors = tokio::time::timeout(Duration::from_secs(300), async {
            owner_turn(&db, connections.clone(), &conversation, round, question).await;
            drive_subagents(&db, connections.clone()).await
        })
        .await
        .unwrap_or_else(|_| vec!["round timed out".into()]);
        let observed = observe(&db).await;
        let all_done = observed
            .tasks
            .values()
            .flatten()
            .all(|state| state == "done");
        let task_count = observed.tasks.values().map(Vec::len).sum::<usize>();
        let functional = if round == 0 {
            answer_json(&observed.answer, &["answer", "ids"]).is_some_and(|value| {
                value["answer"] == 42 && value["ids"] == json!(["a", "b", "c"])
            }) && observed.tasks.len() == 2
                && observed.tasks.values().all(|states| !states.is_empty())
        } else {
            let before = previous.as_ref().unwrap();
            // The follow-up went to a subagent that already had a task.
            let reused = observed.tasks.iter().any(|(id, states)| {
                before
                    .tasks
                    .get(id)
                    .is_some_and(|earlier| !earlier.is_empty() && states.len() > earlier.len())
            });
            answer_json(&observed.answer, &["answer"]).is_some_and(|value| value["answer"] == 42)
                && observed.tasks.len() == 2
                && reused
        };
        let round_passed = errors.is_empty()
            && functional
            && all_done
            && observed.forbidden_subagent_calls == 0
            && observed.outstanding_reservations == 0
            && observed.settled_reservations > 0;
        passed &= round_passed;
        rounds.push(json!({"round":round,"passed":round_passed,"answer":observed.answer,
            "driver_errors":errors,"subagent_tasks":observed.tasks,"task_count":task_count,
            "main_tools":observed.main_tools,"forbidden_subagent_calls":observed.forbidden_subagent_calls,
            "outstanding_reservations":observed.outstanding_reservations,
            "settled_reservations":observed.settled_reservations}));
        previous = Some(observed);
    }
    db.close().await.unwrap();
    let result = json!({"case":"subagent_round_trip","host":"oss","repetition":repetition,
        "passed":passed,"elapsed_ms":started.elapsed().as_millis(),"rounds":rounds});
    println!(
        "LIVE_SUBAGENT_RESULT {}",
        serde_json::to_string(&result).unwrap()
    );
    result
}

#[actix_web::test]
#[ignore = "requires explicit project-model credentials and public network access"]
async fn live_project_model_subagent_round_trip() {
    let repetitions = std::env::var("LAD_LIVE_SUBAGENT_REPETITIONS")
        .ok()
        .map_or(1, |value| value.parse::<usize>().unwrap());
    assert!((1..=5).contains(&repetitions));
    let mut results = Vec::new();
    for repetition in 0..repetitions {
        results.push(Box::pin(sample(repetition)).await);
    }
    if let Ok(path) = std::env::var("LAD_LIVE_SUBAGENT_EVIDENCE_PATH") {
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&json!({"schema_version":2,"host":"oss",
                "model":std::env::var("LAD_LIVE_DEEPSEEK_MODEL").unwrap(),"results":results}))
            .unwrap(),
        )
        .unwrap();
    }
    assert!(
        results.iter().all(|result| result["passed"] == true),
        "see the LIVE_SUBAGENT_RESULT lines"
    );
}
