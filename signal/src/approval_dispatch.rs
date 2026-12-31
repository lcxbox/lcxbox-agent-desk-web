//! Durable OSS permission-review dispatch. Each item is independently claimed
//! and charged; only a fully reviewed batch enters the existing permission
//! decision transaction. A failed reviewer produces a system-sourced denial
//! after the bounded review attempt; no device action is dispatched.

use crate::config::connection::DatabaseConnection;
use actix_web::web;
use desk_agent_protocol::ai_agent::AiAgentAsk;
use desk_agent_protocol::capability_provider::ProductSurface;
use desk_agent_protocol::computer_use::ObjectKind;
use desk_diagnose_core::ai_agent::{ai_agent_provider_registry, provider_readiness_reports};
use desk_diagnose_core::approval_review::reviewer_billed_tokens;
use desk_diagnose_core::approval_review::{ApprovalReviewCandidate, PendingRequestKind};
use desk_diagnose_core::capability_availability::{
    CapabilityAvailability, project_capability_availability,
};
use desk_diagnose_core::future::{phase, send_phase};
use desk_diagnose_core::provider_registry::ProviderRegistry;
use desk_signal_facade::model::{
    auth_context::AuthKind, connection::SharedConnectionMap, signal::RemoteDeskTypeEnum,
};

use crate::agent_approval_store::PendingPermissionReview;
use crate::agent_session_store::{
    PermissionDecisionSubject, PermissionGrantIssuanceContext, SignalAgentSessionStore,
};
use crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;

struct ReviewDeviceContext {
    connection_id: String,
    registry: ProviderRegistry,
    inventory: Vec<CapabilityAvailability>,
    readiness_revision: u64,
    unattended_policy: desk_diagnose_core::agent_approval_mode::UnattendedCapabilityPolicy,
    implicit_fresh_object_refs: Vec<desk_agent_protocol::computer_use::ObjectRef>,
}

async fn current_device_context(
    db: &DatabaseConnection,
    connections: &SharedConnectionMap,
    subject: &PendingPermissionReview,
    now: jiff::Timestamp,
) -> Option<ReviewDeviceContext> {
    if subject.kind == PendingRequestKind::Goal || subject.kind.is_turn_proposal() {
        return Some(ReviewDeviceContext {
            connection_id: String::new(),
            registry: ai_agent_provider_registry(),
            inventory: vec![],
            readiness_revision: 0,
            unattended_policy:
                desk_diagnose_core::agent_approval_mode::UnattendedCapabilityPolicy::default(),
            implicit_fresh_object_refs: vec![],
        });
    }
    if subject.kind == PendingRequestKind::Permission && subject.target_device_id.is_empty() {
        return targetless_context(db, now).await;
    }
    let connection_id = {
        let map = connections.read().await;
        let mut targets = map.values().filter(|target| {
            target.auth_context.auth_kind == AuthKind::TokenAuth
                && target.auth_context.remote_desk_type == RemoteDeskTypeEnum::Server
                && target.client_id.as_deref() == Some(subject.target_device_id.as_str())
        });
        let first = targets
            .next()
            .map(|target| target.model.connection_id.clone());
        if targets.next().is_some() {
            None
        } else {
            first
        }
    }?;
    let readiness = crate::computer_use_readiness::global_computer_use_readiness_cache()
        .get_fresh(&connection_id, now)?;
    let reports = provider_readiness_reports(&readiness.readiness).ok()?;
    let search = crate::web_search_config::read(db).await.ok()?;
    let registry = ai_agent_provider_registry().with_web_search_binding(search.binding());
    let now_unix_ms = u64::try_from(now.as_millisecond()).ok()?;
    let session = crate::command_policy::stored_session(
        db,
        &subject.conversation_id,
        &subject.owner_id,
        &subject.device_id,
    )
    .await
    .ok()
    .flatten();
    let policy = match session {
        Some(session) => crate::command_policy::current(
            db,
            connections,
            &connection_id,
            &subject.owner_id,
            &session,
            now_unix_ms,
        )
        .await
        .ok(),
        None => None,
    };
    let registry = match policy {
        Some(policy) => registry.with_command_policy(policy),
        None => registry,
    };
    let inventory = project_capability_availability(
        &registry,
        ProductSurface::OssPersonalOwner,
        now_unix_ms,
        desk_diagnose_core::capability_availability::agent_central_capability_readiness(
            search.configured(),
            true,
        ),
        reports,
    )
    .ok()?;
    let implicit_fresh_object_refs = readiness
        .readiness
        .context_references
        .iter()
        .filter(|reference| {
            matches!(
                reference.object_ref.object_kind,
                ObjectKind::BrowserSurface
                    | ObjectKind::Application
                    | ObjectKind::Range
                    | ObjectKind::Document
                    | ObjectKind::Slide
            )
        })
        .map(|reference| reference.object_ref.clone())
        .collect();
    let host_allows_commands = crate::model_provider::load(db)
        .await
        .ok()
        .is_some_and(|cfg| cfg.exec_enabled);
    Some(ReviewDeviceContext {
        connection_id,
        registry,
        inventory,
        readiness_revision: readiness.readiness.revision,
        unattended_policy: desk_diagnose_core::agent_approval_mode::UnattendedCapabilityPolicy {
            host_allows_commands,
            device_allows_unattended_commands: readiness.readiness.unattended_command_execution,
            host_allows_desktop_actions: true,
            device_allows_unattended_desktop_actions: readiness
                .readiness
                .unattended_desktop_actions,
            device_allows_unattended_output_input: readiness.readiness.unattended_output_input,
        },
        implicit_fresh_object_refs,
    })
}

/// A central web request in a personal conversation is reviewed with the same
/// central capability context as the owner's decision for it.
async fn targetless_context(
    db: &DatabaseConnection,
    now: jiff::Timestamp,
) -> Option<ReviewDeviceContext> {
    let search = crate::web_search_config::read(db).await.ok()?;
    let registry = ai_agent_provider_registry().with_web_search_binding(search.binding());
    let inventory = project_capability_availability(
        &registry,
        ProductSurface::OssPersonalOwner,
        u64::try_from(now.as_millisecond()).ok()?,
        desk_diagnose_core::capability_availability::agent_central_capability_readiness(
            search.configured(),
            false,
        ),
        Vec::new(),
    )
    .ok()?;
    Some(ReviewDeviceContext {
        connection_id: String::new(),
        registry,
        inventory,
        readiness_revision: desk_diagnose_core::web_research::CENTRAL_WEB_READINESS_REVISION,
        unattended_policy:
            desk_diagnose_core::agent_approval_mode::UnattendedCapabilityPolicy::default(),
        implicit_fresh_object_refs: vec![],
    })
}

enum UnattendedAttempt {
    Decided,
    Retryable,
    Failed,
}

async fn attempt_unattended_decision(
    db: DatabaseConnection,
    connections: web::Data<SharedConnectionMap>,
    subject: &PendingPermissionReview,
) -> UnattendedAttempt {
    if subject.owner_id.parse::<i32>().ok() != Some(SINGLE_ACCOUNT_USER_ID) {
        return UnattendedAttempt::Failed;
    }
    if subject
        .conversation_id
        .starts_with(crate::desktop_assistance::COLLABORATION_KEY_PREFIX)
        && crate::desktop_assistance::global_desktop_assistance()
            .require_live_binding(&subject.conversation_id)
            .is_err()
    {
        return UnattendedAttempt::Failed;
    }
    let now = jiff::Timestamp::now();
    let Some(device) = current_device_context(&db, connections.as_ref(), subject, now).await else {
        return UnattendedAttempt::Failed;
    };
    let policy = device.unattended_policy;
    if !(policy.device_allows_unattended_commands
        || policy.device_allows_unattended_desktop_actions
        || policy.device_allows_unattended_output_input)
    {
        return UnattendedAttempt::Failed;
    }
    let store = SignalAgentSessionStore::new(db.clone());
    let outcome = match store
        .decide_permission_request_without_review(
            PermissionDecisionSubject {
                conversation_id: &subject.conversation_id,
                actor_id: &subject.owner_id,
                device_id: &subject.device_id,
            },
            &subject.request_id,
            PermissionGrantIssuanceContext {
                surface: ProductSurface::OssPersonalOwner,
                registry: &device.registry,
                inventory: &device.inventory,
                readiness_revision: device.readiness_revision,
                now_unix_ms: u64::try_from(now.as_millisecond()).unwrap_or(0),
                implicit_fresh_object_refs: &device.implicit_fresh_object_refs,
            },
            policy,
            &desk_utils::datetime::rfc3339(now),
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            if error.retryable {
                log::debug!(
                    "[approval-executor] unattended decision deferred (retryable): request={}, conversation={}, kind={:?}, message={}",
                    subject.request_id,
                    subject.conversation_id,
                    error.kind,
                    error.message
                );
                return UnattendedAttempt::Retryable;
            }
            log::warn!(
                "[approval-executor] unattended decision rejected: request={}, conversation={}, kind={:?}, message={}",
                subject.request_id,
                subject.conversation_id,
                error.kind,
                error.message
            );
            return UnattendedAttempt::Failed;
        }
    };
    if !outcome.newly_recorded {
        return UnattendedAttempt::Decided;
    }
    if resume_permission_decision(
        db,
        store,
        connections,
        PendingPermissionReview {
            conversation_id: subject.conversation_id.clone(),
            owner_id: subject.owner_id.clone(),
            device_id: subject.device_id.clone(),
            target_device_id: subject.target_device_id.clone(),
            request_id: subject.request_id.clone(),
            kind: subject.kind,
        },
        device.connection_id,
    )
    .await
    {
        UnattendedAttempt::Decided
    } else {
        UnattendedAttempt::Failed
    }
}

pub(crate) async fn process_pending_unattended_command(
    db: DatabaseConnection,
    connections: web::Data<SharedConnectionMap>,
    subject: PendingPermissionReview,
) -> bool {
    matches!(
        attempt_unattended_decision(db, connections, &subject).await,
        UnattendedAttempt::Decided
    )
}

/// Immediately evaluates an eligible unattended collaboration proposal and
/// directly resumes execution without waiting for the 1s fallback scan.
pub(crate) async fn trigger_immediate_no_review_and_resume(
    db: DatabaseConnection,
    connections: web::Data<SharedConnectionMap>,
    subject: PendingPermissionReview,
) -> bool {
    const MAX_ATTEMPTS: usize = 6;
    for attempt in 0..MAX_ATTEMPTS {
        match attempt_unattended_decision(db.clone(), connections.clone(), &subject).await {
            UnattendedAttempt::Decided => return true,
            UnattendedAttempt::Failed => return false,
            UnattendedAttempt::Retryable if attempt + 1 < MAX_ATTEMPTS => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            UnattendedAttempt::Retryable => return false,
        }
    }
    false
}

pub async fn process_pending_permission_review(
    db: DatabaseConnection,
    connections: web::Data<SharedConnectionMap>,
    subject: PendingPermissionReview,
) -> bool {
    if subject.owner_id.parse::<i32>().ok() != Some(SINGLE_ACCOUNT_USER_ID) {
        return false;
    }
    if subject
        .conversation_id
        .starts_with(crate::desktop_assistance::COLLABORATION_KEY_PREFIX)
        && crate::desktop_assistance::global_desktop_assistance()
            .require_live_binding(&subject.conversation_id)
            .is_err()
    {
        return false;
    }
    let now = jiff::Timestamp::now();
    let Some(device) = current_device_context(&db, connections.as_ref(), &subject, now).await
    else {
        if subject.kind == PendingRequestKind::Goal {
            return send_phase(|| {
                crate::agent_approval_store::deny_goal_unavailable(
                    &db,
                    &subject.conversation_id,
                    &subject.owner_id,
                    &subject.device_id,
                    &subject.request_id,
                    u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
                    desk_diagnose_core::approval_observation::ReviewReason::Policy,
                )
            })
            .await
            .unwrap_or(false);
        }
        if subject.kind == PendingRequestKind::Directory {
            return send_phase(|| {
                crate::agent_approval_store::deny_directory_unavailable(
                    &db,
                    &subject.conversation_id,
                    &subject.owner_id,
                    &subject.device_id,
                    &subject.request_id,
                    u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
                    true,
                )
            })
            .await
            .is_ok();
        }
        return false;
    };
    let now_unix_ms = u64::try_from(now.as_millisecond()).unwrap_or(0);
    let candidates = match send_phase(|| {
        crate::agent_approval_store::prepare_permission_review_batch(
            &db,
            &subject.conversation_id,
            &subject.owner_id,
            &subject.device_id,
            &subject.request_id,
            subject.kind,
            &device.registry,
            ProductSurface::OssPersonalOwner,
            device.readiness_revision,
            now_unix_ms,
        )
    })
    .await
    {
        Ok(candidates) => candidates,
        Err(_) if subject.kind == PendingRequestKind::Goal => {
            return send_phase(|| {
                crate::agent_approval_store::deny_goal_unavailable(
                    &db,
                    &subject.conversation_id,
                    &subject.owner_id,
                    &subject.device_id,
                    &subject.request_id,
                    now_unix_ms,
                    desk_diagnose_core::approval_observation::ReviewReason::Processing,
                )
            })
            .await
            .unwrap_or(false);
        }
        Err(error) => {
            log::warn!(
                "[approval-executor] permission preparation deferred: request={}, error={error}",
                subject.request_id
            );
            return false;
        }
    };
    if candidates.is_empty() {
        return true;
    }
    let mut unstarted_failures = Vec::new();
    let mut early_outcome: Option<bool> = None;
    let mut claimed = Vec::new();
    for candidate in &candidates {
        let lease_owner = format!("oss-review-{}", uuid::Uuid::new_v4());
        let claim = match send_phase(|| {
            crate::agent_approval_store::claim_permission_review(
                &db,
                candidate,
                &device.registry,
                ProductSurface::OssPersonalOwner,
                &lease_owner,
                device.readiness_revision,
                u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
            )
        })
        .await
        {
            Ok(claim) => claim,
            Err(crate::agent_approval_store::ReviewStartError::Unavailable(reason)) => {
                if subject.kind == PendingRequestKind::Permission
                    && reason
                        == desk_diagnose_core::approval_observation::ReviewReason::Configuration
                {
                    early_outcome = Some(false);
                    break;
                }
                // An unavailable reviewer leaves the proposal to the owner.
                if subject.kind.is_turn_proposal() {
                    early_outcome = Some(true);
                    break;
                }
                if subject.kind == PendingRequestKind::Goal {
                    let denied = send_phase(|| {
                        crate::agent_approval_store::deny_goal_unavailable(
                            &db,
                            &subject.conversation_id,
                            &subject.owner_id,
                            &subject.device_id,
                            &subject.request_id,
                            u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
                            reason,
                        )
                    })
                    .await
                    .unwrap_or(false);
                    early_outcome = Some(denied);
                    break;
                }
                let (reason_code, reason_text) =
                    desk_diagnose_core::approval_review::system_review_reason(reason);
                if let desk_diagnose_core::approval_review::ApprovalSource::PermissionItem {
                    item_id,
                    ..
                } = &candidate.source
                {
                    unstarted_failures.push(
                        desk_diagnose_core::dynamic_run::SystemPermissionDecisionEvidence {
                            item_id: item_id.clone(),
                            candidate_id: Some(candidate.candidate_id.clone()),
                            reason_code: reason_code.into(),
                            reason: reason_text.into(),
                        },
                    );
                }
                continue;
            }
            Err(crate::agent_approval_store::ReviewStartError::Backend(_error)) => {
                early_outcome = Some(false);
                break;
            }
        };
        let Some(claim) = claim else {
            continue;
        };
        claimed.push((candidate, claim));
    }
    let mut all_settled = true;
    if !claimed.is_empty() {
        let responses = futures_util::future::join_all(claimed.iter().map(|(candidate, claim)| {
            desk_diagnose_core::future::boxed(|| {
                crate::approval_reviewer::call_claimed_permission_review(&db, candidate, claim)
            })
        }))
        .await;
        for ((candidate, claim), response) in claimed.iter().zip(responses) {
            if !phase(|| settle_claimed(&db, &connections, &subject, candidate, claim, response))
                .await
            {
                all_settled = false;
            }
        }
    }
    if let Some(outcome) = early_outcome {
        return outcome && all_settled;
    }
    if !all_settled {
        return false;
    }
    phase(|| finish_permission_review(db, connections, subject, candidates, unstarted_failures))
        .await
}

async fn settle_claimed(
    db: &DatabaseConnection,
    connections: &web::Data<SharedConnectionMap>,
    subject: &PendingPermissionReview,
    candidate: &ApprovalReviewCandidate,
    claim: &crate::agent_approval_store::ClaimedPermissionReview,
    response: Result<crate::approval_reviewer::ReviewerResponse, desk_agent_protocol::AgentError>,
) -> bool {
    let current_revision =
        current_device_context(db, connections.as_ref(), subject, jiff::Timestamp::now())
            .await
            .map_or(0, |device| device.readiness_revision);
    let (decision, tokens) = match &response {
        Ok(response) => (
            response.decision.as_ref(),
            reviewer_billed_tokens(response.usage),
        ),
        Err(_) => (None, None),
    };
    send_phase(|| {
        crate::agent_approval_store::settle_permission_review(
            db,
            candidate,
            &claim.lease_owner,
            claim.lease_epoch,
            decision,
            tokens,
            current_revision,
            u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
            claim.statistics.try_lock().ok().map(|value| value.clone()),
        )
    })
    .await
    .is_ok()
}

async fn finish_permission_review(
    db: DatabaseConnection,
    connections: web::Data<SharedConnectionMap>,
    subject: PendingPermissionReview,
    candidates: Vec<ApprovalReviewCandidate>,
    unstarted_failures: Vec<desk_diagnose_core::dynamic_run::SystemPermissionDecisionEvidence>,
) -> bool {
    if subject.kind == PendingRequestKind::Goal || subject.kind.is_turn_proposal() {
        return true;
    }
    if subject.kind == PendingRequestKind::Directory {
        return send_phase(|| {
            crate::agent_approval_store::deny_directory_unavailable(
                &db,
                &subject.conversation_id,
                &subject.owner_id,
                &subject.device_id,
                &subject.request_id,
                u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
                false,
            )
        })
        .await
        .is_ok();
    }
    if send_phase(|| {
        crate::agent_approval_store::permission_batch_hands_off_to_owner(
            &db,
            &subject.conversation_id,
            &subject.owner_id,
            &subject.device_id,
            &candidates,
        )
    })
    .await
    .unwrap_or(false)
    {
        log::info!(
            "[approval-executor] handing off permission request to owner after unavailable AI review: request={}",
            subject.request_id
        );
        return true;
    }
    let now = jiff::Timestamp::now();
    let Some(device) = current_device_context(&db, connections.as_ref(), &subject, now).await
    else {
        return false;
    };
    let now_unix_ms = u64::try_from(now.as_millisecond()).unwrap_or(0);
    let store = SignalAgentSessionStore::new(db.clone());
    let issued_at = desk_utils::datetime::rfc3339(now);
    let outcome = send_phase(|| {
        store.decide_permission_request_by_ai(
            PermissionDecisionSubject {
                conversation_id: &subject.conversation_id,
                actor_id: &subject.owner_id,
                device_id: &subject.device_id,
            },
            &subject.request_id,
            &candidates,
            &unstarted_failures,
            PermissionGrantIssuanceContext {
                surface: ProductSurface::OssPersonalOwner,
                registry: &device.registry,
                inventory: &device.inventory,
                readiness_revision: device.readiness_revision,
                now_unix_ms,
                implicit_fresh_object_refs: &device.implicit_fresh_object_refs,
            },
            &issued_at,
        )
    })
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            log::warn!(
                "[approval-executor] permission decision deferred: request={}, kind={:?}, retryable={}, message={}",
                subject.request_id,
                error.kind,
                error.retryable,
                error.message
            );
            return false;
        }
    };
    if !outcome.newly_recorded {
        return true;
    }
    phase(|| resume_permission_decision(db, store, connections, subject, device.connection_id))
        .await
}

async fn resume_permission_decision(
    db: DatabaseConnection,
    store: SignalAgentSessionStore,
    connections: web::Data<SharedConnectionMap>,
    subject: PendingPermissionReview,
    connection_id: String,
) -> bool {
    if !subject.device_id.is_empty() {
        match crate::agent_goal_store::wake_for_permission_decision(
            &db,
            &subject.conversation_id,
            &subject.owner_id,
            &subject.device_id,
            &subject.request_id,
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        {
            Ok(desk_diagnose_core::goal::GoalPermissionWake::NoGoal) => {}
            Ok(
                desk_diagnose_core::goal::GoalPermissionWake::Queued
                | desk_diagnose_core::goal::GoalPermissionWake::Held,
            ) => return true,
            Err(error) => {
                log::warn!("[ai-agent-goal] AI permission decision routing deferred: {error}");
                return true;
            }
        }
    }
    let snapshot = store
        .read_snapshot_for_subject(
            &subject.conversation_id,
            &subject.owner_id,
            &subject.device_id,
        )
        .await
        .ok()
        .flatten();
    let Some(snapshot) = snapshot else {
        return true;
    };
    let Some(question) =
        desk_diagnose_core::permission_resume::latest_user_requirement(&snapshot.messages)
            .map(|message| message.text.clone())
    else {
        return true;
    };
    let resume_request_id = format!("permission-resume-{}", subject.request_id);
    let ask = AiAgentAsk {
        temporary_conversation: None,
        question,
        locale: None,
        client_message_id: resume_request_id.clone(),
        conversation_id: snapshot.client_conversation_id,
        ..Default::default()
    };
    // A selected action target does not replace the targetless session subject.
    let connection_id = if subject.device_id.is_empty() {
        String::new()
    } else {
        connection_id
    };
    actix_web::rt::spawn(async move {
        crate::ai_agent_orchestrator::resume_after_permission_decision(
            connections,
            db,
            resume_request_id,
            connection_id,
            SINGLE_ACCOUNT_USER_ID,
            subject.device_id,
            subject.conversation_id,
            subject.request_id,
            ask,
        )
        .await;
    });
    true
}

#[cfg(test)]
mod tests;
