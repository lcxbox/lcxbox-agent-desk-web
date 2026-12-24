// One committed session per scenario. Independent pools exercise the production
// codec and each host's actual row shape, not the host's lease or claim logic.
use super::super::{agent_session, cache_row};
use desk_diagnose_core::session::PersistedAgentSession;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, EntityTrait, Schema, Set};

pub(super) struct Saved {
    writer: DatabaseConnection,
    reader: DatabaseConnection,
    _directory: tempfile::TempDir,
}

fn row(session: &PersistedAgentSession) -> agent_session::ActiveModel {
    agent_session::ActiveModel {
        id: Set(1),
        conversation_id: Set(session.conversation_id.clone()),
        actor_id: Set(session.actor_id.clone()),
        device_id: Set(session.device_id.clone()),
        conversation_schema_version: Set(Some(i32::from(session.conversation_schema_version))),
        state_json: Set(session.encode_json_for_storage().unwrap()),
        version: Set(session.version),
        lease_token: Set(i64::try_from(session.lease_token).unwrap()),
        ..cache_row(session)
    }
}

impl Saved {
    pub(super) async fn new(initial: PersistedAgentSession) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.db");
        let path_str = path.to_string_lossy();
        let normalized = path_str
            .strip_prefix(r"\\?\")
            .unwrap_or(&path_str)
            .replace('\\', "/");
        let writer = Database::connect(format!("sqlite://{normalized}?mode=rwc"))
            .await
            .unwrap();
        let schema = Schema::new(writer.get_database_backend());
        writer
            .execute(&schema.create_table_from_entity(agent_session::Entity))
            .await
            .unwrap();
        agent_session::Entity::insert(row(&initial))
            .exec(&writer)
            .await
            .unwrap();
        let reader = Database::connect(format!("sqlite://{normalized}?mode=ro"))
            .await
            .unwrap();
        Self {
            writer,
            reader,
            _directory: directory,
        }
    }

    pub(super) async fn load(&self) -> PersistedAgentSession {
        let stored = agent_session::Entity::find_by_id(1)
            .one(&self.reader)
            .await
            .unwrap()
            .unwrap();
        PersistedAgentSession::decode_json(&stored.state_json).unwrap()
    }

    pub(super) async fn save(&self, session: &PersistedAgentSession) {
        let mut updated = row(session);
        updated.created_at = sea_orm::ActiveValue::NotSet;
        agent_session::Entity::update(updated)
            .exec(&self.writer)
            .await
            .unwrap();
    }
}
