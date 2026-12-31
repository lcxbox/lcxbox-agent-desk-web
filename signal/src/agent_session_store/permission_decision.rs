use super::*;

impl SignalAgentSessionStore {
    #[cfg(test)]
    /// Record a complete owner decision and mint each approved scoped grant in
    /// the same transaction. A decision never reserves a use or dispatches a tool.
    #[allow(clippy::too_many_arguments)]
    pub async fn decide_permission_request(
        &self,
        conversation_id: &str,
        actor_id: &str,
        device_id: &str,
        request_id: &str,
        decisions: Vec<desk_diagnose_core::dynamic_run::PermissionDecisionItem>,
        grant_context: PermissionGrantIssuanceContext<'_>,
        now: &str,
    ) -> Result<PermissionDecisionOutcome, AgentError> {
        self.decide_permission_request_with_expected_request(
            PermissionDecisionSubject {
                conversation_id,
                actor_id,
                device_id,
            },
            request_id,
            decisions,
            grant_context,
            now,
            None,
            None,
        )
        .await
    }

    /// Fence both new decisions and replays to the caller's displayed input or
    /// scheduled occurrence. The session CAS keeps this check atomic with grants.
    #[allow(clippy::too_many_arguments)]
    pub async fn decide_permission_request_with_expected_request(
        &self,
        subject: PermissionDecisionSubject<'_>,
        request_id: &str,
        decisions: Vec<desk_diagnose_core::dynamic_run::PermissionDecisionItem>,
        grant_context: PermissionGrantIssuanceContext<'_>,
        now: &str,
        expected_run_request_id: Option<&str>,
        stale_target: Option<desk_diagnose_core::permission_grant::StaleApprovalTarget>,
    ) -> Result<PermissionDecisionOutcome, AgentError> {
        self.decide_permission_request_with_authority(
            subject,
            request_id,
            decisions,
            grant_context,
            now,
            expected_run_request_id,
            PermissionDecisionAuthority::Owner { stale_target },
        )
        .await
    }

    /// The independent reviewer supplies immutable candidates, never owner
    /// credentials or a browser approval. Their terminal rows are rechecked in
    /// the same transaction that mints the decision, grants and resume.
    #[allow(clippy::too_many_arguments)]
    pub async fn decide_permission_request_by_ai(
        &self,
        subject: PermissionDecisionSubject<'_>,
        request_id: &str,
        candidates: &[desk_diagnose_core::approval_review::ApprovalReviewCandidate],
        unstarted_failures: &[desk_diagnose_core::dynamic_run::SystemPermissionDecisionEvidence],
        grant_context: PermissionGrantIssuanceContext<'_>,
        now: &str,
    ) -> Result<PermissionDecisionOutcome, AgentError> {
        self.decide_permission_request_with_authority(
            subject,
            request_id,
            Vec::new(),
            grant_context,
            now,
            None,
            PermissionDecisionAuthority::Ai {
                candidates,
                unstarted_failures,
            },
        )
        .await
    }

    pub(crate) async fn decide_permission_request_without_review(
        &self,
        subject: PermissionDecisionSubject<'_>,
        request_id: &str,
        context: PermissionGrantIssuanceContext<'_>,
        policy: desk_diagnose_core::agent_approval_mode::UnattendedCapabilityPolicy,
        now: &str,
    ) -> Result<PermissionDecisionOutcome, AgentError> {
        self.decide_permission_request_with_authority(
            subject,
            request_id,
            Vec::new(),
            context,
            now,
            None,
            PermissionDecisionAuthority::NoReview { policy },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn decide_permission_request_with_authority(
        &self,
        subject: PermissionDecisionSubject<'_>,
        request_id: &str,
        decisions: Vec<desk_diagnose_core::dynamic_run::PermissionDecisionItem>,
        grant_context: PermissionGrantIssuanceContext<'_>,
        now: &str,
        expected_run_request_id: Option<&str>,
        authority: PermissionDecisionAuthority<'_>,
    ) -> Result<PermissionDecisionOutcome, AgentError> {
        let PermissionDecisionSubject {
            conversation_id,
            actor_id,
            device_id,
        } = subject;
        if device_id.is_empty()
            && actor_id != crate::control_authorizer::SINGLE_ACCOUNT_USER_ID.to_string()
        {
            return Err(internal(
                "targetless permission requires the personal owner",
            ));
        }
        for _ in 0..CLAIM_ATTEMPTS {
            let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
                .await
                .map_err(|error| internal(format!("begin permission decision: {error}")))?;
            let task_expiry =
                crate::schedule_store::lock_fresh_approval_on(&txn, conversation_id, request_id)
                    .await
                    .map_err(|_| internal("scheduled approval is no longer current"))?;
            let Some(row) = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(conversation_id))
                .one(&txn)
                .await
                .map_err(|error| internal(format!("load permission decision run: {error}")))?
            else {
                txn.rollback().await.ok();
                return Err(internal("permission request run was not found"));
            };
            let mut session =
                permission_receipt::session(&row, conversation_id, actor_id, device_id)?;
            if device_id.is_empty() && !session.has_admitted_personal_input() {
                return Err(internal(
                    "targetless permission requires an admitted personal input",
                ));
            }
            permission_receipt::check_expected_request(&session, expected_run_request_id)?;
            if matches!(&authority, PermissionDecisionAuthority::Owner { .. })
                && let Some(state) =
                    permission_receipt::replay_on(&txn, &session, request_id, &decisions).await?
            {
                txn.commit()
                    .await
                    .map_err(|_| internal("read permission receipt transaction failed"))?;
                return Ok(PermissionDecisionOutcome {
                    state,
                    newly_recorded: false,
                });
            }
            crate::agent_subagent_store::lock_child_source_on(&txn, &session)
                .await
                .map_err(|_| internal("delegated permission source is unavailable"))?;
            if !crate::agent_subagent_store::check_child_action_on(&txn, &session)
                .await
                .map_err(|_| internal("delegated permission source is unavailable"))?
            {
                return Err(internal(
                    "delegated permission request is no longer current",
                ));
            }
            if !matches!(&authority, PermissionDecisionAuthority::Owner { .. })
                && session.main_stopped
            {
                return Err(internal("Automatic review source was stopped"));
            }
            if session.turn_state.is_active() {
                txn.rollback().await.ok();
                return Err(transport(
                    "permission request is still being committed; retry",
                ));
            }
            let request_index = session
                .permission_requests
                .iter()
                .position(|request| request.request_id == request_id)
                .ok_or_else(|| internal("permission request was not found"))?;
            let requested = session.permission_requests[request_index].clone();
            if !desk_diagnose_core::agent_policy::permits_permission_request(&session, &requested) {
                return Err(internal(
                    "permission request is outside the conversation authority",
                ));
            }
            let proposal = permission_receipt::requested_on(&txn, &session, request_id).await?;
            if proposal.request != requested {
                return Err(internal(
                    "permission request differs from its original event",
                ));
            }
            permission_resume::validate_permission_device_on(&txn, &session, &requested).await?;
            if !matches!(&authority, PermissionDecisionAuthority::Owner { .. })
                && !permission_resume::permission_work_current(&txn, &session, &requested).await?
            {
                return Err(internal("subscription work is unavailable"));
            }

            let reviewed = match &authority {
                PermissionDecisionAuthority::Owner { .. }
                | PermissionDecisionAuthority::NoReview { .. } => None,
                PermissionDecisionAuthority::Ai {
                    candidates,
                    unstarted_failures,
                } => Some(
                    desk_diagnose_core::future::boxed(|| {
                        crate::agent_approval_store::reviewed_permission_batch_on(
                            &txn,
                            &session,
                            &requested,
                            candidates,
                            unstarted_failures,
                            grant_context.registry,
                            grant_context.surface,
                            grant_context.readiness_revision,
                            grant_context.now_unix_ms,
                        )
                    })
                    .await
                    .map_err(|_| internal("AI permission reviews are no longer current"))?,
                ),
            };
            let no_review_preference =
                if matches!(&authority, PermissionDecisionAuthority::NoReview { .. }) {
                    crate::agent_approval_store::preference_for_session_on(&txn, &session)
                        .await
                        .map_err(|_| internal("unattended command mode is unavailable"))?
                } else {
                    None
                };
            let event_seq = session
                .last_event_seq
                .checked_add(1)
                .ok_or_else(|| internal("permission decision event sequence exhausted"))?;
            let decision_event_id = stable_event_id(
                "permission-decision",
                &format!("{}:{}:{}", session.conversation_id, event_seq, request_id),
            );
            if session.desktop.as_ref().is_some_and(|d| {
                !crate::desktop_assistance::global_desktop_assistance()
                    .valid_action(&session.device_id, &d.binding(&session.conversation_id))
            }) {
                return Err(internal("desktop permission origin changed"));
            }
            if session
                .collaboration_execution_scope()
                .is_some_and(|scope| {
                    !desk_diagnose_core::collaboration_scope::allows_permission_candidates(scope)
                })
            {
                txn.rollback().await.ok();
                return Err(internal(
                    "collaboration explain_only session cannot decide permission requests",
                ));
            }
            if session.is_collaboration_root()
                && let Some(meta) = session.collaboration_root.as_ref()
            {
                let live_binding = crate::desktop_assistance::global_desktop_assistance()
                    .require_live_binding(&session.conversation_id)
                    .map_err(|err| match err {
                        crate::desktop_assistance::DesktopAssistanceError::Coded(_, msg) => {
                            internal(msg)
                        }
                    })?;
                if !desk_diagnose_core::collaboration_scope::can_dispatch_for_mode_revision(
                    live_binding.mode_revision,
                    meta.mode_revision,
                ) {
                    txn.rollback().await.ok();
                    return Err(internal(
                        "collaboration mode revision changed before permission decision",
                    ));
                }
            }
            let (mut decision_items, mut decision_source) = match &authority {
                PermissionDecisionAuthority::Owner { .. } => (
                    decisions.clone(),
                    desk_diagnose_core::dynamic_run::PermissionDecisionSource::UserDecision,
                ),
                PermissionDecisionAuthority::NoReview { policy } => {
                    let commands_enabled =
                        desk_diagnose_core::future::boxed(|| crate::model_provider::load(&txn))
                            .await
                            .map_err(|_| internal("unattended command host switch is unavailable"))?
                            .exec_enabled;
                    let effective_policy =
                        desk_diagnose_core::agent_approval_mode::UnattendedCapabilityPolicy {
                            host_allows_commands: commands_enabled && policy.host_allows_commands,
                            ..*policy
                        };
                    let device = permission_device_id(&session, &requested);
                    no_review_preference
                        .as_ref()
                        .and_then(|preference| {
                            preference.unattended_decision(
                                &session,
                                &proposal,
                                device,
                                effective_policy,
                                decision_event_id.clone(),
                            )
                        })
                        .ok_or_else(|| internal("unattended action mode is no longer current"))?
                }
                PermissionDecisionAuthority::Ai { .. } => {
                    let batch = reviewed
                        .as_ref()
                        .ok_or_else(|| internal("AI review batch is missing"))?;
                    (batch.decisions.clone(), batch.source.clone())
                }
            };
            let request = &mut session.permission_requests[request_index];
            if request.input_revision != session.input_revision {
                txn.rollback().await.ok();
                return Err(internal("permission request needs revalidation"));
            }
            let request_input_revision = request.input_revision;
            let original_reads = if permission_device_id(&session, &requested).is_empty()
                || desk_diagnose_core::permission_grant::requires_original_read_context(
                    &requested,
                    &decision_items,
                ) {
                desk_diagnose_core::future::boxed(|| {
                    crate::agent_run_event_store::input_context::original_on(&txn, &session)
                })
                .await?
            } else {
                None
            };
            let stale_target = match &authority {
                PermissionDecisionAuthority::Owner { stale_target } => *stale_target,
                _ => None,
            };
            if let Some(stale) = stale_target
                && desk_diagnose_core::permission_grant::record_stale_target_decision(
                    &mut decision_items,
                    &mut decision_source,
                    stale,
                )
            {
                log::info!(
                    "[ai-agent] owner approval of permission request {request_id} recorded as a system refusal: its device target is no longer current ({stale:?})"
                );
            }
            // A stale target issues nothing: the decision is a refusal either way.
            // Unattended grants are compiled and bound together via
            // `build_no_review_permission_grants` once the decision event exists.
            let mut grants = if matches!(&authority, PermissionDecisionAuthority::NoReview { .. }) {
                Vec::new()
            } else {
                match if stale_target.is_some() {
                    Ok(Vec::new())
                } else {
                    build_permission_grants(
                        &session,
                        &requested,
                        &decision_items,
                        &grant_context,
                        original_reads.as_ref(),
                    )
                } {
                    Ok(grants) => grants,
                    Err(error)
                        if desk_diagnose_core::permission_grant::apply_automatic_grant_failure(
                            &mut decision_items,
                            &mut decision_source,
                            &error,
                        ) =>
                    {
                        Vec::new()
                    }
                    Err(error)
                        if matches!(authority, PermissionDecisionAuthority::Owner { .. })
                            && desk_diagnose_core::permission_grant::record_outdated_owner_approval(
                                &mut decision_items,
                                &mut decision_source,
                                &error,
                            ) =>
                    {
                        log::info!(
                            "[ai-agent] owner approval of permission request {request_id} recorded as a system refusal: {}",
                            error.message
                        );
                        Vec::new()
                    }
                    Err(error) => {
                        return Err(error);
                    }
                }
            };
            let resulting_state = session.permission_requests[request_index]
                .apply_user_decision(&decision_items)
                .map_err(|error| internal(format!("invalid permission decision: {error}")))?;
            session.last_event_seq = event_seq;
            session.updated_at = now.to_string();
            let event = desk_diagnose_core::dynamic_run::PermissionDecidedEvent {
                event: desk_diagnose_core::dynamic_run::AgentRunEvent {
                    schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                    event_id: decision_event_id,
                    run_id: session.conversation_id.clone(),
                    event_seq: session.last_event_seq,
                    input_revision: request_input_revision,
                    kind: desk_diagnose_core::dynamic_run::AgentRunEventKind::PermissionDecided,
                    correlation_id: Some(request_id.to_string()),
                    source_envelope_ids: Vec::new(),
                    result_envelope_ids: Vec::new(),
                    created_at: now.to_string(),
                },
                request_id: request_id.to_string(),
                request_input_revision,
                resulting_state,
                items: decision_items.clone(),
                decision_source,
            };
            event
                .validate()
                .map_err(|error| internal(format!("invalid permission decision event: {error}")))?;
            session
                .record_permission_decision(&event)
                .map_err(|error| {
                    internal(format!("invalid permission decision projection: {error}"))
                })?;
            if let Some(batch) = reviewed.as_ref()
                && matches!(
                    &event.decision_source,
                    desk_diagnose_core::dynamic_run::PermissionDecisionSource::AutomaticReview { .. }
                )
            {
                desk_diagnose_core::permission_grant::bind_ai_permission_grants(
                    &session,
                    &requested,
                    &event,
                    &batch.delegation,
                    batch
                        .goal_binding
                        .as_ref()
                        .map(|(id, revision)| (id.as_str(), *revision)),
                    grant_context.now_unix_ms,
                    &mut grants,
                )?;
            }
            if let Some(review) = task_expiry {
                review
                    .constrain(&session, &requested, &mut grants)
                    .map_err(|_| internal("approval exceeds the scheduled task ceiling"))?;
            }

            if let Some(preference) = &no_review_preference {
                grants = desk_diagnose_core::permission_grant::build_no_review_permission_grants(
                    &session,
                    &requested,
                    &decision_items,
                    &grant_context,
                    original_reads.as_ref(),
                    preference,
                    &event,
                )?;
            }
            // A grouped request issues its grants only with the decision that
            // settles its group; until then the grants above only validated
            // this decision.
            let members =
                match desk_diagnose_core::permission_grant::group_issuance(&session, request_id) {
                    desk_diagnose_core::permission_grant::GroupIssuance::Lone => None,
                    desk_diagnose_core::permission_grant::GroupIssuance::Deferred => {
                        grants.clear();
                        None
                    }
                    desk_diagnose_core::permission_grant::GroupIssuance::Settles(members) => {
                        Some(members.into_iter().cloned().collect::<Vec<_>>())
                    }
                };
            if let Some(members) = members {
                grants.extend(
                    group_grants::settlement_grants_on(
                        &txn,
                        &session,
                        request_id,
                        &members,
                        &grant_context,
                    )
                    .await?,
                );
            }

            let projection = super::AgentSessionProjection::from_session(&session);
            let old_version = row.version;
            let new_version = old_version + 1;
            session.version = new_version;
            let state_json = session
                .encode_json_for_storage()
                .map_err(|error| internal(format!("encode permission decision run: {error}")))?;
            let result = super::apply_projection_to_update(
                agent_session::Entity::update_many()
                    .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                    .col_expr(agent_session::Column::Version, Expr::value(new_version))
                    .col_expr(agent_session::Column::UpdatedAt, Expr::value(now_from(now)))
                    .filter(agent_session::Column::Id.eq(row.id))
                    .filter(agent_session::Column::Version.eq(old_version)),
                &projection,
            )
            .exec(&txn)
            .await
            .map_err(|error| internal(format!("save permission decision: {error}")))?;
            if result.rows_affected != 1 {
                txn.rollback().await.ok();
                continue;
            }
            let unclaimed_observations = if matches!(
                event.decision_source,
                desk_diagnose_core::dynamic_run::PermissionDecisionSource::SystemDecision { .. }
                    | desk_diagnose_core::dynamic_run::PermissionDecisionSource::AutomaticReview { .. }
            ) {
                match txn.begin().await {
                    Ok(observer) => {
                        let values = crate::approval_metrics::unavailable_on(
                            &observer,
                            &session,
                            &requested,
                            &event,
                            now_from(now).timestamp_millis(),
                        )
                        .await;
                        let _ = observer.rollback().await;
                        values
                    }
                    Err(_) => vec![],
                }
            } else {
                vec![]
            };
            agent_run_event::ActiveModel {
                approval_statistics_at_ms: Set((!unclaimed_observations.is_empty())
                    .then_some(now_from(now).timestamp_millis())),
                approval_statistics_json: Set((!unclaimed_observations.is_empty())
                    .then(|| serde_json::to_string(&unclaimed_observations).ok())
                    .flatten()),
                event_id: Set(event.event.event_id.clone()),
                run_id: Set(event.event.run_id.clone()),
                event_seq: Set(i64::try_from(event.event.event_seq)
                    .map_err(|_| internal("permission decision sequence exceeds SQLite range"))?),
                input_revision: Set(i64::try_from(event.event.input_revision)
                    .map_err(|_| internal("permission decision revision exceeds SQLite range"))?),
                kind: Set(event.event.kind.as_str().into()),
                correlation_id: Set(event.event.correlation_id.clone()),
                input_seq: Set(None),
                actor_id: Set(Some(actor_id.to_string())),
                source_envelope_ids_json: Set("[]".into()),
                result_envelope_ids_json: Set("[]".into()),
                payload_json: Set(serde_json::to_string(&event).map_err(|error| {
                    internal(format!("encode permission decision event: {error}"))
                })?),
                payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
                created_at: Set(now_from(now)),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(|error| internal(format!("append permission decision event: {error}")))?;
            for grant in grants {
                grant
                    .validate()
                    .map_err(|error| internal(format!("invalid issued grant: {error}")))?;
                agent_capability_grant::ActiveModel {
                    grant_id: Set(grant.grant_id.clone()),
                    actor_id: Set(grant.actor_id.clone()),
                    run_id: Set(grant.run_id.clone()),
                    provider_id: Set(grant.provider_id.clone()),
                    tool_name: Set(grant.tool_name.clone()),
                    status: Set(crate::capability_grant_store::GRANT_STATUS_ACTIVE.into()),
                    remaining_uses: Set(i32::try_from(grant.remaining_uses)
                        .map_err(|_| internal("grant uses exceed SQLite range"))?),
                    issued_payload_json: Set(serde_json::to_string(&grant)
                        .map_err(|error| internal(format!("encode issued grant: {error}")))?),
                    payload_json: Set(serde_json::to_string(&grant)
                        .map_err(|error| internal(format!("encode issued grant: {error}")))?),
                    payload_schema_version: Set(i32::from(CAPABILITY_GRANT_SCHEMA_VERSION)),
                    version: Set(1),
                    created_at: Set(now_from(now)),
                    updated_at: Set(now_from(now)),
                    ..Default::default()
                }
                .insert(&txn)
                .await
                .map_err(|error| internal(format!("insert issued grant: {error}")))?;
            }
            permission_resume::insert_pending(&txn, &session, &event).await?;
            if let Some(identity) = session.agent_role.subagent() {
                desk_agent_data_store::agent_view_clock::bump_on(
                    &txn,
                    &identity.root_conversation_id,
                )
                .await
                .map_err(|error| internal(format!("bump root view clock: {error}")))?;
            }
            txn.commit()
                .await
                .map_err(|error| internal(format!("commit permission decision: {error}")))?;
            for observation in &unclaimed_observations {
                crate::approval_metrics::submit(
                    observation,
                    desk_diagnose_core::model_observability::ObservationPhase::Completed,
                    2,
                    now_from(now).timestamp_millis(),
                );
            }
            let requested_at_ms = desk_utils::datetime::parse_rfc3339(&requested.created_at)
                .ok()
                .map(desk_utils::datetime::unix_millis);
            desk_diagnose_core::model_observability::permission::decided_with_requested_at(
                &event,
                requested_at_ms,
                now_from(now).timestamp_millis(),
                crate::model_metrics::runtime::submit,
            );
            return Ok(PermissionDecisionOutcome {
                state: resulting_state,
                newly_recorded: true,
            });
        }
        Err(transport("permission decision conflicted; retry"))
    }
}
