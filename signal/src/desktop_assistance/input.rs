//! Ordinary agent conversations own execution scope. Only connection controls
//! and short-lived preview permits belong to the single-instance signal.
use super::*;
use crate::agent_session_store::{AgentSessionProjection, apply_projection_to_update};
use crate::config::ConfigConnection;
use crate::entity::agent_session;
use desk_agent_protocol::desktop_assistance::*;
use desk_diagnose_core::conversation_key::{
    derive_conversation_key, is_valid_client_conversation_id,
};
use sea_orm::{ColumnTrait, EntityTrait, ExprTrait, QueryFilter, sea_query::Expr};

type Error = DesktopAssistanceError;
pub(super) fn conflict() -> Error {
    Error::new(
        DeskErrorCode::PRECONDITION_FAILED,
        "desktop source, revision or frame changed",
    )
}
fn denied() -> Error {
    Error::new(
        DeskErrorCode::PERMISSION_ERROR,
        "active owner desktop required",
    )
}
fn internal(e: impl std::fmt::Display) -> Error {
    Error::new(DeskErrorCode::SYSTEM_ERROR, e.to_string())
}
fn key(owner: &str, device: &str, client: &str) -> Result<String, Error> {
    collaboration::check_personal_owner(owner)?;
    if device.trim().is_empty()
        || !is_valid_client_conversation_id(client)
        || is_reserved_collaboration_key(client)
    {
        return Err(denied());
    }
    Ok(derive_conversation_key(owner, device, Some(client), ""))
}

type Relation = (String, String, String);
fn relation(device: &str, controller: &str, epoch: &str) -> Relation {
    (device.to_owned(), controller.to_owned(), epoch.to_owned())
}
#[derive(Default)]
pub(super) struct DesktopState {
    active_sources: HashMap<String, Relation>,
    pub(super) generations: HashMap<Relation, u64>,
    scopes: HashMap<String, DesktopScope>,
    pub(super) controls: HashMap<Relation, (i64, bool)>,
    pub(super) permits: HashMap<String, Permit>,
    recent: HashMap<String, Vec<i64>>,
}
pub(super) struct Permit {
    root: String,
    view: DesktopControlView,
    region: Option<DesktopAssistanceFocusRegion>,
    receipt: Option<([u8; 32], SubmitDesktopAssistanceFrameResponse)>,
}
impl DesktopState {
    fn view(&self, root: &str, source: &Relation) -> DesktopControlView {
        let mut v = DesktopControlView::default();
        if let Some(scope) = self.scopes.get(root) {
            v.execution_scope = scope.execution_scope;
            v.mode_revision = scope.mode_revision;
        }
        (v.control_revision, v.paused) = self.controls.get(source).copied().unwrap_or_default();
        v
    }
    pub(super) fn check(
        &self,
        b: &CollaborationBinding,
        frame: Option<&EphemeralCollaborationFrameRef>,
        now: i64,
    ) -> Result<(), Error> {
        let source = relation(
            &b.device_id,
            &b.controller_connection_id,
            &b.connection_epoch,
        );
        let v = self.view(&b.root_conversation_id, &source);
        if v.paused
            || v.mode_revision != b.mode_revision
            || v.control_revision as u64 != b.execution_generation
            || !self.controls.contains_key(&source)
            || frame.is_some_and(|f| {
                now >= f.expires_at_unix_ms || !self.permits.contains_key(&f.observation_id)
            })
        {
            return Err(conflict());
        }
        Ok(())
    }
}

async fn persist_scope(
    db: &DatabaseConnection,
    owner: &str,
    device: &str,
    root: &str,
    scope: DesktopScope,
) -> Result<(), Error> {
    let txn = crate::db::begin_write(db, agent_session::Entity)
        .await
        .map_err(internal)?;
    let Some(row) = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(root))
        .one(&txn)
        .await
        .map_err(internal)?
    else {
        txn.rollback().await.map_err(internal)?;
        return Ok(());
    };
    if row.actor_id != owner || row.device_id != device {
        return Err(denied());
    }
    let mut session =
        desk_diagnose_core::session::PersistedAgentSession::decode_boxed_json(&row.state_json)
            .map_err(internal)?;
    if session
        .desktop_scope
        .is_some_and(|s| s.mode_revision + 1 != scope.mode_revision)
    {
        return Err(conflict());
    }
    session.desktop_scope = Some(scope);
    close_desktop_wait(&txn, &row, &mut session).await?;
    txn.commit().await.map_err(internal)
}

/// Invalidate only the decisions belonging to this input. The paused tool
/// marker must be closed with those decisions or it will keep the queue busy.
pub(crate) async fn close_desktop_wait(
    txn: &crate::config::connection::DatabaseTransaction,
    row: &agent_session::Model,
    session: &mut desk_diagnose_core::session::PersistedAgentSession,
) -> Result<(), Error> {
    use crate::entity::agent_permission_resume as resume;
    session
        .close_awaiting_permission("not executed: desktop authorization changed")
        .map_err(|e| internal(e.message))?;
    for p in &mut session.permission_requests {
        if p.input_revision == session.input_revision && p.state.can_user_decide() {
            p.state = desk_diagnose_core::dynamic_run::PermissionRequestState::Withdrawn;
        }
    }
    resume::Entity::update_many()
        .col_expr(resume::Column::State, Expr::value("superseded"))
        .col_expr(
            resume::Column::Version,
            Expr::col(resume::Column::Version).add(1),
        )
        .col_expr(
            resume::Column::UpdatedAt,
            Expr::value(desk_agent_data_store::datetime::utc_now()),
        )
        .filter(resume::Column::RunId.eq(&row.conversation_id))
        .filter(resume::Column::ActorId.eq(&row.actor_id))
        .filter(resume::Column::InputRevision.eq(session.input_revision as i64))
        .filter(resume::Column::State.eq("pending"))
        .exec(txn)
        .await
        .map_err(internal)?;
    session.version = row.version + 1;
    session.updated_at = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
    let json = session
        .encode_json_for_storage_with_version(session.version)
        .map_err(internal)?;
    let update = agent_session::Entity::update_many()
        .col_expr(agent_session::Column::StateJson, Expr::value(json))
        .col_expr(agent_session::Column::Version, Expr::value(session.version))
        .col_expr(
            agent_session::Column::UpdatedAt,
            Expr::value(desk_agent_data_store::datetime::utc_now()),
        )
        .filter(agent_session::Column::Id.eq(row.id))
        .filter(agent_session::Column::ActorId.eq(&row.actor_id))
        .filter(agent_session::Column::DeviceId.eq(&row.device_id))
        .filter(agent_session::Column::StateJson.eq(&row.state_json))
        .filter(agent_session::Column::Version.eq(row.version))
        .filter(agent_session::Column::LeaseToken.eq(row.lease_token));
    if apply_projection_to_update(update, &AgentSessionProjection::from_session(session))
        .exec(txn)
        .await
        .map_err(internal)?
        .rows_affected
        != 1
    {
        return Err(conflict());
    }
    Ok(())
}

impl OssDesktopAssistanceService {
    pub(crate) fn valid_action(&self, device: &str, b: &DesktopActionBinding) -> bool {
        let source = relation(device, &b.controller_connection_id, &b.connection_epoch);
        let state = self.state.lock().unwrap();
        let view = state.desktop.view(&b.conversation_id, &source);
        state.desktop.controls.contains_key(&source)
            && !view.paused
            && view.control_revision == b.control_revision
            && view.mode_revision == b.mode_revision
            && view.execution_scope == CollaborationExecutionScope::Executable
    }
    async fn current_view(
        &self,
        db: &DatabaseConnection,
        owner: &str,
        root: &str,
        source: &Relation,
    ) -> Result<DesktopControlView, Error> {
        let saved = crate::command_policy::stored_session(db, root, owner, &source.0)
            .await
            .map_err(|_| denied())?
            .and_then(|s| s.desktop_scope);
        let mut state = self.state.lock().unwrap();
        if let Some(scope) = saved
            && state
                .desktop
                .scopes
                .get(root)
                .is_none_or(|s| s.mode_revision < scope.mode_revision)
        {
            state.desktop.scopes.insert(root.to_owned(), scope);
        }
        state.desktop.controls.entry(source.clone()).or_default();
        Ok(state.desktop.view(root, source))
    }

    async fn verify_source(
        &self,
        connections: &SharedConnectionMap,
        source: &Relation,
        screen: bool,
    ) -> Result<DesktopObservationVerifiedPayload, Error> {
        use DesktopObservationDenyReason::*;
        if !connections
            .read()
            .await
            .get(&source.1)
            .is_some_and(|c| c.auth_context.auth_kind == AuthKind::CookieAuth)
        {
            return Err(denied());
        }
        let proof = self
            .verify_device(connections, &source.0, &source.1, &source.2)
            .await?;
        if proof.controller_connection_id != source.1
            || proof.connection_epoch != source.2
            || (!proof.allowed
                && (screen
                    || !matches!(
                        proof.reason,
                        Some(
                            NoActiveVideo
                                | MediaPaused
                                | ScreenCaptureDisabled
                                | ObservationDisabled
                                | ApplicationScopeRestricted
                        )
                    )))
        {
            return Err(denied());
        }
        {
            let mut state = self.state.lock().unwrap();
            let generation = state.desktop.generations.entry(source.clone()).or_default();
            if *generation > proof.revocation_generation {
                return Err(conflict());
            }
            *generation = proof.revocation_generation;
        }
        Ok(proof)
    }

    pub async fn control(
        &self,
        db: &DatabaseConnection,
        connections: &SharedConnectionMap,
        owner: &str,
        r: DesktopControlRequest,
    ) -> Result<DesktopControlView, Error> {
        use DesktopControlAction::*;
        let root = key(owner, &r.device_id, &r.conversation_id)?;
        let source = relation(
            &r.device_id,
            &r.controller_connection_id,
            &r.connection_epoch,
        );
        self.verify_source(connections, &source, false).await?;
        let _lock = self.control_lock.lock().await;
        let before = self.current_view(db, owner, &root, &source).await?;
        if r.action == Status {
            return Ok(before);
        }
        if (matches!(r.action, SetScope | Resume)
            && before.mode_revision != r.expected_mode_revision)
            || before.control_revision != r.expected_control_revision
        {
            return Err(conflict());
        }
        let scope_only = r.action == SetScope;
        if scope_only && before.execution_scope == r.execution_scope {
            return Ok(before);
        }
        if scope_only {
            let scope = DesktopScope {
                mode_revision: before.mode_revision + 1,
                execution_scope: r.execution_scope,
            };
            persist_scope(db, owner, &r.device_id, &root, scope).await?;
            self.state
                .lock()
                .unwrap()
                .desktop
                .scopes
                .insert(root.clone(), scope);
        } else {
            self.state.lock().unwrap().desktop.controls.insert(
                source.clone(),
                (before.control_revision + 1, r.action != Resume),
            );
        }
        let view = {
            let mut state = self.state.lock().unwrap();
            let ids: Vec<_> = state
                .observations
                .iter()
                .filter(|(id, o)| {
                    if scope_only {
                        state
                            .desktop
                            .permits
                            .get(*id)
                            .is_some_and(|p| p.root == root)
                            || o.root_conversation_id.as_deref() == Some(&r.conversation_id)
                    } else {
                        o.device_id == source.0
                            && o.controller_connection_id == source.1
                            && o.connection_epoch == source.2
                    }
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                if let Some(o) = state.observations.get_mut(&id) {
                    o.status = DesktopAssistanceStatus::Revoked;
                    o.cancel_active_calls();
                }
                state.desktop.permits.remove(&id);
                state
                    .ephemeral_frames
                    .purge_for_observation(&id, FrameReviewStatus::Expired);
            }
            state.desktop.view(&root, &source)
        };
        drop(_lock);
        if r.action != Resume {
            let binding = DesktopActionBinding {
                controller_connection_id: r.controller_connection_id,
                connection_epoch: r.connection_epoch,
                conversation_id: root,
                mode_revision: before.mode_revision,
                control_revision: before.control_revision,
            };
            let interrupt = self.interrupt(
                connections,
                &r.device_id,
                InterruptDesktopActionsPayload {
                    binding,
                    scope_only,
                },
            );
            let settle = async {
                if !scope_only {
                    self.close_invalid_waits(db, &source).await?;
                }
                Ok::<_, Error>(())
            };
            let (result, settled) = tokio::join!(interrupt, settle);
            result?;
            settled?;
        }
        Ok(view)
    }

    pub(super) async fn close_invalid_waits(
        &self,
        db: &DatabaseConnection,
        source: &Relation,
    ) -> Result<(), Error> {
        let roots: Vec<String> = {
            let mut state = self.state.lock().unwrap();
            let mut roots = Vec::new();
            state.desktop.active_sources.retain(|root, relation| {
                if relation == source {
                    roots.push(root.clone());
                    false
                } else {
                    true
                }
            });
            roots
        };
        for root in roots {
            let txn = crate::db::begin_write(db, agent_session::Entity)
                .await
                .map_err(internal)?;
            if let Some(row) = agent_session::Entity::find()
                .filter(agent_session::Column::ConversationId.eq(&root))
                .filter(agent_session::Column::DeviceId.eq(&source.0))
                .one(&txn)
                .await
                .map_err(internal)?
            {
                let mut session =
                    desk_diagnose_core::session::PersistedAgentSession::decode_boxed_json(
                        &row.state_json,
                    )
                    .map_err(internal)?;
                if session.awaiting_permission.is_some()
                    && session.desktop.as_ref().is_some_and(|d| {
                        d.controller_connection_id == source.1
                            && d.connection_epoch == source.2
                            && !self.valid_action(&source.0, &d.binding(&root))
                    })
                {
                    close_desktop_wait(&txn, &row, &mut session).await?;
                }
            }
            txn.commit().await.map_err(internal)?;
        }
        Ok(())
    }

    async fn interrupt(
        &self,
        connections: &SharedConnectionMap,
        device: &str,
        payload: InterruptDesktopActionsPayload,
    ) -> Result<(), Error> {
        let target = connections
            .read()
            .await
            .current_oss_server(device)
            .cloned()
            .ok_or_else(denied)?;
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.interrupts
            .lock()
            .unwrap()
            .insert(id.clone(), (target.model.connection_id.clone(), tx));
        let msg = desk_signal_facade::service::desktop_interrupt_frame(
            &id,
            device,
            "signal",
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            None,
            &payload,
        )
        .map_err(internal)?;
        let applied = target.send_response(None, &msg).await.is_ok()
            && matches!(tokio::time::timeout(VERIFY_TIMEOUT, rx).await, Ok(Ok(true)));
        self.interrupts.lock().unwrap().remove(&id);
        if !applied {
            return Err(Error::new(
                DeskErrorCode::TIMEOUT,
                "device interruption unconfirmed",
            ));
        }
        Ok(())
    }
    pub async fn preview(
        &self,
        db: &DatabaseConnection,
        connections: &SharedConnectionMap,
        owner: &str,
        r: DesktopPreviewRequest,
    ) -> Result<DesktopAssistanceSessionView, Error> {
        let cfg = db.config_read().await.ai_gateway.clone();
        self.preview_with_model(db, connections, owner, r, &cfg)
            .await
    }
    pub(super) async fn preview_with_model(
        &self,
        db: &DatabaseConnection,
        connections: &SharedConnectionMap,
        owner: &str,
        r: DesktopPreviewRequest,
        cfg: &ModelProviderConfig,
    ) -> Result<DesktopAssistanceSessionView, Error> {
        let root = key(owner, &r.device_id, &r.conversation_id)?;
        let source = relation(
            &r.device_id,
            &r.controller_connection_id,
            &r.connection_epoch,
        );
        let view = self.current_view(db, owner, &root, &source).await?;
        if view.paused {
            return Err(conflict());
        }
        let permit = self
            .start(
                owner,
                connections,
                cfg,
                StartDesktopAssistanceRequest {
                    device_id: r.device_id,
                    controller_connection_id: r.controller_connection_id,
                    connection_epoch: r.connection_epoch,
                    mode: DesktopAssistanceMode::AskOnce,
                    prompt: "Owner selected a desktop frame".into(),
                    input_version: 1,
                    utterance_id: None,
                },
            )
            .await?;
        let mut state = self.state.lock().unwrap();
        if state.desktop.view(&root, &source) != view {
            return Err(conflict());
        }
        let obs = state
            .observations
            .get_mut(&permit.observation_id)
            .ok_or_else(conflict)?;
        let generation = obs.source_generation;
        obs.remaining_images = 1;
        obs.lease_expires_at_unix_ms = obs.expires_at_unix_ms;
        let result = obs.view();
        let previous = state.desktop.generations.entry(source).or_default();
        if *previous > generation {
            return Err(conflict());
        }
        *previous = generation;
        state.desktop.permits.insert(
            permit.observation_id,
            Permit {
                root,
                view,
                region: None,
                receipt: None,
            },
        );
        Ok(result)
    }

    pub async fn submit_preview(
        &self,
        owner: &str,
        connections: &SharedConnectionMap,
        model: &ModelProviderConfig,
        speech: &SpeechGatewayConfig,
        r: SubmitDesktopAssistanceFrameRequest,
        jpeg: ValidatedJpegFrame,
    ) -> Result<SubmitDesktopAssistanceFrameResponse, Error> {
        use sha2::{Digest, Sha256};
        if r.frame_seq != 1
            || r.input_version != 1
            || r.input_kind != CollaborationInputKind::OwnerNewRequest
            || r.utterance_id.is_some()
            || r.request_id.len() > 256
        {
            return Err(conflict());
        }
        let digest: [u8; 32] = Sha256::new()
            .chain_update(serde_json::to_vec(&r).map_err(internal)?)
            .chain_update(&jpeg.bytes)
            .finalize()
            .into();
        let id = r.observation_id.clone();
        let region = r.user_focus_region;
        {
            let mut state = self.state.lock().unwrap();
            let now = now_unix_ms();
            prune_state(&mut state, now);
            let permit = state.desktop.permits.get(&id).ok_or_else(conflict)?;
            let obs = state.observations.get(&id).ok_or_else(conflict)?;
            if obs.owner_user_id != owner
                || obs.controller_connection_id != r.controller_connection_id
                || obs.connection_epoch != r.connection_epoch
            {
                return Err(denied());
            }
            if let Some((expected, resp)) = &permit.receipt {
                return if digest == *expected {
                    Ok(resp.clone())
                } else {
                    Err(conflict())
                };
            }
            if state.ephemeral_frames.frame_ref(&r.request_id).is_some() {
                return Err(conflict());
            }
            let device = obs.device_id.clone();
            let recent = state.desktop.recent.entry(device).or_default();
            recent.retain(|t| now - *t < 300_000);
            if recent.len() >= 10 || recent.last().is_some_and(|t| now - *t < 5_000) {
                return Err(Error::new(
                    DeskErrorCode::DESKTOP_ASSISTANCE_RATE_LIMITED,
                    "desktop frame rate limited",
                ));
            }
            recent.push(now);
        }
        let result = self
            .submit_frame(owner, connections, model, speech, r, jpeg)
            .await?;
        let mut state = self.state.lock().unwrap();
        let permit = state.desktop.permits.get_mut(&id).ok_or_else(conflict)?;
        permit.region = region;
        permit.receipt = Some((digest, result.clone()));
        Ok(result)
    }

    pub(crate) fn claim_input(
        &self,
        g: &CollaborationTurnGuard,
        input: &DesktopInput,
    ) -> Result<(), Error> {
        let mut state = self.state.lock().unwrap();
        let now = now_unix_ms();
        state.desktop.check(&g.binding, g.frame_ref.as_ref(), now)?;
        if input.frame_ref_id != g.ctx.frame_ref_id {
            return Err(conflict());
        }
        state.desktop.active_sources.insert(
            g.binding.root_conversation_id.clone(),
            relation(
                &g.binding.device_id,
                &input.controller_connection_id,
                &input.connection_epoch,
            ),
        );
        if let Some(fid) = &input.frame_ref_id {
            let claimed = state.ephemeral_frames.claim_for_ref(
                &g.binding.owner_user_id,
                &g.binding.observation_id,
                fid,
                &g.binding.request_id,
                1,
                now,
            )?;
            g.bind_image(claimed.data_url);
        }
        if let Some(id) = &input.utterance_id {
            take_utterance(&mut state, &g.binding.owner_user_id, None, id, now)?;
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn admit_desktop(
        &self,
        db: &DatabaseConnection,
        connections: &SharedConnectionMap,
        owner: &str,
        device: &str,
        root: &str,
        d: &DesktopInput,
        message: &str,
        claim: bool,
    ) -> Result<Arc<CollaborationTurnGuard>, Error> {
        let source = relation(device, &d.controller_connection_id, &d.connection_epoch);
        let proof = self
            .verify_source(connections, &source, d.frame_ref_id.is_some())
            .await?;
        let view = self.current_view(db, owner, root, &source).await?;
        if view.paused
            || view.mode_revision != d.mode_revision
            || view.control_revision != d.control_revision
            || view.execution_scope != d.execution_scope
        {
            return Err(conflict());
        }
        let now = now_unix_ms();
        let state = self.state.lock().unwrap();
        if state.desktop.view(root, &source) != view {
            return Err(conflict());
        }
        let (obs_id, frame, image, region) = if let Some(fid) = &d.frame_ref_id {
            let f = state
                .ephemeral_frames
                .frame_ref(message)
                .ok_or_else(conflict)?
                .clone();
            let p = state
                .desktop
                .permits
                .get(&f.observation_id)
                .ok_or_else(conflict)?;
            let obs = state
                .observations
                .get(&f.observation_id)
                .ok_or_else(conflict)?;
            if f.frame_ref_id != *fid
                || f.expires_at_unix_ms <= now
                || p.root != root
                || p.view != view
                || p.receipt.is_none()
                || obs.owner_user_id != owner
                || obs.device_id != device
                || obs.controller_connection_id != d.controller_connection_id
                || obs.connection_epoch != d.connection_epoch
                || obs.source_generation != proof.revocation_generation
                || obs.video_source_key != proof.video_source_key
            {
                return Err(conflict());
            }
            let region = p.region;
            let image = None;
            (f.observation_id.clone(), Some(f), image, region)
        } else {
            (source.1.clone(), None, None, None)
        };
        if let Some(uid) = &d.utterance_id {
            peek_utterance(&state, owner, None, uid, now)?;
        }
        let ctx = CollaborationAskContext {
            observation_id: obs_id.clone(),
            request_id: message.to_owned(),
            input_kind: CollaborationInputKind::OwnerNewRequest,
            mode_revision: d.mode_revision,
            frame_ref_id: d.frame_ref_id.clone(),
            user_focus_region: region,
        };
        let binding = CollaborationBinding {
            owner_user_id: owner.into(),
            device_id: device.into(),
            root_conversation_id: root.into(),
            controller_connection_id: source.1,
            connection_epoch: source.2,
            device_connection_generation: 1,
            observation_id: obs_id,
            source_generation: proof.revocation_generation,
            execution_generation: d.control_revision as u64,
            mode_revision: d.mode_revision,
            request_id: message.into(),
        };
        drop(state);
        let guard = Arc::new(CollaborationTurnGuard::new(
            ctx,
            binding,
            d.execution_scope,
            frame,
            image,
            message.into(),
            self.delivery_control,
            1,
        ));
        if claim {
            self.claim_input(&guard, d)?;
        }
        Ok(guard)
    }

    pub async fn answer_ticket(
        &self,
        db: &DatabaseConnection,
        connections: &SharedConnectionMap,
        owner: &str,
        mut r: IssueDesktopAssistanceTtsTicketRequest,
    ) -> Result<IssueDesktopAssistanceTtsTicketResponse, Error> {
        let device = r.observation_id.clone();
        let root = key(owner, &device, &r.root_conversation_id)?;
        let source = relation(&device, &r.controller_connection_id, &r.connection_epoch);
        let proof = self.verify_source(connections, &source, false).await?;
        if self.current_view(db, owner, &root, &source).await?.paused {
            return Err(conflict());
        }
        let session = crate::command_policy::stored_session(db, &root, owner, &device)
            .await
            .map_err(|_| denied())?
            .ok_or_else(denied)?;
        let msg = session
            .conversation
            .iter()
            .find(|m| {
                m.message_id == r.message_id
                    && m.is_committed_final_answer()
                    && m.safety_review_status.is_none()
                    && (r.turn_id.is_empty() || m.turn_id.as_deref() == Some(&r.turn_id))
            })
            .ok_or_else(denied)?;
        let mut filter = StreamingProseFilter::default();
        let mut event =
            desk_agent_protocol::agent_event::AgentEvent::answer(&r.message_id, 1, &msg.text);
        if !apply_streaming_prose_filter(&mut event, &mut filter) {
            return Err(denied());
        }
        let answer = event
            .answer
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(denied)?;
        r.observation_id = uuid::Uuid::new_v4().to_string();
        let expires = now_unix_ms() + 300_000;
        let obs = ActiveObservation {
            observation_id: r.observation_id.clone(),
            owner_user_id: owner.into(),
            device_id: device,
            root_conversation_id: Some(r.root_conversation_id.clone()),
            controller_connection_id: source.1,
            connection_epoch: source.2,
            source_generation: proof.revocation_generation,
            mode: DesktopAssistanceMode::AskOnce,
            prompt: String::new(),
            input_version: 1,
            frame_seq: 0,
            remaining_images: 0,
            expires_at_unix_ms: expires,
            lease_expires_at_unix_ms: expires,
            last_frame_at_unix_ms: None,
            status: DesktopAssistanceStatus::Completed,
            video_source_key: None,
            approved_answers: HashMap::from([(r.message_id.clone(), answer)]),
            last_answer_id: None,
            last_answer_text: None,
            last_answer_replays: 0,
            play_generation: r.play_generation,
            playback_revoked: false,
            playback_intervals: Vec::new(),
            active_tts_cancel: None,
            active_playback_id: None,
            active_asr_cancels: Vec::new(),
        };
        self.state
            .lock()
            .unwrap()
            .observations
            .insert(r.observation_id.clone(), obs);
        self.issue_tts_ticket(owner, &r)
    }
}
