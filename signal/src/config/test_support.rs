//! Test connections use an explicit file document, including across restarts.

use super::{ConfigContext, ConfigPersistence, GlobalConfig, connection::DatabaseConnection};
use async_trait::async_trait;
use sea_orm::{ConnectOptions, DbErr};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock, Weak},
};

struct FileConfig {
    path: PathBuf,
    _directory: Option<tempfile::TempDir>,
}

#[async_trait]
impl ConfigPersistence for FileConfig {
    async fn persist(&self, config: &GlobalConfig) -> Result<std::io::Result<()>, DbErr> {
        let contents = toml::to_string(config)
            .map_err(|_| DbErr::Custom("test configuration encoding failed".into()))?;
        desk_utils::durable_file::durable_atomic_write_with_status(
            &self.path,
            contents.as_bytes(),
            desk_utils::durable_file::FileMode::Preserve,
        )
        .map_err(|_| DbErr::Custom("test configuration write failed".into()))
    }
}

async fn open(persistence: FileConfig) -> Arc<ConfigContext> {
    let mut initial = if persistence.path.exists() {
        toml::from_str(&std::fs::read_to_string(&persistence.path).unwrap()).unwrap()
    } else {
        GlobalConfig::default()
    };
    initial
        .initialize_metadata()
        .expect("valid test configuration");
    let persistence = Arc::new(persistence);
    persistence
        .persist(&initial)
        .await
        .expect("persist test settings")
        .expect("sync test settings");
    ConfigContext::new(initial, persistence).expect("test configuration context")
}

pub async fn context() -> Arc<ConfigContext> {
    let directory = tempfile::tempdir().expect("test settings directory");
    open(FileConfig {
        path: directory.path().join("config.toml"),
        _directory: Some(directory),
    })
    .await
}

fn normalize_sqlite_url(url: &str) -> String {
    let Some(rest) = url.strip_prefix("sqlite://") else {
        return url.to_owned();
    };
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    let stripped = path.strip_prefix(r"\\?\").unwrap_or(path);
    let normalized = stripped.replace('\\', "/");
    match query {
        Some(query) => format!("sqlite://{normalized}?{query}"),
        None => format!("sqlite://{normalized}"),
    }
}

pub struct Database;
impl Database {
    pub async fn connect<C: Into<ConnectOptions>>(options: C) -> Result<DatabaseConnection, DbErr> {
        let mut options = options.into();
        let raw_url = options.get_url().to_owned();
        let url = normalize_sqlite_url(&raw_url);
        if url != raw_url {
            options = ConnectOptions::new(url.clone());
        }
        if url == "sqlite::memory:" && options.get_max_connections().is_none() {
            options.max_connections(1);
        }
        let is_file_sqlite = url.starts_with("sqlite://")
            && !url.contains(":memory:")
            && !url.contains("mode=memory");
        let configuration = if let Some(path) = url.strip_prefix("sqlite://")
            && is_file_sqlite
        {
            let path = PathBuf::from(path.split('?').next().unwrap()).with_extension("config.toml");
            static CONTEXTS: OnceLock<tokio::sync::Mutex<HashMap<PathBuf, Weak<ConfigContext>>>> =
                OnceLock::new();
            let mut contexts = CONTEXTS.get_or_init(Default::default).lock().await;
            if let Some(current) = contexts.get(&path).and_then(Weak::upgrade) {
                current
            } else {
                let current = open(FileConfig {
                    path: path.clone(),
                    _directory: None,
                })
                .await;
                contexts.insert(path, Arc::downgrade(&current));
                current
            }
        } else {
            context().await
        };
        let writer = sea_orm::Database::connect(options).await?;
        let read_inner = if is_file_sqlite {
            use sea_orm::ConnectionTrait;
            writer
                .execute_unprepared(
                    "PRAGMA journal_mode = WAL;
                     PRAGMA synchronous = FULL;
                     PRAGMA foreign_keys = ON;
                     PRAGMA busy_timeout = 5000;",
                )
                .await?;
            Some(sea_orm::Database::connect(crate::db::sqlite_read_connection_options(&url)).await?)
        } else {
            None
        };
        Ok(DatabaseConnection::with_read_pool(
            writer,
            read_inner,
            configuration,
        ))
    }
}
