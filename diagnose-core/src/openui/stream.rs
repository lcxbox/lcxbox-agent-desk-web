use super::*;
use desk_agent_protocol::display::DisplayDelta;
use std::collections::BTreeMap;

pub struct Preview {
    pub(crate) id: String,
    pub(crate) turn: String,
    source: Option<Sources>,
    raw: String,
    plain: bool,
    sent: BTreeMap<(u32, u32), (Part, i64)>,
    remaining: usize,
    started: bool,
}

impl Preview {
    pub(crate) fn new(id: String, turn: &str, source: Option<Sources>) -> Box<Self> {
        Box::new(Self {
            id,
            turn: turn.into(),
            source,
            raw: String::new(),
            plain: true,
            sent: BTreeMap::new(),
            remaining: 256 * 1024,
            started: false,
        })
    }
    pub(crate) fn has_input(&self) -> bool {
        !self.raw.is_empty()
    }
    pub(crate) fn enabled(&self) -> bool {
        self.source.is_some()
    }
    pub(crate) fn push(
        &mut self,
        delta: &str,
        final_text: Option<&str>,
        now: i64,
    ) -> Vec<DisplayDelta> {
        let mut frames = Vec::new();
        let finished = final_text.is_some();
        self.raw.push_str(delta);
        // Ordinary text needs no rescanning or cloning of previous chunks.
        if self.plain && !delta.contains('`') && final_text.is_none_or(|text| text == self.raw) {
            if !delta.is_empty() {
                frames.push(DisplayDelta {
                    is_start: !self.started,
                    part: Part {
                        kind: Kind::Markdown,
                        text: delta.into(),
                        ..Default::default()
                    },
                });
                self.started = true;
            }
            return frames;
        }
        if self.plain && self.started {
            let old = &self.raw[..self.raw.len() - delta.len()];
            self.sent.insert(
                (0, 0),
                (
                    Part {
                        kind: Kind::Markdown,
                        text: old.into(),
                        ..Default::default()
                    },
                    now,
                ),
            );
        }
        self.plain = false;
        if let Some(text) = final_text
            && text != self.raw
        {
            self.raw = text.into();
            if !self.enabled() {
                return frames;
            }
            if self.started {
                frames.push(DisplayDelta {
                    is_start: false,
                    part: Part {
                        kind: Kind::Reset,
                        ..Part::default()
                    },
                });
            }
            self.sent.clear();
        }
        let doc = parse(&self.raw, self.source.as_ref(), finished);
        let mut seen = std::collections::BTreeSet::new();
        for item in doc.0 {
            let part = match item.range {
                Some((a, b)) => Part {
                    text: self.raw[a..b].to_owned(),
                    ..item.part
                },
                None => item.part,
            };
            let key = (part.segment, part.position);
            seen.insert(key);
            let mut outgoing = None;
            if let Some((old, time)) = self.sent.get(&key) {
                if old == &part {
                    continue;
                }
                if part.kind == Kind::Markdown {
                    outgoing = Some(Part {
                        segment: part.segment,
                        kind: Kind::Markdown,
                        text: part
                            .text
                            .strip_prefix(&old.text)
                            .unwrap_or(&part.text)
                            .to_owned(),
                        ..Default::default()
                    });
                } else if item.partial
                    && !finished
                    && matches!(part.kind, Kind::Line | Kind::Pie | Kind::Bar)
                    && !part.sampled
                    && !old.rows.is_empty()
                {
                    let size = serde_json::to_vec(&part).map_or(usize::MAX, |v| v.len());
                    if now.saturating_sub(*time) < if part.rows.len() <= 5 { 100 } else { 250 }
                        || self.remaining < size
                    {
                        continue;
                    }
                    self.remaining -= size;
                }
            }
            let outgoing = outgoing.unwrap_or_else(|| part.clone());
            self.sent.insert(key, (part, now));
            frames.push(DisplayDelta {
                is_start: !self.started,
                part: outgoing,
            });
            self.started = true;
        }
        self.sent.retain(|&(segment, position), _| {
            if seen.contains(&(segment, position)) {
                return true;
            }
            frames.push(DisplayDelta {
                is_start: false,
                part: Part {
                    segment,
                    position,
                    kind: Kind::Remove,
                    ..Part::default()
                },
            });
            false
        });
        frames
    }
}
