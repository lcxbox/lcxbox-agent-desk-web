use super::*;

impl SignalAgentSessionStore {
    /// Recover one active session whose lease has expired without claiming a new
    /// turn. The retention sweep uses this before age deletion so a process crash
    /// cannot leave a row permanently protected as active.
    pub async fn settle_lapsed_session(
        &self,
        row: &agent_session::Model,
        now: sea_orm::prelude::DateTimeUtc,
    ) -> Result<bool, AgentError> {
        let Some(current) = agent_session::Entity::find_by_id(row.id)
            .filter(agent_session::Column::Version.eq(row.version))
            .one(&self.db)
            .await
            .map_err(|_| internal("reload lapsed agent session failed"))?
        else {
            return Ok(false);
        };
        if current.state_json != row.state_json {
            return Ok(false);
        }
        let row = &current;
        let mut session = match PersistedAgentSession::decode_json(&row.state_json) {
            Ok(session) => session,
            Err(_) => return Ok(false),
        };
        if !session.agent_role.is_main()
            || !session.turn_state.is_active()
            || matches!(
                session.trigger_origin,
                desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation
                    | desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            )
            || row.lease_deadline.is_some_and(|deadline| deadline >= now)
        {
            return Ok(false);
        }

        let now_text = now.to_rfc3339();
        let pending_wait_ends = if session.can_settle_committed_final_answer_on_recovery() {
            let protection = session.context_protection_set();
            let _ = desk_diagnose_core::conversation_attachment::model_read::release_session_reads(
                &mut session,
                &protection,
            );
            desk_diagnose_core::image_input::strip_session_images(&mut session.conversation);
            desk_diagnose_core::visual_evidence::strip_previews(&mut session.visual_evidence);
            session.terminal_error = None;
            session.finish_turn(TurnState::Idle, &now_text);
            desk_diagnose_core::model_observability::permission::PendingWaitEnds::default()
        } else {
            recover_dangling_calls(&self.db, &mut session, &now_text).await?
        };
        let txn = crate::db::begin_write(&self.db, agent_session::Entity)
            .await
            .map_err(|e| internal(format!("begin lapsed session transaction: {e}")))?;
        let Some(locked) = agent_session::Entity::find_by_id(row.id)
            .filter(agent_session::Column::Version.eq(row.version))
            .one(&txn)
            .await
            .map_err(|e| internal(format!("lock lapsed session: {e}")))?
        else {
            return Ok(false);
        };
        if locked.state_json != row.state_json {
            return Ok(false);
        }
        if locked.lease_token != row.lease_token
            || locked
                .lease_deadline
                .is_some_and(|deadline| deadline >= now)
        {
            return Ok(false);
        }
        if let Some(pause) = session
            .owner_question
            .as_ref()
            .and_then(|wait| wait.resumed_from.as_ref())
            && let Some(record) =
                desk_agent_data_store::decision_resume::find_on(&txn, pause.kind, &pause.id)
                    .await
                    .map_err(|_| internal("load owner question resume"))?
            && record.state == desk_agent_data_store::decision_resume::STARTED
            && desk_diagnose_core::future::send_phase(|| {
                desk_agent_data_store::owner_question::recover_unpublished_on(
                    &crate::schedule_store::SignalScheduleHost,
                    &txn,
                    &record,
                    now.timestamp_millis(),
                )
            })
            .await
            .map_err(|_| internal("recover owner question resume"))?
        {
            txn.commit()
                .await
                .map_err(|_| internal("commit owner question recovery"))?;
            return Ok(true);
        }
        desk_diagnose_core::future::boxed(|| {
            desk_agent_data_store::main_request::steering::reopen_preparing(&txn, &mut session)
        })
        .await
        .map_err(|e| e.into_agent_error())?;
        let recovered_goal = if session.trigger_origin
            == desk_diagnose_core::session::TriggerOrigin::GoalContinuation
        {
            let goal_row = agent_goal_run::Entity::find()
                .filter(agent_goal_run::Column::ConversationId.eq(&session.conversation_id))
                .filter(agent_goal_run::Column::Status.eq("running"))
                .one(&txn)
                .await
                .map_err(|e| internal(format!("load lapsed goal: {e}")))?
                .ok_or_else(|| internal("lapsed goal is missing"))?;
            let mut goal = crate::agent_goal_store::decode(&goal_row)
                .map_err(|e| internal(format!("decode lapsed goal: {e}")))?;
            let now_ms = u64::try_from(now.timestamp_millis())
                .map_err(|_| internal("invalid lapsed goal clock"))?;
            if goal.owner_id != session.actor_id
                || goal.device_id != session.device_id
                || goal.input_revision != session.input_revision
                || goal_row
                    .lease_deadline
                    .is_some_and(|deadline| deadline > i64::try_from(now_ms).unwrap_or(i64::MAX))
            {
                return Ok(false);
            }
            let safe_to_resume = !session.execution_state.has_unresolved_outcome()
                && !session.permission_requests.iter().any(|request| {
                    request.state
                        == desk_diagnose_core::dynamic_run::PermissionRequestState::Pending
                })
                // No proposal or directory request may still pause the turn.
                && session.decision_pause.is_none();
            let previous = (goal.state_version, goal.lease_epoch);
            goal.apply_budget_policy(
                &crate::goal_budget_policy::read(&txn)
                    .await
                    .map_err(|_| internal("load recovered goal policy"))?,
            )
            .map_err(|_| internal("invalid recovered goal policy"))?;
            goal.recover_interrupted_slice(safe_to_resume, now_ms)
                .map_err(|_| internal("invalid lapsed goal recovery"))?;
            session.last_event_seq = session
                .last_event_seq
                .checked_add(1)
                .ok_or_else(|| internal("lapsed goal event sequence exhausted"))?;
            let ledger = GoalLedgerEvent::new(
                &goal,
                AgentRunEventKind::GoalSliceSettled,
                session.last_event_seq,
                now.to_rfc3339(),
            )
            .map_err(|_| internal("invalid lapsed goal event"))?;
            Some((goal, previous, ledger))
        } else {
            None
        };
        let projection = super::AgentSessionProjection::from_session(&session);
        let new_version = row.version + 1;
        session.version = new_version;
        let state_json = session
            .encode_json_for_storage()
            .map_err(|e| internal(format!("encode lapsed agent session: {e}")))?;
        let mut update = super::apply_projection_to_update(
            agent_session::Entity::update_many()
                .col_expr(agent_session::Column::StateJson, Expr::value(state_json))
                .col_expr(agent_session::Column::Version, Expr::value(new_version))
                .col_expr(
                    agent_session::Column::LeaseDeadline,
                    Expr::value(Option::<sea_orm::prelude::DateTimeUtc>::None),
                )
                .col_expr(agent_session::Column::UpdatedAt, Expr::value(now))
                .filter(agent_session::Column::Id.eq(row.id))
                .filter(agent_session::Column::ActorId.eq(&row.actor_id))
                .filter(agent_session::Column::DeviceId.eq(&row.device_id))
                .filter(agent_session::Column::Version.eq(row.version))
                .filter(agent_session::Column::LeaseToken.eq(row.lease_token)),
            &projection,
        );
        update = match row.lease_deadline {
            Some(deadline) => update.filter(agent_session::Column::LeaseDeadline.eq(deadline)),
            None => update.filter(agent_session::Column::LeaseDeadline.is_null()),
        };
        let result = update
            .exec(&txn)
            .await
            .map_err(|e| internal(format!("settle lapsed agent session: {e}")))?;
        if result.rows_affected != 1 {
            return Ok(false);
        }
        if let Some((goal, (previous_version, previous_epoch), ledger)) = recovered_goal {
            if !crate::agent_goal_store::replace_on(
                &txn,
                &goal,
                previous_version,
                previous_epoch,
                None,
                None,
            )
            .await
            .map_err(|e| internal(format!("settle lapsed goal: {e}")))?
            {
                return Err(internal("lapsed goal changed during recovery"));
            }
            agent_run_event::ActiveModel {
                event_id: Set(ledger.event.event_id.clone()),
                run_id: Set(goal.conversation_id.clone()),
                event_seq: Set(i64::try_from(ledger.event.event_seq)
                    .map_err(|_| internal("invalid goal event sequence"))?),
                input_revision: Set(i64::try_from(goal.input_revision)
                    .map_err(|_| internal("invalid goal input revision"))?),
                kind: Set(ledger.event.kind.as_str().into()),
                correlation_id: Set(Some(goal.goal_id.clone())),
                input_seq: Set(None),
                actor_id: Set(Some(goal.owner_id.clone())),
                source_envelope_ids_json: Set("[]".into()),
                result_envelope_ids_json: Set("[]".into()),
                payload_json: Set(serde_json::to_string(&ledger)
                    .map_err(|_| internal("invalid goal event payload"))?),
                payload_schema_version: Set(i32::from(AGENT_RUN_EVENT_SCHEMA_VERSION)),
                created_at: Set(now),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(|e| internal(format!("append lapsed goal event: {e}")))?;
        }
        if let Some(identity) = session.agent_role.subagent() {
            desk_agent_data_store::agent_view_clock::bump_on(&txn, &identity.root_conversation_id)
                .await
                .map_err(|e| internal(format!("bump root view clock: {e}")))?;
        }
        txn.commit()
            .await
            .map_err(|e| internal(format!("commit lapsed session: {e}")))?;
        if !pending_wait_ends.is_empty() {
            pending_wait_ends.submit(
                desk_diagnose_core::model_observability::tool::now_ms(),
                crate::model_metrics::runtime::submit,
            );
        }
        Ok(true)
    }
}
