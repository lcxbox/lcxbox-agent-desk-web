//! The only model-to-view boundary. Renderers never interpret source statements.
mod parser;
mod samples;
mod stream;
use crate::chat::{ChatMessage, ChatRole};
use crate::session::{PersistedAgentSession, TurnState};
use desk_agent_protocol::display::{
    DisplayField, DisplayKind as Kind, DisplayPart as Part, DisplayRow as Row,
};
pub use samples::Sources;
pub use samples::Stamp;
pub(crate) use samples::{annotate, register_samples, sample_reserve};
use serde::{Deserialize, Serialize};
pub use stream::Preview;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Item {
    part: Part,
    #[serde(skip)]
    partial: bool,
    binding: Option<samples::Binding>,
    range: Option<(usize, usize)>,
}
impl Item {
    fn plain(part: Part) -> Self {
        Self {
            part,
            ..Self::default()
        }
    }
    fn invalid(&mut self) {
        self.part = Part {
            segment: self.part.segment,
            position: self.part.position,
            ..Part::default()
        };
        self.binding = None;
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document(Vec<Item>);

fn markdown(out: &mut Vec<Item>, start: usize, end: usize, segment: u32) {
    if end > start {
        out.push(Item {
            part: Part {
                kind: Kind::Markdown,
                segment,
                ..Default::default()
            },
            range: Some((start, end)),
            ..Default::default()
        });
    }
}

fn fence(s: &str) -> Option<(u8, usize)> {
    let s = s.trim_start();
    let c = *s.as_bytes().first()?;
    if !matches!(c, b'`' | b'~') {
        return None;
    }
    let n = s.bytes().take_while(|&v| v == c).count();
    (n >= 3).then_some((c, n))
}

fn constrained(items: &mut [Item], budget: &mut usize, buttons: &mut usize, forms: &mut usize) {
    for i in 0..items.len() {
        let p = &items[i].part;
        let invalid = match p.kind {
            Kind::Button => {
                *buttons += 1;
                *buttons > 4
                    || (p.target > 0 && items[p.target as usize - 1].part.kind == Kind::Unavailable)
            }
            Kind::Form => {
                *forms += 1;
                *forms > 1
            }
            _ => false,
        };
        let item = &mut items[i];
        if invalid {
            item.invalid()
        }
        let mut size = serde_json::to_vec(&item.part).map_or(usize::MAX, |v| v.len());
        let limit = (*budget).min(16384);
        while size > limit && item.part.kind == Kind::Processes && item.part.rows.len() > 1 {
            item.part.rows.pop();
            item.part.truncated = true;
            size = serde_json::to_vec(&item.part).map_or(usize::MAX, |v| v.len());
        }
        if size > limit {
            item.invalid();
            size = serde_json::to_vec(&item.part).map_or(usize::MAX, |v| v.len());
            if size > limit {
                item.part.position = 0;
                continue;
            }
        }
        *budget -= size;
        if let Some(b) = &mut item.binding {
            b.limit = item.part.rows.len();
            b.truncated = item.part.truncated;
            b.pids.truncate(b.limit);
        }
    }
}

// A complete block occupies an odd segment. Even segments hold verbatim Markdown ranges.
fn parse(text: &str, sources: Option<&Sources>, done: bool) -> Document {
    let mut out = Vec::new();
    let (mut cursor, mut start, mut segment) = (0usize, 0usize, 0u32);
    let (mut budget, mut buttons, mut forms) = (32768, 0, 0);
    let mut outer = None;
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let offset = cursor;
        cursor += line.len();
        let s = line.trim_end();
        if let Some((marker, n)) = outer {
            if fence(s).is_some_and(|(c, m)| c == marker && m >= n && s.trim_start().len() == m) {
                outer = None
            }
            continue;
        }
        if !done && !line.ends_with('\n') && "```openui".starts_with(s) {
            cursor = offset;
            break;
        }
        if s != "```openui" {
            outer = fence(s);
            continue;
        }
        markdown(&mut out, start, offset, segment);
        segment += 1;
        let statement = lines.next().unwrap_or_default();
        cursor += statement.len();
        let body = statement.trim_end_matches(['\r', '\n']);
        let complete = done || statement.ends_with('\n');
        let mut valid = true;
        if let Some(close) = lines.peek() {
            if close.trim_end() == "```"
                || (!done && !close.ends_with('\n') && "```".starts_with(close.trim_end()))
            {
                cursor += lines.next().unwrap().len();
            } else {
                valid = false
            }
        } else if done {
            valid = false
        }
        // One overflow marker is sufficient, even for a long sequence of malformed blocks.
        let mut parts = if segment > 9 {
            Vec::new()
        } else if valid && segment <= 7 && body.len() <= 8192 {
            sources
                .and_then(|src| parser::parse(body, complete, src))
                .unwrap_or_else(|| {
                    if complete {
                        vec![Item::default()]
                    } else {
                        vec![]
                    }
                })
        } else {
            vec![Item::default()]
        };
        for (index, item) in parts.iter_mut().enumerate() {
            item.part.segment = segment;
            item.part.position = index as u32 + 1;
        }
        constrained(&mut parts, &mut budget, &mut buttons, &mut forms);
        out.extend(parts.into_iter().filter(|i| i.part.position > 0));
        segment += 1;
        start = cursor;
    }
    markdown(&mut out, start, cursor, segment);
    Document(out)
}

impl Document {
    pub(crate) fn bind(message: &mut ChatMessage, sources: Option<&Sources>) {
        if !message.text.contains("```openui") {
            return;
        }
        let mut doc = parse(&message.text, sources, true);
        if doc.0.iter().all(|item| item.range.is_some()) {
            return;
        }
        for item in &mut doc.0 {
            if item.binding.is_some() {
                item.part = Part {
                    segment: item.part.segment,
                    position: item.part.position,
                    ..Default::default()
                }
            }
        }
        message.display = Some(Box::new(doc));
    }

    pub fn project(message: &ChatMessage, sources: &Sources) -> Vec<Part> {
        let Some(doc) = &message.display else {
            return vec![];
        };
        let mut out: Vec<Part> = Vec::new();
        for item in &doc.0 {
            let mut part = item.part.clone();
            if let Some((start, end)) = item.range {
                part = Part {
                    text: message.text.get(start..end).unwrap_or_default().to_owned(),
                    ..part
                };
            } else if let Some(binding) = &item.binding {
                if let Some(mut resolved) = sources.resolve(binding) {
                    resolved.segment = part.segment;
                    resolved.position = part.position;
                    part = resolved;
                }
            } else if part.kind == Kind::Button
                && part.target > 0
                && !out.iter().any(|p| {
                    p.segment == part.segment
                        && p.position == part.target
                        && p.kind != Kind::Unavailable
                })
            {
                part = Part {
                    segment: part.segment,
                    position: part.position,
                    ..Default::default()
                };
            }
            out.push(part);
        }
        out
    }

    pub fn readable(parts: &[Part]) -> String {
        parts
            .iter()
            .map(|p| match p.kind {
                Kind::Markdown => p.text.clone(),
                Kind::Unavailable => "[Unavailable]\n".to_owned(),
                Kind::Form => format!(
                    "[Form] {} ({})\n",
                    p.text,
                    p.fields
                        .iter()
                        .map(|f| f.label.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Kind::Button => format!("[{}] {}\n", p.action, p.text),
                _ if p.sampled => format!("[设备采样] {}\n", p.text),
                _ => format!("[AI 生成数据] {}\n", p.text),
            })
            .collect()
    }
}

/// Resolve before paging so window and older-page requests see the same source set.
pub fn hydrate(messages: &mut [ChatMessage]) {
    if !messages.iter().any(|m| {
        m.display
            .as_ref()
            .is_some_and(|doc| doc.0.iter().any(|i| i.binding.is_some()))
    }) {
        return;
    }
    let sources = Sources::visible(messages, messages);
    for m in messages {
        if let Some(doc) = &mut m.display {
            for item in &mut doc.0 {
                if let Some(binding) = item.binding.take()
                    && let Some(mut p) = sources.resolve(&binding)
                {
                    p.segment = item.part.segment;
                    p.position = item.part.position;
                    item.part = p;
                }
            }
        }
    }
}
pub fn readable(message: &ChatMessage, history: &[ChatMessage]) -> String {
    if message.display.is_none() {
        return message.text.clone();
    }
    Document::readable(&Document::project(
        message,
        &Sources::visible(history, std::slice::from_ref(message)),
    ))
}

pub(crate) fn supports_display(session: &PersistedAgentSession) -> bool {
    session.agent_role.is_main()
        && session.agent_role.issue_source().is_none()
        && (session.trigger_origin.admits_interactive_requests()
            || session.trigger_origin == crate::session::TriggerOrigin::GoalContinuation)
}

pub fn interactive_id(s: &PersistedAgentSession) -> Option<String> {
    use crate::chat::MessageSafetyReviewStatus::{Pending, Retracted};
    let turn = s.current_turn_id.as_deref()?;
    if s.main_stopped
        || s.turn_state != TurnState::Idle
        || s.decision_pause.is_some()
        || s.terminal_error.is_some()
        || s.latest_input_seq != s.handled_input_seq
        || !s.has_committed_final_answer_in_turn(turn)
        || !supports_display(s)
        || !s.trigger_origin.admits_interactive_requests()
    {
        return None;
    }
    let mut msgs = s
        .conversation
        .iter()
        .rev()
        .filter(|m| m.turn_id.as_deref() == Some(turn));
    let last = msgs.find(|m| m.role == ChatRole::Assistant)?;
    if !last.is_committed_final_answer()
        || matches!(last.safety_review_status, Some(Pending | Retracted(_)))
    {
        return None;
    }
    let input = msgs.find(|m| {
        m.role == ChatRole::User && !crate::permission_resume::is_resume_control_message(m)
    })?;
    if matches!(input.safety_review_status, Some(Pending | Retracted(_))) {
        return None;
    }
    last.display
        .as_ref()?
        .0
        .iter()
        .any(|i| matches!(i.part.kind, Kind::Button | Kind::Form))
        .then(|| last.message_id.clone())
}

pub(crate) fn markdown_only(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("```openui") {
        return text.into();
    }
    parse(text, None, true)
        .0
        .into_iter()
        .filter_map(|i| i.range.map(|(a, b)| &text[a..b]))
        .collect::<Vec<_>>()
        .join("\n")
        .into()
}

pub(crate) fn review(text: &str) -> String {
    if !text.contains("```openui") {
        return text.to_owned();
    }
    let mut result = text.to_owned();
    for item in parse(text, Some(&Sources::default()), true).0 {
        let p = item.part;
        for s in [&p.text, &p.unit]
            .into_iter()
            .chain(&p.series)
            .chain(p.rows.iter().map(|r| &r.label))
            .chain(
                p.fields
                    .iter()
                    .flat_map(|f| std::iter::once(&f.label).chain(&f.options)),
            )
        {
            if !s.is_empty() {
                result.push('\n');
                result.push_str(s)
            }
        }
    }
    result
}

#[cfg(test)]
mod tests;
