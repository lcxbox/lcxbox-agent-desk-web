//! Prepare every original source read before the caller's native CAS. Final
//! history writes reuse only those rows and this transaction's own writes.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

mod inspect;
mod write;

pub(crate) struct CaptureRequest<'a> {
    pub capture: &'a HistoryCapture<'a>,
    pub omit_policy: bool,
    pub safety_pending: bool,
}

struct Inspection {
    existing_origin: Option<origin::Model>,
    existing_conversation: Option<conversation::Model>,
    new_parts: Vec<usize>,
    /// History row key of each prepared fragment that already exists.
    existing_ids: Vec<Option<i64>>,
    runtime: Option<runtime::Model>,
    existing_binding: Option<binding::Model>,
}

struct Written {
    runtime: runtime::Model,
    /// History row key of every prepared fragment, in fragment order.
    history_ids: Vec<i64>,
    conversation: conversation::Model,
    binding: Option<binding::Model>,
}

enum Unit<'a> {
    Ready {
        capture: &'a HistoryCapture<'a>,
        prepared: Box<PreparedHistoryCapture>,
        inspected: Box<Inspection>,
        safety_pending: bool,
    },
    Gap {
        capture: &'a HistoryCapture<'a>,
        reason: &'static str,
        admission: HistoryAdmission,
    },
}

#[derive(Default)]
struct WriteState {
    runtime: Option<runtime::Model>,
    conversations: BTreeMap<String, Option<conversation::Model>>,
    bindings: BTreeMap<String, Option<binding::Model>>,
}

/// Neither serializable nor a general history-write authorization. The caller
/// holds the original actor/source fences and completes native writes first.
pub(crate) struct PendingHistoryBatch<'db, 'source> {
    db: &'db DatabaseTransaction,
    units: Vec<Unit<'source>>,
    initial: WriteState,
    policy: AgentDataPolicy,
}

pub(crate) async fn prepare_many_on<'db, 'source>(
    db: &'db DatabaseTransaction,
    captures: &[&'source HistoryCapture<'source>],
    policy: &AgentDataPolicy,
) -> Result<Box<PendingHistoryBatch<'db, 'source>>, AgentStoreError> {
    let requests = captures
        .iter()
        .map(|capture| CaptureRequest {
            capture,
            omit_policy: false,
            safety_pending: false,
        })
        .collect::<Vec<_>>();
    prepare_requests_on(db, &requests, policy).await
}

pub(crate) async fn prepare_requests_on<'db, 'source>(
    db: &'db DatabaseTransaction,
    requests: &[CaptureRequest<'source>],
    policy: &AgentDataPolicy,
) -> Result<Box<PendingHistoryBatch<'db, 'source>>, AgentStoreError> {
    let captures = requests
        .iter()
        .map(|request| request.capture)
        .collect::<Vec<_>>();
    if captures.len() > policy.limits.processing.history_capture_batch_size as usize
        || captures
            .windows(2)
            .any(|pair| pair[0].actor_id != pair[1].actor_id)
    {
        return Err(AgentStoreError::Invalid("invalid history capture batch"));
    }
    let mut units = Vec::with_capacity(captures.len());
    let mut initial = WriteState::default();
    let mut identities = BTreeSet::new();
    for request in requests {
        let capture = request.capture;
        if request.omit_policy {
            units.push(Unit::Gap {
                capture,
                reason: "omitted_policy",
                admission: HistoryAdmission::OmittedPolicy,
            });
            continue;
        }
        let prepared = match prepare_capture(capture, policy) {
            Ok(Some(value)) => Box::new(value),
            Ok(None) => {
                units.push(Unit::Gap {
                    capture,
                    reason: "omitted_policy",
                    admission: HistoryAdmission::OmittedPolicy,
                });
                continue;
            }
            Err(_) => {
                units.push(Unit::Gap {
                    capture,
                    reason: "omitted_error",
                    admission: HistoryAdmission::OmittedError,
                });
                continue;
            }
        };
        // A savepoint contains a recoverable SQL error without aborting the
        // original native transaction. It does not replace any original SELECT.
        let read = db.begin().await?;
        let inspected = match desk_diagnose_core::future::boxed(|| {
            inspect::inspect_on(&read, capture, &prepared)
        })
        .await
        {
            Ok(value) => {
                read.commit().await?;
                Box::new(value)
            }
            Err(error) => {
                read.rollback().await?;
                let (reason, admission) = omission(error);
                units.push(Unit::Gap {
                    capture,
                    reason,
                    admission,
                });
                continue;
            }
        };
        // The actor is shared by the batch; this is the origin's unique key.
        if !identities.insert((
            capture.conversation_id.to_owned(),
            capture.native_id.to_owned(),
            capture.kind,
        )) {
            return Err(AgentStoreError::Invalid(
                "duplicate native history unit in one capture batch",
            ));
        }
        if let Some(row) = &inspected.runtime {
            if initial.runtime.as_ref().is_some_and(|old| old != row) {
                return Err(AgentStoreError::Inaccessible);
            }
            initial.runtime = Some(row.clone());
        }
        if initial
            .bindings
            .get(capture.device_ref)
            .is_some_and(|original| original != &inspected.existing_binding)
        {
            return Err(AgentStoreError::Inaccessible);
        }
        initial.bindings.insert(
            capture.device_ref.into(),
            inspected.existing_binding.clone(),
        );
        if let Some(old) = initial.conversations.insert(
            capture.conversation_id.into(),
            inspected.existing_conversation.clone(),
        ) && old != inspected.existing_conversation
        {
            return Err(AgentStoreError::Inaccessible);
        }
        units.push(Unit::Ready {
            capture,
            prepared,
            inspected,
            safety_pending: request.safety_pending,
        });
    }
    Ok(Box::new(PendingHistoryBatch {
        db,
        units,
        initial,
        policy: policy.clone(),
    }))
}

impl PendingHistoryBatch<'_, '_> {
    pub(crate) async fn finalize_on(
        self: Box<Self>,
    ) -> Result<Vec<CaptureOutcome>, AgentStoreError> {
        let Self {
            db,
            units,
            initial: mut state,
            policy,
        } = *self;
        let mut outcomes = Vec::with_capacity(units.len());
        for unit in units {
            let (capture, prepared, inspected, safety_pending) = match unit {
                Unit::Gap {
                    capture,
                    reason,
                    admission,
                } => {
                    record_gap_on(db, capture, &policy, reason).await?;
                    outcomes.push(CaptureOutcome {
                        admission,
                        source_ids: Vec::new(),
                        partial: true,
                    });
                    continue;
                }
                Unit::Ready {
                    capture,
                    prepared,
                    inspected,
                    safety_pending,
                } => (capture, prepared, inspected, safety_pending),
            };
            if inspected.new_parts.is_empty() {
                let ids = inspected.existing_ids.iter().flatten().copied().collect();
                outcomes.push(admitted(*prepared, ids));
                continue;
            }
            let runtime = state
                .runtime
                .as_ref()
                .ok_or(AgentStoreError::Inaccessible)?
                .clone();
            let conversation = state
                .conversations
                .get(capture.conversation_id)
                .ok_or(AgentStoreError::Inaccessible)?
                .clone();
            let binding = state
                .bindings
                .get(capture.device_ref)
                .ok_or(AgentStoreError::Inaccessible)?
                .clone();
            let savepoint = db.begin().await?;
            let written = desk_diagnose_core::future::send_phase(|| {
                write::write_on(
                    &savepoint,
                    capture,
                    &prepared,
                    &inspected,
                    runtime,
                    conversation,
                    binding,
                    &policy,
                    safety_pending,
                )
            })
            .await;
            match written {
                Ok(written) => {
                    savepoint.commit().await?;
                    // Advance from actual successful writes only. A rolled-back
                    // unit cannot consume a generation or create a cached row.
                    state.runtime = Some(written.runtime);
                    state
                        .conversations
                        .insert(capture.conversation_id.into(), Some(written.conversation));
                    state
                        .bindings
                        .insert(capture.device_ref.into(), written.binding);

                    outcomes.push(admitted(*prepared, written.history_ids));
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    let (reason, admission) = omission(error);
                    record_gap_on(db, capture, &policy, reason).await?;
                    outcomes.push(CaptureOutcome {
                        admission,
                        source_ids: Vec::new(),
                        partial: true,
                    });
                }
            }
        }
        Ok(outcomes)
    }
}

fn admitted(prepared: PreparedHistoryCapture, history_ids: Vec<i64>) -> CaptureOutcome {
    CaptureOutcome {
        admission: if prepared.redacted {
            HistoryAdmission::Redacted
        } else {
            HistoryAdmission::Indexed
        },
        source_ids: history_ids
            .into_iter()
            .map(|id| desk_agent_protocol::ai_agent::source_ref::SourceRef::history(id).to_string())
            .collect(),
        partial: prepared.index.partial,
    }
}

fn omission(error: AdmissionFailure) -> (&'static str, HistoryAdmission) {
    match error {
        AdmissionFailure::Capacity => ("omitted_capacity", HistoryAdmission::OmittedCapacity),
        AdmissionFailure::Policy => ("omitted_policy", HistoryAdmission::OmittedPolicy),
        AdmissionFailure::Storage(error) => {
            drop(error);
            ("omitted_error", HistoryAdmission::OmittedError)
        }
    }
}
