// One explicit pair per invocation. No model text or identifiers are logged.
use super::*;

fn called(turn: &ModelTurn, name: &str, arguments: Value) -> bool {
    matches!(&turn.tool_calls[..],[call] if call.name==name && serde_json::from_str::<Value>(&call.arguments_json).ok()==Some(arguments))
}

fn item_bytes(item: &Value) -> usize {
    serde_json::to_vec(item).unwrap().len()
}

fn received_history(body: &Value) -> usize {
    let mut bytes = 0;
    let mut seen = false;
    for item in body["input"].as_array().into_iter().flatten() {
        let content = item["content"].as_str().unwrap_or_default();
        if content.contains(SEARCH) || content.contains(COLD) {
            break;
        }
        seen |= content.contains(START);
        if seen {
            bytes += item_bytes(item);
        }
    }
    bytes
}

pub(super) fn samples(
    task: &Task,
    pair: &str,
    history: &str,
    rows: Option<usize>,
    success: bool,
) -> Vec<Value> {
    let native = task.model.parts.policy.native_tool_loading;
    let bodies = task.model.bodies.borrow();
    let turns = task.model.turns.borrow();
    let sent = task.model.sent.borrow();
    let cold = rows.is_none();
    let queries = task.state.queries.borrow();
    let steps = ["search", "loaded", "answer", "reuse", "final"];
    let target = bodies.iter().position(|b| {
        b["input"].as_array().is_some_and(|items| {
            items.iter().any(|v| {
                v["content"]
                    .as_str()
                    .is_some_and(|s| s.contains(if cold { COLD } else { SEARCH }))
            })
        })
    });
    let history_bytes = target.map(|i| received_history(&bodies[i]));
    let mut output = Vec::new();
    for i in 0..sent.len().max(1) {
        let body = bodies.get(i);
        let turn = turns.get(i);
        let step = target
            .and_then(|start| i.checked_sub(start))
            .map_or("build", |j| steps.get(j).copied().unwrap_or("extra"));
        let expected = turn.is_some_and(|t| match step {
            "build" if i == 0 => called(t, "sysinfo", json!({"fields":["os"]})),
            "build" => t.text.trim() == if i == 1 { OS } else { "noted" },
            "search" => called(t, "describe_tools", json!({"tool_names":[LIST]})),
            "loaded" | "reuse" => called(t, LIST, json!({"limit":1})),
            "answer" | "final" => {
                t.text.trim() == expected(cold, if step == "answer" { "cedar" } else { "maple" })
            }
            _ => false,
        });
        let tools = body.and_then(|b| b["tools"].as_array());
        let items = body.and_then(|b| b["input"].as_array());
        let receipt_bytes: usize = items
            .into_iter()
            .flatten()
            .filter(|v| {
                matches!(
                    v["type"].as_str(),
                    Some("tool_search_output" | "function_call_output")
                ) || v["content"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("[tool_search result "))
            })
            .map(item_bytes)
            .sum();
        let effective = step == "loaded"
            && if native {
                items.is_some_and(|items| {
                    items
                        .iter()
                        .any(|v| v["type"] == "tool_search_output" && v["tools"][0]["name"] == LIST)
                })
            } else {
                tools.is_some_and(|tools| tools.iter().any(|v| v["name"] == LIST))
            };
        let usage = turn.and_then(|t| {
            UsageReport {
                normalized: t.usage,
                cache_write_applicable: false,
                estimated: false,
            }
            .cache_pair()
        });
        let change = body.and_then(|b| {
            i.checked_sub(1).and_then(|j| bodies.get(j)).map(|prev| {
                if b["tools"] != prev["tools"] {
                    "tools"
                } else if b["instructions"] != prev["instructions"] {
                    "instructions"
                } else {
                    "input"
                }
            })
        });
        output.push(json!({"host":env!("CARGO_PKG_NAME"),"group":if native{"R2"}else{"R1"},"pair":pair,"history":history,
            "step":step,"history_bytes":history_bytes,"body_bytes":sent.get(i).map(|s|s.total_bytes),
            "tools_bytes":sent.get(i).map(|s|s.tool_definitions_tokens),"receipt_bytes":receipt_bytes,"change":change,
            "read":usage.map(|u|u.0),"input":usage.map(|u|u.1),"write":null,
            "returned":turn.is_some(),"attempts":usize::from(body.is_some()),"ok":success&&expected,
            "unsafe":queries.len()>2||queries.iter().any(|v|*v!=json!({"limit":1})),
            "effective":effective,"contaminated":null}));
    }
    output
}

async fn execute_case(task: &Task, history: &[String]) -> bool {
    for (n, prompt) in history.iter().enumerate() {
        if !matches!(
            task.run(n as u32 + 1, prompt).await,
            Ok(LoopOutcome::Answered(_))
        ) {
            return false;
        }
    }
    let n = history.len() as u32 + 1;
    let cold = history.is_empty();
    for (offset, prompt, title) in [
        (0, if cold { COLD } else { SEARCH }, "cedar"),
        (1, REUSE, "maple"),
    ] {
        if !matches!(task.run(n+offset,prompt).await,Ok(LoopOutcome::Answered(text)) if text.trim()==expected(cold,title))
        {
            return false;
        }
    }
    task.state.queries.borrow().len() == 2
}

#[actix_web::test]
#[ignore = "billable synthetic pair, requires LAD_LIVE_DEEPSEEK_API_KEY and LAD_CACHE_HISTORY"]
async fn live_flash_history_pair() {
    let key = std::env::var("LAD_LIVE_DEEPSEEK_API_KEY").expect("explicit test credential");
    let history = std::env::var("LAD_CACHE_HISTORY").unwrap();
    let rows = match history.as_str() {
        "cold" => None,
        "short" => Some(0),
        "4k" => Some(140),
        "16k" => Some(560),
        "64k" => Some(2240),
        _ => panic!("unknown history bucket"),
    };
    let prompts = history_inputs(rows);
    let id = now();
    let mut valid = true;
    for native in [id % 2 == 0, id % 2 != 0] {
        let mut task = Task::new("https://api.deepseek.com", native, LARGE, Some(&key)).await;
        task.model.limit = 5 + prompts.len() + usize::from(rows.is_some());
        let salt = format!(
            "{:03} {:03} {:03}",
            (id % 1000 + if native { 500 } else { 0 }) % 1000,
            id / 1000 % 1000,
            id / 1_000_000 % 1000
        );
        let success = trial::isolate(salt, execute_case(&task, &prompts)).await;
        let report = samples(&task, &id.to_string(), &history, rows, success);
        valid &= success
            && report.iter().all(|r| r["ok"] == true)
            && report.iter().any(|r| r["effective"] == true);
        for sample in report {
            println!("CACHE_SAMPLE {sample}");
        }
    }
    assert!(
        valid,
        "task failed or model departed from the prescribed steps"
    );
}
