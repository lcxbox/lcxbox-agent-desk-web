//! Offline-only retirement of the former desktop collaboration roots.
//! Host examples provide their respective session and permission entities.
//! No current agent, usage, billing or execution receipt is deleted.

use crate::entity::{
    agent_decision_resume as decision, agent_main_request as request, agent_subagent as child,
    agent_subagent_task as task,
};
use crate::subagent_store;
use desk_diagnose_core::session::PersistedAgentSession;
use desk_diagnose_core::subagent::mailbox::TaskActor;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, sea_query::Expr,
};

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Counts {
    pub roots: u64,
    pub children: u64,
    pub requests: u64,
    pub decisions: u64,
    pub permissions: u64,
    pub unfinished_tasks: u64,
}

fn invalid() -> DbErr {
    DbErr::Custom(
        "Unresolved legacy session identity. Inspect the offline database before continuing."
            .into(),
    )
}

pub fn inspect(
    json: &str,
    conversation: &str,
    actor: &str,
    device: &str,
    root: Option<&str>,
) -> Result<Option<Box<PersistedAgentSession>>, DbErr> {
    let session = PersistedAgentSession::decode_boxed_json(json).map_err(|_| invalid())?;
    match root {
        None => {
            let Some(meta) = session.collaboration_root.as_ref() else {
                return Ok(None);
            };
            if !session.agent_role.is_main() || meta.device_id != device {
                return Err(invalid());
            }
        }
        Some(id) => {
            if session
                .agent_role
                .subagent()
                .is_none_or(|identity| identity.root_conversation_id != id)
            {
                return Err(invalid());
            }
        }
    }
    if session.conversation_id != conversation
        || session.actor_id != actor
        || session.device_id != device
    {
        return Err(invalid());
    }
    Ok(Some(session))
}

pub fn stop(session: &mut PersistedAgentSession, now: &str) -> Result<bool, DbErr> {
    use desk_diagnose_core::session::{TurnState, stop};
    if session.turn_state == TurnState::Cancelled
        && (session.main_stopped || session.agent_role.subagent().is_some())
        && session
            .terminal_error
            .as_ref()
            .is_some_and(|error| error.message == "Desktop collaboration retired")
    {
        return Ok(false);
    }
    if session.agent_role.is_main() {
        stop::stop_main_session(session, now)
    } else {
        stop::stop_subagent_session(session, now)
    }
    .map_err(|_| invalid())?;
    for request in &mut session.permission_requests {
        if request.state.can_user_decide() {
            request.state = desk_diagnose_core::dynamic_run::PermissionRequestState::Withdrawn;
        }
    }
    session.terminal_error = Some(desk_agent_protocol::AgentError {
        kind: desk_agent_protocol::AgentErrorKind::SessionUnavailable,
        message: "Desktop collaboration retired".into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    });
    session.version = session.version.checked_add(1).ok_or_else(invalid)?;
    Ok(true)
}

pub async fn linked_children(
    db: &impl ConnectionTrait,
    root: &str,
    owner: &str,
    apply: bool,
    counts: &mut Counts,
) -> Result<Vec<String>, DbErr> {
    let rows = child::Entity::find()
        .filter(child::Column::RootConversationId.eq(root))
        .all(db)
        .await?;
    let now = crate::datetime::utc_now().timestamp_millis();
    let mut children = Vec::new();
    for row in rows {
        if row.actor_id != owner {
            return Err(invalid());
        }
        let number = task::Entity::find()
            .filter(task::Column::SubagentId.eq(&row.subagent_id))
            .filter(task::Column::State.is_in(subagent_store::unfinished_states()))
            .count(db)
            .await?;
        counts.unfinished_tasks += number;
        if apply {
            if number != 0 {
                subagent_store::cancel_unfinished_on(db, &row, None, TaskActor::SourceEnded, now)
                    .await
                    .map_err(|_| invalid())?;
            }
            subagent_store::void_pending_input_on(db, &row.subagent_id, now)
                .await
                .map_err(|_| invalid())?;
        }
        children.push(row.child_conversation_id);
    }
    counts.children += children.len() as u64;
    Ok(children)
}

pub async fn settle(
    db: &impl ConnectionTrait,
    id: &str,
    actor: &str,
    apply: bool,
    counts: &mut Counts,
) -> Result<(), DbErr> {
    let now = crate::datetime::utc_now().timestamp_millis();
    let queue = sea_orm::Condition::all()
        .add(request::Column::ConversationId.eq(id))
        .add(request::Column::ActorId.eq(actor))
        .add(
            sea_orm::Condition::any()
                .add(request::Column::State.eq("queued"))
                .add(
                    sea_orm::Condition::all()
                        .add(request::Column::State.eq("activated"))
                        .add(request::Column::FirstWorkerRequestId.is_null()),
                ),
        );
    let waiting = sea_orm::Condition::all()
        .add(decision::Column::ConversationId.eq(id))
        .add(decision::Column::ActorId.eq(actor))
        .add(decision::Column::State.is_in(["pending", "started"]));
    counts.requests += request::Entity::find()
        .filter(queue.clone())
        .count(db)
        .await?;
    counts.decisions += decision::Entity::find()
        .filter(waiting.clone())
        .count(db)
        .await?;
    if apply {
        request::Entity::update_many()
            .filter(queue)
            .col_expr(request::Column::State, Expr::value("superseded"))
            .col_expr(request::Column::UpdatedAtMs, Expr::value(now))
            .exec(db)
            .await?;
        decision::Entity::update_many()
            .filter(waiting)
            .col_expr(decision::Column::State, Expr::value("superseded"))
            .col_expr(decision::Column::UpdatedAtMs, Expr::value(now))
            .exec(db)
            .await?;
    }
    Ok(())
}

/// The two hosts have different permission entities and timestamp columns.
/// Only the offline tools instantiate this adapter with their own entities.
#[macro_export]
macro_rules! retire_collaboration_cli {
    ($sessions:path,$permissions:path,$state:ident,$clock:ident $(,$pending:ident)?)=>{
        use $sessions as session;
        use $permissions as permission;
        use $crate::retire_collaboration as retirement;
        use sea_orm::{ColumnTrait,EntityTrait,QueryFilter,Database,DbErr,TransactionTrait,PaginatorTrait,ExprTrait,QueryOrder,sea_query::{Expr,Keyword}};

        #[tokio::main(flavor="current_thread")]
        async fn main()->Result<(),DbErr>{
            let apply=match std::env::args().skip(1).collect::<Vec<_>>().as_slice(){
                []=>false,
                [flag] if flag=="--apply-offline"=>true,
                _=>return Err(DbErr::Custom("Usage: retire_collaboration [--apply-offline]".into()))
            };
            let url=std::env::var("RETIRE_DATABASE_URL").map_err(|_|DbErr::Custom("Set RETIRE_DATABASE_URL to an offline database".into()))?;
            let db=Database::connect(url).await?;
            let txn=db.begin().await?;
            let now=$crate::datetime::$clock();
            let timestamp=$crate::datetime::utc_now().to_rfc3339();
            let mut counts=retirement::Counts::default();
            let mut roots=session::Entity::find().filter(session::Column::StateJson.contains("\"collaboration_root\"")).order_by_asc(session::Column::Id).paginate(&txn,64);
            while let Some(rows)=roots.fetch_and_next().await? {
                for row in rows{
                    let root=row.conversation_id.clone();
                    let owner=row.actor_id.clone();
                    if retirement::inspect(&row.state_json,&root,&owner,&row.device_id,None)?.is_none(){continue}
                    counts.roots+=1;
                    let children=retirement::linked_children(&txn,&root,&owner,apply,&mut counts).await?;
                    let mut affected=vec![(row,None)];
                    if !children.is_empty(){
                        for child in session::Entity::find().filter(session::Column::ConversationId.is_in(children)).all(&txn).await? {
                            affected.push((child,Some(root.as_str())));
                        }
                    }
                    for (row,parent) in affected{
                        let id=&row.conversation_id;
                        let Some(mut old)=retirement::inspect(&row.state_json,id,&owner,&row.device_id,parent)? else {continue};
                        retirement::settle(&txn,id,&owner,apply,&mut counts).await?;
                        let waiting=sea_orm::Condition::all().add(permission::Column::RunId.eq(id)).add(permission::Column::ActorId.eq(&owner))
                            .add(permission::Column::$state.is_in(["pending","started","awaiting_decision"]));
                        counts.permissions+=permission::Entity::find().filter(waiting.clone()).count(&txn).await?;
                        if !apply {continue}
                        permission::Entity::update_many().filter(waiting)
                            .col_expr(permission::Column::$state,Expr::value("superseded"))
                            .col_expr(permission::Column::Version,Expr::col(permission::Column::Version).add(1_i64))
                            .col_expr(permission::Column::UpdatedAt,Expr::value(now)).exec(&txn).await?;
                        if !retirement::stop(&mut old,&timestamp)?{continue}
                        let json=old.encode_json_for_storage().map_err(|_|DbErr::Custom("cannot encode archived session".into()))?;
                        let written=session::Entity::update_many().filter(session::Column::Id.eq(row.id))
                            .filter(session::Column::ActorId.eq(&owner)).filter(session::Column::DeviceId.eq(&row.device_id))
                            .filter(session::Column::Version.eq(row.version)).filter(session::Column::LeaseToken.eq(row.lease_token))
                            .filter(session::Column::StateJson.eq(&row.state_json))
                            .col_expr(session::Column::StateJson,Expr::value(json))
                            .col_expr(session::Column::TurnState,Expr::value(old.turn_state.as_str()))
                            .col_expr(session::Column::Version,Expr::value(old.version))
                            .col_expr(session::Column::LeaseToken,Expr::value(old.lease_token as i64))
                            .col_expr(session::Column::LeaseDeadline,Expr::Keyword(Keyword::Null))
                            $(.col_expr(session::Column::$pending,Expr::Keyword(Keyword::Null)))?
                            .col_expr(session::Column::HasOpenQuestion,Expr::value(false))
                            .col_expr(session::Column::HasDecisionPause,Expr::value(false))
                            .col_expr(session::Column::HasTerminalPermissionWait,Expr::value(false))
                            .col_expr(session::Column::PendingApprovalCount,Expr::value(0_i32))
                            .col_expr(session::Column::UpdatedAt,Expr::value(now)).exec(&txn).await?;
                        if written.rows_affected!=1{return Err(DbErr::Custom("concurrent change, stop all writers first".into()))}
                    }
                }
            }
            if apply {txn.commit().await?}else{txn.rollback().await?}
            println!("apply={apply} {counts:?}");
            Ok(())
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::{AgentScope, desktop_assistance::CollaborationExecutionScope};
    use desk_diagnose_core::session::CollaborationRootMeta;

    #[test]
    fn only_authoritative_roots_are_stopped_and_the_second_run_is_inert() {
        let now = "2026-01-02T00:00:00Z";
        let mut s = PersistedAgentSession::new(
            "root",
            "actor",
            "device",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            now,
        );
        s.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
        let ordinary = s.encode_json_for_storage().unwrap();
        assert!(
            inspect(&ordinary, "root", "actor", "device", None)
                .unwrap()
                .is_none()
        );
        s.collaboration_root = Some(CollaborationRootMeta {
            device_id: "device".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            mode_revision: 1,
            start_generation: 1,
            confirmed_no_review_id: None,
        });
        let old = s.encode_json_for_storage().unwrap();
        assert!(inspect(&old, "root", "other", "device", None).is_err());
        let mut root = inspect(&old, "root", "actor", "device", None)
            .unwrap()
            .unwrap();
        assert!(stop(&mut root, now).unwrap());
        assert!(root.main_stopped && root.is_collaboration_root());
        let archived = root.encode_json_for_storage().unwrap();
        let mut again = inspect(&archived, "root", "actor", "device", None)
            .unwrap()
            .unwrap();
        assert!(!stop(&mut again, now).unwrap());
        assert_eq!(again.encode_json_for_storage().unwrap(), archived);
    }
}
