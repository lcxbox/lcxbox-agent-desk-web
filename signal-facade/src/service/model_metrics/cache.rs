//! Session-local cache statistics over a bounded read of retained logical calls.
use super::{ResolvedQuery, record, tag, timestamp};
use crate::model::model_metrics::*;
use desk_diagnose_core::model_observability::{
    CallSnapshot, ObservationEvent, ObservationPayload, RequestOutcome,
};
use sha2::{Digest, Sha256};

fn loading_mode(call: &CallSnapshot) -> Option<&'static str> {
    call.wire_cache
        .as_ref()
        .map(|w| if w.native { "native" } else { "standard" })
}

pub(super) fn project(call: &CallSnapshot, row: &mut ObservationRecord) {
    row.session_cache_available = Some(call.session_link.is_some());
    if let Some(w) = call.wire_cache.as_ref() {
        row.loading_mode = loading_mode(call).map(str::to_owned);
        row.prefix_change = w.change.map(|r| tag(&r));
        row.tools_changed = w.tools_changed;
        row.common_prefix_blocks = w.common_blocks;
        row.total_prefix_blocks = w.total_blocks;
        row.declared_tool_count = Some(w.declarations);
        row.effective_tool_count = Some(w.effective);
        row.deferred_tool_count = w.deferred;
        row.references_added = w.references_added;
        row.search_definitions = w.search_definitions;
        row.search_added = w.search_added;
        row.tool_definition_bytes = Some(w.definition_bytes.to_string());
        row.request_bytes = Some(w.request_bytes.to_string());
        row.rebuild_reason = w.rebuild.clone();
        if w.native {
            row.loading_change = Some(
                match w.rebuild.as_deref() {
                    Some("initial") => "initial",
                    Some(_) => "rebuild",
                    None if w.references_added.or(w.search_added).unwrap_or(0) > 0 => "append",
                    _ => "reuse",
                }
                .into(),
            );
        }
    }
    row.cache_write_applicable = Some(call.usage.cache_write_applicable);
    row.usage_estimated = Some(call.usage.estimated);
    let status = if call.outcome != RequestOutcome::Returned {
        "not_returned"
    } else if let Some((read, total)) = call.usage.cache_pair() {
        row.paired_input_tokens = Some(total.to_string());
        row.paired_cache_read_tokens = Some(read.to_string());
        row.uncached_input_tokens = call.usage.normalized.input_tokens.map(|v| v.to_string());
        if call.usage.cache_write_applicable {
            row.paired_cache_write_tokens = call
                .usage
                .normalized
                .cache_write_tokens
                .map(|v| v.to_string());
        }
        if total == 0 {
            "zero_input"
        } else {
            row.cache_hit_rate = Some(read as f64 / total as f64);
            "paired"
        }
    } else {
        "missing"
    };
    row.cache_pair_status = Some(status.into());
}

/// The cursor carries only the cutoff and position. Its digest binds both to the
/// authorized anchor, filters and retained observations (including late edits).
pub struct SessionRead {
    pub range: ResolvedQuery,
    pub cutoff: i64,
    offset: usize,
    filter: SessionCacheQuery,
    digest: Sha256,
    previous: Option<String>,
    counts: CacheSummary,
    total: u128,
    read: u128,
    write: Option<u128>,
    records: Vec<ObservationRecord>,
}
impl SessionRead {
    pub fn new(
        anchor: &str,
        filter: &SessionCacheQuery,
        now: i64,
        manager: bool,
    ) -> Result<Self, &'static str> {
        if anchor.is_empty()
            || anchor.len() > 192
            || !anchor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        {
            return Err("invalid observation id");
        }
        if filter
            .configuration_revision
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 64)
            || !matches!(
                filter.loading_mode.as_deref(),
                None | Some("standard" | "native")
            )
            || !matches!(
                filter.protocol.as_deref(),
                None | Some(
                    "open_ai_chat_completions" | "open_ai_responses" | "anthropic_messages"
                )
            )
        {
            return Err("invalid cache filter");
        }
        let mut filter = filter.clone();
        let mut cutoff = now;
        let mut offset = 0;
        let mut previous = None;
        if let Some(cursor) = filter.cursor.take() {
            let invalid = "invalid cache cursor";
            if cursor.len() > 128 {
                return Err(invalid);
            }
            let mut parts = cursor.split('.');
            cutoff = parts.next().ok_or(invalid)?.parse().map_err(|_| invalid)?;
            offset = parts.next().ok_or(invalid)?.parse().map_err(|_| invalid)?;
            previous = Some(parts.next().ok_or(invalid)?.to_string());
            if cutoff > now || cutoff < 0 || parts.next().is_some() {
                return Err(invalid);
            }
        }
        let range = ResolvedQuery::resolve(
            &MetricsQuery {
                from: Some(filter.from.clone()),
                to: Some(filter.to.clone()),
                provider_id: filter.provider_id.clone(),
                model_id: filter.model_id.clone(),
                limit: filter.limit,
                ..Default::default()
            },
            cutoff,
        )?;
        let mut digest = Sha256::new();
        digest.update(
            serde_json::to_vec(&(
                manager,
                anchor,
                &filter,
                cutoff,
                range.requested_from_ms,
                range.requested_to_ms,
            ))
            .map_err(|_| "invalid cache parameters")?,
        );
        Ok(Self {
            range,
            cutoff,
            offset,
            filter,
            digest,
            previous,
            counts: Default::default(),
            total: 0,
            read: 0,
            write: None,
            records: vec![],
        })
    }

    pub fn add(&mut self, event: &ObservationEvent, updated: i64) {
        let ObservationPayload::Call(call) = &event.payload else {
            return;
        };
        let a = &event.attribution;
        if self
            .filter
            .configuration_revision
            .as_ref()
            .is_some_and(|s| s != &a.configuration_revision)
            || self
                .filter
                .protocol
                .as_ref()
                .is_some_and(|p| p != &tag(&a.protocol))
            || self
                .filter
                .loading_mode
                .as_deref()
                .is_some_and(|m| Some(m) != loading_mode(call))
        {
            return;
        }
        self.digest.update(event.object_id.as_bytes());
        self.digest.update(updated.to_le_bytes());
        if self.counts.calls as usize >= self.offset
            && self.records.len() < self.range.limit as usize
        {
            self.records.push(record(event, false));
        }
        self.counts.calls += 1;
        if call.outcome != RequestOutcome::Returned {
            return;
        }
        self.counts.returned += 1;
        if let Some((read, total)) = call.usage.cache_pair() {
            self.counts.paired += 1;
            self.counts.zero_input += u32::from(total == 0);
            self.counts.estimated_pairs += u32::from(call.usage.estimated);
            self.total += u128::from(total);
            self.read += u128::from(read);
            if call.usage.cache_write_applicable {
                *self.write.get_or_insert(0) +=
                    call.usage.normalized.cache_write_tokens.unwrap_or_default() as u128;
            }
        } else {
            self.counts.missing += 1;
        }
    }

    pub fn finish(mut self, available: i64, partial: bool) -> Option<SessionCachePage> {
        let digest = |offset: usize| {
            format!(
                "{:x}",
                self.digest
                    .clone()
                    .chain_update((offset as u64).to_le_bytes())
                    .finalize()
            )
        };
        if self.previous.is_some_and(|key| key != digest(self.offset)) {
            return None;
        }
        let next = self.offset + self.records.len();
        let next_cursor = (next < self.counts.calls as usize)
            .then(|| format!("{}.{}.{}", self.cutoff, next, digest(next)));
        self.counts.cache_read = self.read.to_string();
        self.counts.cache_write = self.write.map(|w| w.to_string());
        self.counts.uncached_input =
            (self.total - self.read - self.write.unwrap_or_default()).to_string();
        self.counts.total_input = self.total.to_string();
        self.counts.hit_rate = (self.total > 0).then(|| self.read as f64 / self.total as f64);
        Some(SessionCachePage {
            from: timestamp(self.range.requested_from_ms),
            to: timestamp(self.range.requested_to_ms),
            received_before: timestamp(self.cutoff),
            available_from: timestamp(available),
            partial: partial || available > self.range.requested_from_ms,
            summary: self.counts,
            records: self.records,
            next_cursor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_diagnose_core::model_observability::{
        Attribution, EVENT_SCHEMA_VERSION, ObservationPhase, Origin, Purpose, Surface,
    };

    #[test]
    fn weighted_cache_ratio_includes_writes_and_excludes_incomplete_reports() {
        let mut filter = SessionCacheQuery {
            from: timestamp(1000),
            to: timestamp(3000),
            limit: Some(2),
            ..Default::default()
        };
        let collect = |query: &SessionCacheQuery, now, updated| {
            let mut read = SessionRead::new("call_1", query, now, false).unwrap();
            for (i, (input, cached, write, applicable)) in [
                (10, Some(90), None, false),
                (795, Some(100), Some(5), true),
                (100, None, None, false),
                (1, Some(0), None, true),
                (0, Some(0), None, false),
            ]
            .into_iter()
            .enumerate()
            {
                let mut call = CallSnapshot {
                    outcome: RequestOutcome::Returned,
                    session_link: Some("internal".into()),
                    ..Default::default()
                };
                call.usage.normalized.input_tokens = Some(input);
                call.usage.normalized.cache_read_tokens = cached;
                call.usage.normalized.cache_write_tokens = write;
                call.usage.cache_write_applicable = applicable;
                call.usage.estimated = i == 1;
                let event = ObservationEvent {
                    schema_version: EVENT_SCHEMA_VERSION,
                    event_id: format!("event_{i}"),
                    object_id: format!("call_{i}"),
                    call_id: None,
                    phase: ObservationPhase::Terminal,
                    sequence: 1,
                    started_at_ms: 1100,
                    occurred_at_ms: 1200,
                    attribution: Attribution::unresolved(
                        Purpose::Agent,
                        Surface::Agent,
                        Origin::User,
                    ),
                    payload: ObservationPayload::Call(call),
                    relation: None,
                };
                read.add(&event, updated);
            }
            read.finish(0, false)
        };
        let page = collect(&filter, 2000, 1200).unwrap();
        let s = &page.summary;
        assert_eq!(
            (
                s.calls,
                s.returned,
                s.paired,
                s.missing,
                s.zero_input,
                s.estimated_pairs
            ),
            (5, 5, 3, 2, 1, 1)
        );
        assert_eq!(s.hit_rate, Some(0.19));
        assert_eq!(s.uncached_input, "805");
        assert_eq!(s.cache_write.as_deref(), Some("5"));
        assert_eq!(page.records[0].cache_hit_rate, Some(0.9));
        assert!(!serde_json::to_string(&page).unwrap().contains("internal"));
        filter.cursor = page.next_cursor;
        let page = collect(&filter, 4000, 1200).unwrap();
        assert_eq!(page.summary.hit_rate, Some(0.19));
        assert!(
            page.records
                .iter()
                .all(|r| r.cache_hit_rate.is_none() && r.uncached_input_tokens.is_none())
        );
        assert!(collect(&filter, 4000, 1300).is_none());
        filter.cursor = page.next_cursor;
        let page = collect(&filter, 4000, 1200).unwrap();
        assert_eq!(
            page.records[0].cache_pair_status.as_deref(),
            Some("zero_input")
        );
        assert_eq!(page.records[0].cache_hit_rate, None);
        assert!(page.next_cursor.is_none());
    }
}
