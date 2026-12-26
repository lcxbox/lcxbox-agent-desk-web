//! Proactively supersede earlier `read_text_file` results within the active
//! suffix when a newer delivered read of the same file alias covers the exact
//! same complete line set (either a newer file version or a wider same-version
//! range).

use std::collections::HashMap;

use desk_agent_protocol::computer_use::TextLineRange;

use super::{
    ContextProtectionSet, ModelContextView, PinnedContextPolicy, group_messages_for_policy,
    tool_history::{
        ACTIVE_LIMIT, Delivery, Replay, SupersededReason, complete_lines, eligible, file,
        merge_lines, name,
    },
};
use crate::{
    chat::{ChatMessage, ChatRole, ToolCallRef},
    provider_preflight::text_file::read_window::ReadMode,
    seam::ModelRequest,
    ui_references::UiReferenceState,
};

pub(crate) const MIN_SUPERSEDE_BYTES: usize = 1024;

pub(crate) struct ActiveReplacement {
    pub old: String,
    pub successor: String,
    pub expanded: bool,
    pub original: Replay,
    pub next: Replay,
}

fn covers(superset: &[TextLineRange], subset: &[TextLineRange]) -> bool {
    !subset.is_empty()
        && subset.iter().all(|need| {
            superset
                .iter()
                .any(|have| have.start_line <= need.start_line && have.end_line >= need.end_line)
        })
}

fn usable_complete_lines(
    message: &ChatMessage,
    text_read: Option<ReadMode>,
) -> Option<(String, Vec<TextLineRange>)> {
    if matches!(
        text_read,
        Some(ReadMode::Search { .. } | ReadMode::Continuation)
    ) {
        return None;
    }
    let read = file(message)?;
    if read.truncated || read.next_start_byte.is_some() || read.sha256.is_empty() {
        return None;
    }
    let mut lines = complete_lines(&read);
    if lines.is_empty() {
        return None;
    }
    merge_lines(&mut lines);
    Some((read.sha256, lines))
}

#[inline(never)]
pub(crate) fn select(
    view: &mut ModelContextView,
    template: &ModelRequest,
    policy: &PinnedContextPolicy,
    protection: &ContextProtectionSet,
    refs: &UiReferenceState,
    allow_retirement: bool,
) -> Vec<ActiveReplacement> {
    let mut changes = Vec::new();
    if !allow_retirement
        || !view
            .messages
            .iter()
            .any(|m| name(m) == Some("read_text_file"))
    {
        return changes;
    }
    let Ok(groups) = group_messages_for_policy(&view.messages, policy) else {
        return changes;
    };
    let text_reads: HashMap<&str, Option<ReadMode>> = template
        .result_locators
        .iter()
        .map(|l| (l.message_id.as_str(), l.text_read))
        .collect();
    let calls: HashMap<&str, &ToolCallRef> = view
        .messages
        .iter()
        .filter(|m| m.role == ChatRole::Assistant)
        .flat_map(|m| &m.tool_calls)
        .map(|c| (c.id.as_str(), c))
        .collect();

    // Per `file_alias`: newer complete reads `(message_id, sha256, merged_lines)`.
    type NewerRead<'a> = (&'a str, String, Vec<TextLineRange>);
    let mut newer_by_file: HashMap<&str, Vec<NewerRead<'_>>> = HashMap::new();

    for g in groups.iter().rev() {
        let batch = &view.messages[g.start..g.end];
        let protected = protection.protects_group(batch);
        let mut batch_additions = Vec::new();
        for m in batch
            .iter()
            .rev()
            .filter(|m| name(m) == Some("read_text_file"))
        {
            if !eligible(m) || m.tool_ok == Some(false) {
                continue;
            }
            let Some(&text_read) = text_reads.get(m.message_id.as_str()) else {
                continue;
            };
            let Some(alias) = refs.file_alias_for_message(&m.message_id, None) else {
                continue;
            };
            let Some((sha256, lines)) = usable_complete_lines(m, text_read) else {
                continue;
            };
            let call_exists = m
                .tool_call_id
                .as_deref()
                .is_some_and(|cid| calls.contains_key(cid));
            if !call_exists {
                continue;
            }
            let delivered = m.sent_model_output.as_ref().is_some_and(|o| o.is_frozen())
                && view.tools.active.contains_key(&m.message_id);
            let previous = view.tools.active.get(&m.message_id).map(|d| &d.replay);

            if !protected
                && delivered
                && m.text.len() >= MIN_SUPERSEDE_BYTES
                && !matches!(
                    previous,
                    Some(Replay::Receipt | Replay::UiReceipt(_) | Replay::Superseded(_))
                )
                && let Some(candidates) = newer_by_file.get(alias)
                && let Some((successor_id, reason)) =
                    candidates
                        .iter()
                        .find_map(|(succ_id, succ_sha, succ_lines)| {
                            covers(succ_lines, &lines).then_some((
                                *succ_id,
                                if *succ_sha != sha256 {
                                    SupersededReason::FileVersionChanged
                                } else {
                                    SupersededReason::FileRangeCovered
                                },
                            ))
                        })
            {
                let next = Replay::Superseded(reason);
                if crate::model_context::tool_history::facts(m, refs, &next).is_some() {
                    let original = previous.cloned().unwrap_or_default();
                    let can_insert = previous.is_some() || view.tools.active.len() < ACTIVE_LIMIT;
                    if can_insert {
                        view.tools.active.insert(
                            m.message_id.clone(),
                            Delivery {
                                replay: next.clone(),
                                lines: vec![],
                            },
                        );
                        changes.push(ActiveReplacement {
                            old: m.message_id.clone(),
                            successor: successor_id.to_owned(),
                            expanded: false,
                            original,
                            next,
                        });
                        continue;
                    }
                }
            }

            let still_visible = !matches!(
                view.tools.active.get(&m.message_id).map(|d| &d.replay),
                Some(
                    Replay::Receipt
                        | Replay::Prefix(_)
                        | Replay::UiReceipt(_)
                        | Replay::Superseded(_)
                )
            );
            if still_visible {
                batch_additions.push((alias, m.message_id.as_str(), sha256, lines));
            }
        }
        // Register after finishing the batch so parallel reads never supersede each other.
        for (alias, id, sha, lines) in batch_additions {
            let list = newer_by_file.entry(alias).or_default();
            if list.len() < 8 {
                list.push((id, sha, lines));
            }
        }
    }
    // Dangling `FileOverlap` references are cleared in `pressure.rs` after
    // successor delivery checks and baseline rollbacks settle the final view.
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_checks_complete_line_sets_without_bridging_gaps() {
        let sup = vec![
            TextLineRange {
                start_line: 1,
                end_line: 50,
            },
            TextLineRange {
                start_line: 100,
                end_line: 200,
            },
        ];
        assert!(covers(
            &sup,
            &[TextLineRange {
                start_line: 10,
                end_line: 40
            }]
        ));
        assert!(covers(
            &sup,
            &[
                TextLineRange {
                    start_line: 1,
                    end_line: 50
                },
                TextLineRange {
                    start_line: 120,
                    end_line: 150
                },
            ]
        ));
        assert!(!covers(
            &sup,
            &[TextLineRange {
                start_line: 40,
                end_line: 120
            }]
        ));
        assert!(!covers(&sup, &[]));
    }

    #[test]
    fn select_supersedes_version_changed_and_superset_but_skips_disjoint_and_search() {
        let policy = crate::model_context::PinnedContextPolicy::new(
            crate::replay::SourceContextKey::derive(
                crate::model_profile::WireProtocol::OpenAiChatCompletions,
                "t",
                "m",
                "1",
            ),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS * 8,
        )
        .unwrap();
        let mut session = crate::file_handles::tests::session();
        crate::file_model_input::tests::approve_directory(&mut session, "root-grant");
        let v1_body: String = (1..=200).map(|i| format!("v1-line-{i:04}\n")).collect();
        let v2_body: String = (1..=200).map(|i| format!("v2-line-{i:04}\n")).collect();
        let mut add = |idx: &str, body: &str, first: usize, last: usize| -> String {
            let mut h = crate::result_model_ids::test_fixtures::read_receipt(
                &mut session,
                format!("fc-{idx}"),
                "src/a.rs",
                body,
                first..=last,
                serde_json::json!({
                    "directory": "d1",
                    "relative_path": "src/a.rs",
                    "start_line": first,
                    "max_lines": last - first + 1,
                    "max_bytes": 32768
                }),
            );
            let mut res = h.pop().unwrap();
            let mut call = h.pop().unwrap();
            call.message_id = format!("fa-{idx}");
            call.replay_disposition = Some(crate::replay::ReplayDisposition::NotRequired {
                source_context_key: policy.source_context_key.clone(),
            });
            res.sent_model_output = Some(crate::chat::SentModelOutput::Identical);
            let id = res.message_id.clone();
            if session.conversation.is_empty() {
                session.conversation.push(h.pop().unwrap());
            }
            session.conversation.extend([call, res]);
            session.observe_references().unwrap();
            id
        };
        let m1 = add("1", &v1_body, 1, 100);
        let m2 = add("2", &v1_body, 1, 120);
        let m3 = add("3", &v2_body, 1, 150);
        let m4 = add("4", &v2_body, 160, 200);
        let m5 = add("5", &v2_body, 1, 150);
        let mut active = std::collections::BTreeMap::new();
        for id in [&m1, &m2, &m3, &m4, &m5] {
            active.insert(
                id.clone(),
                Delivery {
                    replay: Replay::Full,
                    lines: vec![],
                },
            );
        }
        let mut view = ModelContextView {
            tools: crate::model_context::tool_history::ToolHistory {
                active,
                files: vec![],
                growth: vec![],
            },
            notice_kind: None,
            messages: session.conversation.clone(),
            policy_key: policy.key(),
            floor_group_head_message_id: None,
            floor_advanced: false,
        };
        let mut template = ModelRequest::text_only(
            session.conversation.clone(),
            crate::prompt::ResponseFormatSpec::None,
        );
        template.result_locators = crate::result_model_ids::locators(&session.conversation);
        // Mark the latest read (m5) as a Search read so it must not supersede m3.
        if let Some(loc) = template
            .result_locators
            .iter_mut()
            .find(|l| l.message_id == m5)
        {
            loc.text_read = Some(ReadMode::Search { context_lines: 0 });
        }
        let changes = select(
            &mut view,
            &template,
            &policy,
            &ContextProtectionSet::default(),
            &session.ui_references,
            true,
        );
        let by_old: HashMap<&str, &Replay> =
            changes.iter().map(|c| (c.old.as_str(), &c.next)).collect();
        assert_eq!(
            by_old.get(m1.as_str()),
            Some(&&Replay::Superseded(SupersededReason::FileVersionChanged))
        );
        assert_eq!(
            by_old.get(m2.as_str()),
            Some(&&Replay::Superseded(SupersededReason::FileVersionChanged))
        );
        // m3 is NOT superseded by m5 (Search) or m4 (disjoint range 160-200).
        assert!(!by_old.contains_key(m3.as_str()));
        assert!(!by_old.contains_key(m4.as_str()));
    }
}
