use super::*;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stamp {
    device: String,
    reference: String,
    at: u64,
}

impl Stamp {
    pub(crate) fn new(
        session: &PersistedAgentSession,
        message: &ChatMessage,
        at: u64,
    ) -> Option<Box<Self>> {
        let source = &message.data_envelope.as_ref()?.provenance;
        if !matches!(
            source.source_tool_name.as_str(),
            "system_read_info" | "system_list_processes"
        ) {
            return None;
        }
        let device = source
            .source_object_id
            .as_deref()?
            .strip_suffix(message.tool_call_id.as_deref()?)?
            .strip_suffix(':')?;
        let reference = if session.device_id == device && !device.is_empty() {
            device.to_owned()
        } else {
            session
                .agent_request_targets()?
                .iter()
                .find(|d| d.device_id == device)?
                .reference
                .clone()
        };
        Some(Box::new(Self {
            device: device.into(),
            reference,
            at,
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Binding {
    kind: Kind,
    ids: Vec<String>,
    fields: Vec<String>,
    pub(super) pids: Vec<u64>,
    pub(super) truncated: bool,
    pub(super) limit: usize,
}

#[derive(Clone)]
struct Sample {
    stamp: Stamp,
    id: String,
    data: Value,
    order: usize,
}

#[derive(Default, Clone)]
pub struct Sources(HashMap<String, Sample>);
fn sample_data(value: &Value) -> Option<&Value> {
    value
        .pointer("/ReadContext/SystemInfo")
        .or_else(|| value.pointer("/ReadContext/ProcessList"))
}

const SYSTEM: [(&str, &str); 3] = [
    ("cpuPct", "/cpu/usage_percent"),
    ("usedBytes", "/memory/used_bytes"),
    ("totalBytes", "/memory/total_bytes"),
];
fn field<'a>(data: &'a Value, name: &str) -> Option<&'a Value> {
    let path = match name {
        "cpuPct" if data.get("pid").is_some() => "/cpu_percent",
        "memoryBytes" => "/memory_bytes",
        "name" => "/name",
        "pid" => "/pid",
        _ => SYSTEM.iter().find(|(key, _)| *key == name)?.1,
    };
    data.pointer(path)
}
fn fields(data: &Value) -> Vec<&'static str> {
    if let Some(rows) = data["processes"].as_array() {
        ["name", "pid", "cpuPct", "memoryBytes"]
            .into_iter()
            .filter(|k| {
                rows.iter()
                    .any(|r| field(r, k).is_some_and(|v| !v.is_null()))
            })
            .collect()
    } else {
        SYSTEM
            .iter()
            .filter_map(|(key, path)| data.pointer(path)?.is_number().then_some(*key))
            .collect()
    }
}

fn eligible(m: &ChatMessage) -> bool {
    m.sample.is_some()
        && m.is_tool_evidence()
        && m.tool_ok == Some(true)
        && m.raw_result.is_none()
        && m.safety_review_status.is_none()
}

pub(crate) fn sample_reserve(history: &[ChatMessage]) -> usize {
    // At most eight inline entries with a device alias, four field names, timestamp and message alias.
    history.iter().filter(|m| eligible(m)).take(8).count() * 64
}

pub(crate) fn register_samples(
    refs: &mut crate::ui_references::UiReferenceState,
    history: &[ChatMessage],
) -> Result<bool, desk_agent_protocol::AgentError> {
    refs.register_message_ids(
        history
            .iter()
            .filter(|m| eligible(m))
            .map(|m| m.message_id.as_str()),
    )
}

// Only compare fields the component can expose. Unrelated redaction, e.g. a hostname, is immaterial.
fn same_display_data(raw: &Value, visible: &Value) -> bool {
    match (raw["processes"].as_array(), visible["processes"].as_array()) {
        (Some(a), Some(b)) => {
            a.len() == b.len()
                && a.iter().zip(b).all(|(lhs, rhs)| {
                    ["pid", "name", "cpuPct", "memoryBytes"]
                        .into_iter()
                        .all(|k| field(lhs, k) == field(rhs, k))
                })
        }
        (None, None) => SYSTEM
            .iter()
            .all(|(k, _)| field(raw, k) == field(visible, k)),
        _ => false,
    }
}

// Runs inside the normal request projection, including every budget measurement.
pub(crate) fn annotate(
    request: &mut crate::seam::ModelRequest,
    original: &crate::seam::ModelRequest,
) {
    let Some(refs) = request.ui_references.as_ref().filter(|r| r.openui) else {
        return;
    };
    let mut count = 0;
    for m in request.messages.iter_mut().rev().filter(|m| eligible(m)) {
        let Ok(mut json) = serde_json::from_str::<Value>(&m.text) else {
            continue;
        };
        let Some(data) = sample_data(&json) else {
            continue;
        };
        let Some(raw) = original
            .messages
            .iter()
            .find(|r| r.message_id == m.message_id)
            .and_then(|r| serde_json::from_str::<Value>(&r.text).ok())
        else {
            continue;
        };
        let Some(original_data) = sample_data(&raw) else {
            continue;
        };
        if !same_display_data(original_data, data) {
            continue;
        }
        let keys = fields(data);
        let Some(alias) = refs.message_alias(&m.message_id) else {
            continue;
        };
        if keys.is_empty() {
            continue;
        }
        let stamp = m.sample.as_ref().unwrap();
        json["evidence_ref"] = Value::String(alias.into());
        json["openui"] = serde_json::json!({"fields":keys,"device":refs.device_alias(&stamp.reference),"receivedAt":stamp.at});
        m.replace_identifiers(json.to_string());
        count += 1;
        if count == 8 {
            break;
        }
    }
}

impl Sources {
    pub(crate) fn request(request: &crate::seam::ModelRequest) -> Self {
        if !request.messages.iter().any(eligible) {
            return Self::default();
        }
        let projected = crate::ui_model_ids::project_request(request);
        let mut sources = Self::default();
        for (order, m) in projected
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| eligible(m))
        {
            if request
                .preparation
                .as_ref()
                .is_some_and(|p| !p.source_message_ids.contains(&m.message_id))
            {
                continue;
            }
            let Ok(json) = serde_json::from_str::<Value>(&m.text) else {
                continue;
            };
            let Some(alias) = json["evidence_ref"].as_str() else {
                continue;
            };
            if json.get("openui").is_none() {
                continue;
            }
            let Some(data) = sample_data(&json) else {
                continue;
            };
            sources.0.insert(
                alias.into(),
                Sample {
                    stamp: *m.sample.clone().unwrap(),
                    id: m.message_id.clone(),
                    data: data.clone(),
                    order,
                },
            );
        }
        sources
    }

    pub(super) fn visible(messages: &[ChatMessage], answers: &[ChatMessage]) -> Self {
        let needed = answers
            .iter()
            .filter_map(|m| m.display.as_deref())
            .flat_map(|d| &d.0)
            .filter_map(|i| i.binding.as_ref())
            .flat_map(|b| &b.ids)
            .collect::<std::collections::HashSet<_>>();
        let mut result = Self::default();
        for (order, m) in messages
            .iter()
            .enumerate()
            .filter(|(_, m)| eligible(m) && needed.contains(&m.message_id))
        {
            let Ok(value) = serde_json::from_str::<Value>(&m.text) else {
                continue;
            };
            if let Some(data) = sample_data(&value) {
                result.0.insert(
                    m.message_id.clone(),
                    Sample {
                        stamp: *m.sample.clone().unwrap(),
                        id: m.message_id.clone(),
                        data: data.clone(),
                        order,
                    },
                );
            }
        }
        result
    }

    pub(super) fn bind(&self, name: &str, args: &[Value]) -> Option<Item> {
        let [ids, keys] = args else { return None };
        let (kind, n) = match name {
            "Metrics" => (Kind::Metrics, 1),
            "ProcessTable" => (Kind::Processes, 1),
            "Compare" => (Kind::Compare, 2),
            "LineChart" => (Kind::Line, 2),
            "BarChart" => (Kind::Bar, 1),
            _ => return None,
        };
        let names = if n == 1 {
            vec![ids.as_str()?.into()]
        } else {
            parser::labels(ids, n, if kind == Kind::Compare { 2 } else { 8 })?
        };
        let keys = if matches!(kind, Kind::Bar | Kind::Line) {
            vec![keys.as_str()?.into()]
        } else {
            parser::labels(keys, 1, 4)?
        };
        let mut binding = Binding {
            kind,
            ids: names,
            fields: keys,
            pids: vec![],
            truncated: false,
            limit: 100,
        };
        let (part, pids) = self.rows(&binding)?;
        binding.pids = pids;
        for id in &mut binding.ids {
            *id = self.0.get(id)?.id.clone()
        }
        Some(Item {
            part,
            binding: Some(binding),
            ..Default::default()
        })
    }

    pub(super) fn resolve(&self, b: &Binding) -> Option<Part> {
        self.rows(b).map(|(part, _)| part)
    }
    fn rows(&self, b: &Binding) -> Option<(Part, Vec<u64>)> {
        let mut selected = Vec::new();
        let samples = b
            .ids
            .iter()
            .map(|id| self.0.get(id))
            .collect::<Option<Vec<_>>>()?;
        let first = samples.first()?;
        if samples.windows(2).any(|w| {
            w[0].stamp.device != w[1].stamp.device
                || w[0].order >= w[1].order
                || (b.kind == Kind::Line && w[0].stamp.at >= w[1].stamp.at)
        }) {
            return None;
        }
        let process = matches!(b.kind, Kind::Processes | Kind::Bar);
        for sample in &samples {
            if sample.data.get("processes").is_some() != process {
                return None;
            }
            let available = fields(&sample.data);
            if b.fields
                .iter()
                .any(|key| !available.contains(&key.as_str()))
            {
                return None;
            }
        }
        let mut part = Part {
            kind: b.kind,
            sampled: true,
            device: first.stamp.reference.clone(),
            device_ref: first.stamp.reference.clone(),
            received_at: Some(first.stamp.at),
            series: b.fields.clone(),
            text: if matches!(b.kind, Kind::Line | Kind::Bar) {
                b.fields[0].clone()
            } else if process {
                "Processes".into()
            } else {
                "System".into()
            },
            ..Default::default()
        };
        if matches!(b.kind, Kind::Line | Kind::Bar) {
            part.unit = match b.fields[0].as_str() {
                "cpuPct" => "%",
                "memoryBytes" | "usedBytes" | "totalBytes" => "B",
                _ => return None,
            }
            .into();
        }
        if process {
            let key = b
                .fields
                .iter()
                .find(|key| matches!(key.as_str(), "cpuPct" | "memoryBytes"));
            let mut rows = first.data["processes"]
                .as_array()?
                .iter()
                .filter_map(|row| {
                    let pid = row["pid"].as_u64()?;
                    if !b.pids.is_empty() && !b.pids.contains(&pid) {
                        return None;
                    }
                    let metric = key.and_then(|k| field(row, k)?.as_f64());
                    if b.kind == Kind::Bar && metric.is_none() {
                        return None;
                    }
                    Some((row, pid, metric))
                })
                .collect::<Vec<_>>();
            rows.sort_by(|a, b| {
                b.2.partial_cmp(&a.2)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.1.cmp(&b.1))
            });
            let limit = b.limit.min(if b.kind == Kind::Bar { 10 } else { 100 });
            part.truncated = b.truncated || rows.len() > limit || first.data["truncated"] == true;
            for (row, pid, _) in rows.into_iter().take(limit) {
                selected.push(pid);
                let name = row["name"]
                    .as_str()?
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(80)
                    .collect::<String>();
                let values = b
                    .fields
                    .iter()
                    .map(|k| {
                        if k == "name" {
                            Some(name.clone())
                        } else {
                            field(row, k)
                                .filter(|v| !v.is_null())
                                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                        }
                    })
                    .collect();
                part.rows.push(Row {
                    label: format!("{name} ({pid})"),
                    values,
                });
            }
        } else {
            for sample in samples {
                let values = b
                    .fields
                    .iter()
                    .map(|key| field(&sample.data, key).map(Value::to_string))
                    .collect();
                let at =
                    jiff::Timestamp::from_millisecond(sample.stamp.at.try_into().ok()?).ok()?;
                part.rows.push(Row {
                    label: desk_utils::datetime::rfc3339(at),
                    values,
                });
            }
            if b.kind == Kind::Compare {
                let values = part.rows[1]
                    .values
                    .iter()
                    .zip(&part.rows[0].values)
                    .map(|(a, b)| {
                        let diff =
                            a.as_ref()?.parse::<f64>().ok()? - b.as_ref()?.parse::<f64>().ok()?;
                        Some(format!("{diff:.2}"))
                    })
                    .collect();
                let label = if b.fields.iter().any(|k| k == "cpuPct") {
                    "Δ (CPU pp)"
                } else {
                    "Δ"
                };
                part.rows.push(Row {
                    label: label.into(),
                    values,
                });
            }
        }
        (!part.rows.is_empty()).then_some((part, selected))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn samples_require_visible_model_evidence_and_replay_only_selected_rows() {
        use serde_json::json;
        let mut r = ChatMessage::tool_result(
            "original",
            "call",
            json!({"ReadContext":{"SystemInfo":{"cpu":{"usage_percent":13.5}}}}).to_string(),
        );
        r.tool_ok = Some(true);
        r.data_envelope = Some(desk_agent_protocol::data_lineage::DataEnvelope {
            schema_version: desk_agent_protocol::data_lineage::DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: "env-dup".into(),
            content: desk_agent_protocol::data_lineage::ContentRef::ImmutableBlob {
                blob_id: "blob-dup".into(),
                sha256: "0".repeat(64),
                size_bytes: 2,
                media_type: "application/json".into(),
            },
            provenance: desk_agent_protocol::data_lineage::DataProvenance {
                source_provider_id: "desktop".into(),
                source_tool_name: "system_read_info".into(),
                source_object_id: Some("device:call".into()),
                source_envelope_ids: vec![],
            },
            sensitivity: desk_agent_protocol::data_lineage::Sensitivity::Sensitive,
            retention: desk_agent_protocol::data_lineage::RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: true,
            },
            allowed_destinations: vec![],
        });
        r.sample = Some(Box::new(Stamp {
            device: "device".into(),
            reference: "d1".into(),
            at: 1200,
        }));
        let mut refs = crate::ui_references::UiReferenceState::default();
        r.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Completed);
        super::register_samples(&mut refs, std::slice::from_ref(&r)).unwrap();
        let alias = refs.message_alias(&r.message_id).unwrap().to_owned();
        refs.openui = true;
        let mut request = crate::seam::ModelRequest::text_only(
            vec![r.clone()],
            crate::prompt::ResponseFormatSpec::None,
        );
        request.ui_references = Some(refs);
        let sources = Sources::request(&request);
        let mut answer = ChatMessage::text(
            "answer",
            ChatRole::Assistant,
            format!(
                "```openui\nroot = Stack([Metrics(\"{alias}\", [\"cpuPct\"]), Button(\"details\",1)])\n```"
            ),
        );
        Document::bind(&mut answer, Some(&sources));
        let mut session = PersistedAgentSession::new(
            "chat",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-28T00:00:00Z",
        );
        session.conversation = vec![r, answer.clone()];
        let saved = session.encode_json_for_storage().unwrap();
        let restored = PersistedAgentSession::decode_boxed_json(&saved).unwrap();
        let cold = crate::session::encode_history_chunk(&session.conversation).unwrap();
        let archived = crate::session::decode_history_chunk(&cold).unwrap();
        for messages in [&restored.conversation, &archived] {
            assert_eq!(messages[0].sample, session.conversation[0].sample);
            assert_eq!(messages[1].display, answer.display);
            assert_eq!(messages[1].text, answer.text);
        }
        let mut history = restored.conversation;
        hydrate(&mut history);
        let projected = Document::project(&history[1], &Sources::default());
        assert_eq!(projected[0].kind, Kind::Metrics);
        assert_eq!(projected[0].rows[0].values, [Some("13.5".into())]);
        assert_eq!(projected[1].action, "details");
        assert!(
            Document::project(&answer, &Sources::default())
                .iter()
                .all(|p| p.kind == Kind::Unavailable)
        );
        request.ui_references.as_mut().unwrap().openui = false;
        assert!(Sources::request(&request).0.is_empty());

        let mut process = Sources::default();
        let rows = (1..=12)
            .map(|i| json!({"pid":i,"name":"p","cpu_percent":i}))
            .collect::<Vec<_>>();
        process.0.insert(
            "msg1".into(),
            Sample {
                stamp: Stamp {
                    device: "d".into(),
                    reference: "d".into(),
                    at: 1,
                },
                id: "msg1".into(),
                data: json!({"processes":rows}),
                order: 1,
            },
        );
        let doc = parse(
            "```openui\nroot = Stack([BarChart(\"msg1\",\"cpuPct\")])\n```",
            Some(&process),
            true,
        );
        let replay = process.resolve(doc.0[0].binding.as_ref().unwrap()).unwrap();
        assert!(replay.truncated);
        assert_eq!(replay.rows.len(), 10);
        assert_eq!(replay.rows[0].label, "p (12)");
    }
}
