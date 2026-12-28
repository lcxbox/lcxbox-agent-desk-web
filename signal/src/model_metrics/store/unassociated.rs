//! Bounded unresolved facts are independent of normal observation contributions.

use super::*;
use desk_signal_facade::service::model_metrics::unassociated::UnassociatedSnapshot;
use sea_orm::QueryTrait;

use desk_signal_facade::service::model_metrics::unassociated::identity;

pub(super) struct PreparedUnassociated {
    id: String,
    is_new: bool,
    incoming: UnassociatedSnapshot,
    provider: String,
    model: String,
    purpose: String,
    surface: String,
    origin: String,
    contract: String,
    state: String,
    snapshot: String,
}

impl Store {
    pub(super) async fn association_candidates(
        &self,
        db: &impl sea_orm::ConnectionTrait,
        now: i64,
        limit: u64,
    ) -> Result<Vec<event::Model>, DbErr> {
        let aliases = compact::Entity::find()
            .select_only()
            .column(compact::Column::ObjectId)
            .filter(compact::Column::Kind.is_in(["binding", "call"]))
            .into_query();
        let operations = compact::Entity::find()
            .select_only()
            .column(compact::Column::ObjectId)
            .filter(compact::Column::Kind.eq("operation"))
            .into_query();
        event::Entity::find()
            .filter(event::Column::Applied.eq(true))
            .filter(event::Column::AssociationPending.eq(true))
            .filter(event::Column::NextAssociationAtMs.lte(now))
            .filter(event::Column::AssociationAlias.in_subquery(aliases))
            .filter(
                Condition::any()
                    .add(event::Column::RequiresOperationStart.eq(false))
                    .add(event::Column::ObjectId.in_subquery(operations)),
            )
            .order_by_asc(event::Column::NextAssociationAtMs)
            .order_by_asc(event::Column::Id)
            .limit(limit)
            .all(db)
            .await
    }

    // Keep the observed fact, missing prerequisite and optional source independent.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn prepare_unassociated(
        &self,
        txn: &DatabaseTransaction,
        row: &event::Model,
        observed: &ObservationEvent,
        now: i64,
        missing: AssociationGapKind,
        state: AssociationGapState,
        source: Option<&ObservationEvent>,
    ) -> Result<Option<PreparedUnassociated>, DbErr> {
        let id = identity(&row.object_id);
        let current = detail::Entity::find_by_id(&id).one(txn).await?;
        if current.is_none() {
            let earlier = event::Entity::find()
                .filter(event::Column::ObjectId.eq(&row.object_id))
                .filter(event::Column::Id.ne(row.id))
                .filter(event::Column::AssociationPending.eq(true))
                .one(txn)
                .await?;
            // A deleted or unretained detail remains a visible coverage gap;
            // repeated prerequisite checks must not reconstruct it.
            if row.association_pending || earlier.is_some() {
                return Ok(None);
            }
        }
        let mut incoming = UnassociatedSnapshot::new(
            id.clone(),
            observed,
            row.received_at_ms,
            now,
            missing,
            state,
            source,
        )
        .ok_or_else(|| DbErr::Custom("metrics association fact unavailable".into()))?;
        if let Some(current) = &current {
            if current.kind != "unassociated" {
                return Err(DbErr::Custom(
                    "metrics association identity conflict".into(),
                ));
            }
            let previous: UnassociatedSnapshot = decode(&current.snapshot_json)?;
            if previous.object_id != row.object_id {
                return Err(DbErr::Custom(
                    "metrics association identity conflict".into(),
                ));
            }
            incoming.received_at_ms = previous.received_at_ms.min(row.received_at_ms);
            if incoming.attribution.is_none() {
                incoming.attribution = previous.attribution.clone();
                incoming.call_id = previous.call_id.clone();
                incoming.tool_observation_id = previous.tool_observation_id.clone();
                incoming.tool = previous.tool.clone();
            } else if previous.attribution.is_some()
                && (previous.attribution != incoming.attribution
                    || previous.call_id != incoming.call_id
                    || previous.tool_observation_id != incoming.tool_observation_id)
            {
                incoming = previous.clone();
                incoming.state = AssociationGapState::Conflict;
                incoming.updated_at_ms = now;
            }
            if observed.occurred_at_ms < previous.occurred_at_ms {
                incoming.occurred_at_ms = previous.occurred_at_ms;
                incoming.phase = previous.phase.clone();
                incoming.ordinal = previous.ordinal;
                incoming.permission = previous.permission.clone();
                incoming.fact_outcome = previous.fact_outcome.clone();
            }
            if previous.state != AssociationGapState::Waiting {
                incoming.state = previous.state;
            }
            let mut comparable = incoming.clone();
            comparable.updated_at_ms = previous.updated_at_ms;
            if comparable == previous && current.outcome == tag(&incoming.state) {
                return Ok(None);
            }
        }
        let snapshot = encode(&incoming)?;
        let attrs = incoming.attribution.as_ref();
        let provider = attrs.map(|a| a.provider_id.clone()).unwrap_or_default();
        let model = attrs.map(|a| a.model_id.clone()).unwrap_or_default();
        let purpose = attrs.map(|a| tag(&a.purpose)).unwrap_or_default();
        let surface = attrs.map(|a| tag(&a.surface)).unwrap_or_default();
        let origin = attrs.map(|a| tag(&a.origin)).unwrap_or_default();
        let contract = attrs
            .map(|a| a.contract_revision.clone())
            .unwrap_or_default();
        let state = tag(&incoming.state);
        Ok(Some(PreparedUnassociated {
            id,
            is_new: current.is_none(),
            incoming,
            provider,
            model,
            purpose,
            surface,
            origin,
            contract,
            state,
            snapshot,
        }))
    }

    pub(super) async fn apply_unassociated(
        &self,
        txn: &DatabaseTransaction,
        config: &MetricsSettings,
        budget: &mut BudgetTracker,
        now: i64,
        prepared: PreparedUnassociated,
    ) -> Result<(), DbErr> {
        if prepared.is_new && !budget.try_add_detail(1, config.detail_row_budget) {
            resources::partial(txn).await?;
            return Ok(());
        }
        detail::Entity::insert(detail::ActiveModel {
            object_id: Set(prepared.id),
            call_id: Set(prepared.incoming.call_id.clone()),
            kind: Set("unassociated".into()),
            session_link: Set(None),
            provider_id: Set(prepared.provider),
            model_id: Set(prepared.model),
            purpose: Set(prepared.purpose),
            surface: Set(prepared.surface),
            origin: Set(prepared.origin),
            contract_revision: Set(prepared.contract),
            tool: Set(prepared.incoming.tool.clone()),
            outcome: Set(prepared.state),
            output: Set(None),
            duration_ms: Set(None),
            first_content_ms: Set(None),
            permission: Set(None),
            dispatched: Set(None),
            issue: Set(None),
            retention_priority: Set(2),
            correction_group_observed: Set(false),
            started_at_ms: Set(None),
            received_at_ms: Set(prepared.incoming.received_at_ms),
            updated_at_ms: Set(now),
            snapshot_json: Set(prepared.snapshot),
        })
        .on_conflict(
            OnConflict::column(detail::Column::ObjectId)
                .update_columns([
                    detail::Column::CallId,
                    detail::Column::ProviderId,
                    detail::Column::ModelId,
                    detail::Column::Purpose,
                    detail::Column::Surface,
                    detail::Column::Origin,
                    detail::Column::ContractRevision,
                    detail::Column::Tool,
                    detail::Column::Outcome,
                    detail::Column::ReceivedAtMs,
                    detail::Column::UpdatedAtMs,
                    detail::Column::SnapshotJson,
                ])
                .to_owned(),
        )
        .exec_without_returning(txn)
        .await?;
        Ok(())
    }

    pub(super) async fn finish_association(
        &self,
        txn: &DatabaseTransaction,
        row: &event::Model,
        budget: &mut BudgetTracker,
        reason: Option<&str>,
    ) -> Result<(), DbErr> {
        event::Entity::update_many()
            .set(event::ActiveModel {
                applied: Set(true),
                association_pending: Set(false),
                discarded_reason: Set(reason.map(str::to_owned)),
                ..Default::default()
            })
            .filter(event::Column::Id.eq(row.id))
            .exec(txn)
            .await?;
        if reason.is_some() {
            return Ok(());
        }
        if row.association_alias.is_none() && !row.association_pending {
            return Ok(());
        }
        let id = identity(&row.object_id);
        let Some(detail) = detail::Entity::find_by_id(&id).one(txn).await? else {
            return Ok(());
        };
        let snapshot: UnassociatedSnapshot =
            match decode::<UnassociatedSnapshot>(&detail.snapshot_json) {
                Ok(snapshot)
                    if detail.kind == "unassociated"
                        && snapshot.id == detail.object_id
                        && snapshot.object_id == row.object_id =>
                {
                    snapshot
                }
                _ => {
                    resources::partial(txn).await?;
                    return Ok(());
                }
            };
        if snapshot.state != AssociationGapState::Waiting {
            return Ok(());
        }
        let outstanding = event::Entity::find()
            .filter(event::Column::ObjectId.eq(&row.object_id))
            .filter(
                Condition::any()
                    .add(event::Column::AssociationPending.eq(true))
                    .add(event::Column::DiscardedReason.is_not_null()),
            )
            .one(txn)
            .await?;
        if outstanding.is_some() {
            return Ok(());
        }
        let removed = detail::Entity::delete_by_id(id).exec(txn).await?;
        if removed.rows_affected != 1 {
            return Err(DbErr::Custom("metrics association cleanup conflict".into()));
        }
        budget.release_detail(1);
        Ok(())
    }

    pub(super) async fn end_unassociated(
        &self,
        txn: &DatabaseTransaction,
        row: &event::Model,
        now: i64,
        state: AssociationGapState,
    ) -> Result<(), DbErr> {
        let isolated = txn.begin().await?;
        match self
            .update_unassociated_end(&isolated, row, now, state)
            .await
        {
            Ok(()) => isolated.commit().await?,
            Err(DbErr::Custom(_)) => {
                isolated.rollback().await?;
                resources::partial(txn).await?;
            }
            Err(error) => {
                isolated.rollback().await?;
                return Err(error);
            }
        }
        Ok(())
    }

    async fn update_unassociated_end(
        &self,
        txn: &DatabaseTransaction,
        row: &event::Model,
        now: i64,
        state: AssociationGapState,
    ) -> Result<(), DbErr> {
        let id = identity(&row.object_id);
        if let Some(current) = detail::Entity::find_by_id(id).one(txn).await? {
            let mut snapshot: UnassociatedSnapshot = decode(&current.snapshot_json)?;
            snapshot.state = state;
            snapshot.updated_at_ms = now;
            let encoded = encode(&snapshot)?;
            detail::Entity::update_many()
                .set(detail::ActiveModel {
                    snapshot_json: Set(encoded),
                    outcome: Set(tag(&state)),
                    updated_at_ms: Set(now),
                    ..Default::default()
                })
                .filter(detail::Column::ObjectId.eq(&current.object_id))
                .exec(txn)
                .await?;
        }
        Ok(())
    }
}
