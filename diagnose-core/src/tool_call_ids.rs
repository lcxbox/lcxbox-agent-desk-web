//! Session-unique tool-call ids.
//!
//! Every tool call in a session's conversation has its own id: results,
//! start receipts, recovery placeholders, host work rows and the owner UI all
//! key on it. Providers may repeat an id, within one response or across
//! turns, so the host rewrites a repeated id once, when the response enters
//! the host and before anything is labeled, persisted or dispatched. Later
//! requests show the model the rewritten id. An id that is not repeated stays
//! exactly as the model sent it.

use std::collections::BTreeSet;

use crate::chat::ModelTurn;
use crate::replay::{ReplayCodec, ReplayDisposition};

/// Longest id a rewrite produces: the OpenAI tool-call id limit. Rewritten ids
/// use only `[A-Za-z0-9_-]`, the Anthropic `tool_use` id alphabet.
pub const MAX_REWRITTEN_ID_LEN: usize = 40;

/// Characters of the original id kept in front of the rewrite suffix.
const STEM_LEN: usize = 28;

/// Give every call of `turn` an id that is neither in `issued` (the ids the
/// session's conversation already holds) nor used by an earlier call of the
/// same response. A rewritten id also avoids every id the response sent, so a
/// later call's original id stays its own. The rewrite is a function of `issued` and the response, so
/// the same response for the same step always gets the same ids. Anthropic
/// replay blocks carry the call ids too and are rewritten alongside.
pub fn make_unique(turn: &mut ModelTurn, issued: &BTreeSet<String>) {
    let sent: BTreeSet<String> = turn.tool_calls.iter().map(|call| call.id.clone()).collect();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut renamed = Vec::new();
    for (index, call) in turn.tool_calls.iter_mut().enumerate() {
        if issued.contains(&call.id) || taken.contains(&call.id) {
            let fresh = fresh_id(&call.id, issued, &taken, &sent);
            renamed.push((index, std::mem::replace(&mut call.id, fresh.clone())));
            taken.insert(fresh);
        } else {
            taken.insert(call.id.clone());
        }
    }
    if renamed.is_empty() {
        return;
    }
    if let Some(ReplayDisposition::Present { envelope }) = &mut turn.provider_meta.replay
        && envelope.codec == ReplayCodec::OpenAiResponsesItems
        && let Some(items) = envelope.payload["items"].as_array_mut()
    {
        let calls = items.iter_mut().filter(|v| {
            matches!(
                v["type"].as_str(),
                Some("function_call" | "tool_search_call")
            )
        });
        for (index, item) in calls.enumerate() {
            if let Some((_, original)) = renamed.iter().find(|(at, _)| *at == index) {
                item["original_call_id"] = original.clone().into();
                item["call_id"] = turn.tool_calls[index].id.clone().into();
            }
        }
    }
    if let Some(ReplayDisposition::Present { envelope }) = &mut turn.provider_meta.replay
        && envelope.codec == ReplayCodec::AnthropicContentBlocks
        && let Some(blocks) = envelope.payload.as_array_mut()
    {
        // Tool-use blocks appear in the order of the response's calls.
        let uses = blocks
            .iter_mut()
            .filter(|block| block["type"] == "tool_use")
            .enumerate();
        for (index, block) in uses {
            let Some((_, original)) = renamed.iter().find(|(at, _)| *at == index) else {
                continue;
            };
            if block["id"] == original.as_str() {
                block["id"] = turn.tool_calls[index].id.clone().into();
            }
        }
    }
}

/// The first `<stem>-r<n>` that no call holds or was sent with, where the stem
/// is the original id's leading id-safe characters.
fn fresh_id(
    original: &str,
    issued: &BTreeSet<String>,
    taken: &BTreeSet<String>,
    sent: &BTreeSet<String>,
) -> String {
    let stem: String = original
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(STEM_LEN)
        .collect();
    let stem = if stem.is_empty() { "call" } else { &stem };
    (1u32..)
        .map(|n| format!("{stem}-r{n}"))
        .find(|id| !issued.contains(id) && !taken.contains(id) && !sent.contains(id))
        .expect("a session holds fewer than u32::MAX call ids")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{StopReason, ToolCall};
    use crate::model_profile::WireProtocol;
    use crate::replay::{ProviderReplayEnvelope, SourceContextKey};

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "exec_command".into(),
            arguments_json: "{}".into(),
        }
    }

    fn turn(ids: &[&str]) -> ModelTurn {
        ModelTurn {
            tool_calls: ids.iter().map(|id| call(id)).collect(),
            stop_reason: StopReason::ToolUse,
            ..Default::default()
        }
    }

    fn ids(turn: &ModelTurn) -> Vec<&str> {
        turn.tool_calls
            .iter()
            .map(|call| call.id.as_str())
            .collect()
    }

    fn issued(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn valid(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= MAX_REWRITTEN_ID_LEN
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    }

    #[test]
    fn ids_new_to_the_session_stay_as_sent() {
        let mut t = turn(&["c2", "functions.exec_command:0"]);
        make_unique(&mut t, &issued(&["c1"]));
        assert_eq!(ids(&t), ["c2", "functions.exec_command:0"]);
    }

    #[test]
    fn an_id_from_an_earlier_turn_is_rewritten() {
        let mut t = turn(&["c1", "c2"]);
        make_unique(&mut t, &issued(&["c1", "c1-r1"]));
        assert_eq!(ids(&t), ["c1-r2", "c2"]);
    }

    #[test]
    fn a_repeat_within_one_response_is_rewritten() {
        let mut t = turn(&["c1", "c1", "c1-r1"]);
        make_unique(&mut t, &issued(&[]));
        assert_eq!(ids(&t), ["c1", "c1-r2", "c1-r1"]);
        let mut t = turn(&["c1", "c1", "c1-r1", "c1", "c1-r1"]);
        make_unique(&mut t, &issued(&[]));
        let got = ids(&t);
        assert_eq!(got, ["c1", "c1-r2", "c1-r1", "c1-r3", "c1-r1-r1"]);
        assert_eq!(got.iter().collect::<BTreeSet<_>>().len(), got.len());
    }

    #[test]
    fn rewritten_ids_fit_both_wire_protocols() {
        let long = format!("functions.exec_command:{}", "9".repeat(60));
        let mut t = turn(&[&long, ":.", "toolu_01ABCdef"]);
        make_unique(&mut t, &issued(&[&long, ":.", "toolu_01ABCdef"]));
        for id in ids(&t) {
            assert!(valid(id), "{id}");
        }
        assert_eq!(ids(&t)[1], "call-r1");
        assert_eq!(ids(&t)[2], "toolu_01ABCdef-r1");
    }

    /// A retried or replayed response for the same step gets the same ids.
    #[test]
    fn the_same_response_always_gets_the_same_ids() {
        let issued = issued(&["c1", "c2"]);
        let mut first = turn(&["c1", "c2", "c1", "c3"]);
        let mut again = first.clone();
        make_unique(&mut first, &issued);
        make_unique(&mut again, &issued);
        assert_eq!(first, again);
        assert_eq!(ids(&first), ["c1-r1", "c2-r1", "c1-r2", "c3"]);
    }

    #[test]
    fn anthropic_replay_blocks_carry_the_rewritten_ids() {
        let mut t = turn(&["toolu_1", "toolu_1"]);
        t.provider_meta.replay = Some(ReplayDisposition::Present {
            envelope: ProviderReplayEnvelope::new(
                ReplayCodec::AnthropicContentBlocks,
                SourceContextKey::derive(WireProtocol::AnthropicMessages, "c", "m", "m"),
                serde_json::json!([
                    {"type": "thinking", "thinking": "plan", "signature": "sig"},
                    {"type": "tool_use", "id": "toolu_1", "name": "exec_command", "input": {}},
                    {"type": "text", "text": "and"},
                    {"type": "tool_use", "id": "toolu_1", "name": "exec_command", "input": {}},
                ]),
            ),
        });
        make_unique(&mut t, &issued(&["toolu_1"]));
        assert_eq!(ids(&t), ["toolu_1-r1", "toolu_1-r2"]);
        let Some(ReplayDisposition::Present { envelope }) = &t.provider_meta.replay else {
            panic!("replay kept");
        };
        let uses = envelope
            .payload
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .map(|block| block["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(uses, ids(&t));
        assert_eq!(envelope.payload[0]["signature"], "sig");
    }
}
