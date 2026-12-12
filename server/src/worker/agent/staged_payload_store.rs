//! Bounded worker-local staging buffer for chunked `StageComputerActionPayload` streams.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use desk_agent_protocol::computer_use::{
    ComputerActionPayloadStaged, MAX_STAGED_ACTION_CHUNK_RAW_BYTES,
    MAX_STAGED_ACTION_PAYLOAD_BYTES, StageComputerActionPayload, skill_bundle_sha256,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_STAGED_ENTRIES: usize = 16;
const MAX_TOTAL_STAGED_BYTES: usize = 64 * 1024 * 1024;
const STAGED_ENTRY_TTL: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StageKey {
    work_id: String,
    action_request_id: String,
    execution_generation: String,
    payload_sha256: String,
}

struct StagedEntry {
    total_bytes: u64,
    total_chunks: u32,
    received_bytes: usize,
    chunks: BTreeMap<u32, Vec<u8>>,
    assembled: Option<Vec<u8>>,
    updated_at: Instant,
}

impl StagedEntry {
    fn buffered_bytes(&self) -> usize {
        self.assembled
            .as_ref()
            .map_or(self.received_bytes, Vec::len)
    }
}

#[derive(Default)]
pub(crate) struct StagedPayloadStore {
    entries: Mutex<HashMap<StageKey, StagedEntry>>,
}

impl StagedPayloadStore {
    fn prune_expired(entries: &mut HashMap<StageKey, StagedEntry>, now: Instant) {
        entries.retain(|_, entry| now.duration_since(entry.updated_at) <= STAGED_ENTRY_TTL);
    }

    fn total_buffered_bytes(entries: &HashMap<StageKey, StagedEntry>) -> usize {
        entries.values().map(StagedEntry::buffered_bytes).sum()
    }

    /// Ingest one validated staging chunk; returns `ready: true` once all chunks
    /// arrive and match `total_bytes` and `payload_sha256`.
    pub(crate) fn ingest(
        &self,
        payload: &StageComputerActionPayload,
    ) -> Result<ComputerActionPayloadStaged, String> {
        payload
            .validate()
            .map_err(|err| format!("invalid staged payload chunk: {err}"))?;
        let chunk_bytes = BASE64_STANDARD
            .decode(&payload.chunk_b64)
            .map_err(|_| "invalid base64 in staged payload chunk".to_string())?;
        if chunk_bytes.is_empty() || chunk_bytes.len() > MAX_STAGED_ACTION_CHUNK_RAW_BYTES {
            return Err("staged payload chunk raw size out of bounds".into());
        }

        let key = StageKey {
            work_id: payload.work_id.clone(),
            action_request_id: payload.action_request_id.clone(),
            execution_generation: payload.execution_generation.clone(),
            payload_sha256: payload.payload_sha256.clone(),
        };

        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap();
        Self::prune_expired(&mut entries, now);

        if !entries.contains_key(&key) && entries.len() >= MAX_STAGED_ENTRIES {
            return Err("too many active staged payloads on worker".into());
        }

        let current_total = Self::total_buffered_bytes(&entries);
        if current_total
            .checked_add(chunk_bytes.len())
            .is_none_or(|sum| sum > MAX_TOTAL_STAGED_BYTES)
        {
            return Err("staged payload memory ceiling exceeded".into());
        }

        let entry = entries.entry(key.clone()).or_insert_with(|| StagedEntry {
            total_bytes: payload.total_bytes,
            total_chunks: payload.total_chunks,
            received_bytes: 0,
            chunks: BTreeMap::new(),
            assembled: None,
            updated_at: now,
        });

        if entry.total_bytes != payload.total_bytes
            || entry.total_chunks != payload.total_chunks
            || entry.assembled.is_some()
        {
            entries.remove(&key);
            return Err("conflicting staged payload header".into());
        }

        if let Some(prev) = entry.chunks.get(&payload.chunk_index) {
            if prev.as_slice() != chunk_bytes.as_slice() {
                entries.remove(&key);
                return Err("conflicting duplicate staged chunk".into());
            }
            entry.updated_at = now;
            return Ok(ComputerActionPayloadStaged {
                work_id: payload.work_id.clone(),
                action_request_id: payload.action_request_id.clone(),
                execution_generation: payload.execution_generation.clone(),
                payload_sha256: payload.payload_sha256.clone(),
                chunk_index: payload.chunk_index,
                total_chunks: payload.total_chunks,
                ready: false,
            });
        }

        let Some(next_received) =
            entry
                .received_bytes
                .checked_add(chunk_bytes.len())
                .filter(|&sum| {
                    sum as u64 <= entry.total_bytes && sum <= MAX_STAGED_ACTION_PAYLOAD_BYTES
                })
        else {
            entries.remove(&key);
            return Err("staged chunk bytes exceed declared total_bytes".to_string());
        };

        entry.received_bytes = next_received;
        entry.chunks.insert(payload.chunk_index, chunk_bytes);
        entry.updated_at = now;

        let all_chunks_present = entry.chunks.len() == entry.total_chunks as usize
            && (0..entry.total_chunks).all(|idx| entry.chunks.contains_key(&idx));
        if !all_chunks_present {
            return Ok(ComputerActionPayloadStaged {
                work_id: payload.work_id.clone(),
                action_request_id: payload.action_request_id.clone(),
                execution_generation: payload.execution_generation.clone(),
                payload_sha256: payload.payload_sha256.clone(),
                chunk_index: payload.chunk_index,
                total_chunks: payload.total_chunks,
                ready: false,
            });
        }

        if entry.received_bytes as u64 != entry.total_bytes {
            entries.remove(&key);
            return Err("assembled staged payload size does not match declared total_bytes".into());
        }
        let mut assembled = Vec::with_capacity(entry.received_bytes);
        let chunks = std::mem::take(&mut entry.chunks);
        for (_, bytes) in chunks {
            assembled.extend_from_slice(&bytes);
        }
        if skill_bundle_sha256(&assembled) != payload.payload_sha256 {
            entries.remove(&key);
            return Err("assembled staged payload SHA-256 mismatch".into());
        }
        entry.assembled = Some(assembled);
        entry.updated_at = now;

        Ok(ComputerActionPayloadStaged {
            work_id: payload.work_id.clone(),
            action_request_id: payload.action_request_id.clone(),
            execution_generation: payload.execution_generation.clone(),
            payload_sha256: payload.payload_sha256.clone(),
            chunk_index: payload.chunk_index,
            total_chunks: payload.total_chunks,
            ready: true,
        })
    }

    /// Return whether a completely assembled & digest-verified payload is currently ready.
    pub(crate) fn has_ready(
        &self,
        work_id: &str,
        action_request_id: &str,
        execution_generation: &str,
        payload_sha256: &str,
    ) -> bool {
        let mut entries = self.entries.lock().unwrap();
        Self::prune_expired(&mut entries, Instant::now());
        let key = StageKey {
            work_id: work_id.to_owned(),
            action_request_id: action_request_id.to_owned(),
            execution_generation: execution_generation.to_owned(),
            payload_sha256: payload_sha256.to_owned(),
        };
        entries
            .get(&key)
            .is_some_and(|entry| entry.assembled.is_some())
    }

    /// Consume and return the verified staged payload bound to one sealed Computer Action step.
    pub(crate) fn take_ready(
        &self,
        work_id: &str,
        action_request_id: &str,
        execution_generation: &str,
        payload_sha256: &str,
    ) -> Option<Vec<u8>> {
        let mut entries = self.entries.lock().unwrap();
        Self::prune_expired(&mut entries, Instant::now());
        let key = StageKey {
            work_id: work_id.to_owned(),
            action_request_id: action_request_id.to_owned(),
            execution_generation: execution_generation.to_owned(),
            payload_sha256: payload_sha256.to_owned(),
        };
        if !entries
            .get(&key)
            .is_some_and(|entry| entry.assembled.is_some())
        {
            return None;
        }
        entries.remove(&key).and_then(|entry| entry.assembled)
    }

    pub(crate) fn discard_generation(&self, execution_generation: &str) {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|key, _| key.execution_generation != execution_generation);
    }

    pub(crate) fn clear_all(&self) {
        self.entries.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_chunk_staging_verifies_digest_and_consumes_once() {
        let store = StagedPayloadStore::default();
        let data = b"hello-skill-bundle-payload";
        let sha = skill_bundle_sha256(data);
        let mid = data.len() / 2;

        let ack0 = store
            .ingest(&StageComputerActionPayload {
                work_id: "w1".into(),
                action_request_id: "a1".into(),
                execution_generation: "g1".into(),
                payload_sha256: sha.clone(),
                total_bytes: data.len() as u64,
                chunk_index: 0,
                total_chunks: 2,
                chunk_b64: BASE64_STANDARD.encode(&data[..mid]),
            })
            .unwrap();
        assert!(!ack0.ready);
        assert!(store.take_ready("w1", "a1", "g1", &sha).is_none());

        let ack1 = store
            .ingest(&StageComputerActionPayload {
                work_id: "w1".into(),
                action_request_id: "a1".into(),
                execution_generation: "g1".into(),
                payload_sha256: sha.clone(),
                total_bytes: data.len() as u64,
                chunk_index: 1,
                total_chunks: 2,
                chunk_b64: BASE64_STANDARD.encode(&data[mid..]),
            })
            .unwrap();
        assert!(ack1.ready);

        let taken = store.take_ready("w1", "a1", "g1", &sha).unwrap();
        assert_eq!(taken, data);
        // Single-use consume.
        assert!(store.take_ready("w1", "a1", "g1", &sha).is_none());
    }

    #[test]
    fn bad_sha256_evicts_entry_and_discard_generation_frees_buffer() {
        let store = StagedPayloadStore::default();
        let wrong_sha = "b".repeat(64);
        assert!(
            store
                .ingest(&StageComputerActionPayload {
                    work_id: "w1".into(),
                    action_request_id: "a1".into(),
                    execution_generation: "g-bad".into(),
                    payload_sha256: wrong_sha.clone(),
                    total_bytes: 4,
                    chunk_index: 0,
                    total_chunks: 1,
                    chunk_b64: BASE64_STANDARD.encode(b"abcd"),
                })
                .is_err()
        );
        assert!(store.entries.lock().unwrap().is_empty());

        let sha = skill_bundle_sha256(b"abcd");
        store
            .ingest(&StageComputerActionPayload {
                work_id: "w1".into(),
                action_request_id: "a1".into(),
                execution_generation: "g-cancel".into(),
                payload_sha256: sha.clone(),
                total_bytes: 4,
                chunk_index: 0,
                total_chunks: 1,
                chunk_b64: BASE64_STANDARD.encode(b"abcd"),
            })
            .unwrap();
        store.discard_generation("g-cancel");
        assert!(store.take_ready("w1", "a1", "g-cancel", &sha).is_none());
    }
}
