//! Best-effort model observations in an independent local SQLite database.

// The SQLite layout can change independently of serialized observation events.
const STORE_SCHEMA_VERSION: i32 = 1;

// Keep a separate warning interval at each collector boundary. A broken store
// can be retried several times per tick, including during health reporting.
macro_rules! storage_failure {
    ($operation:literal) => {
        |error: sea_orm::DbErr| {
            use std::time::{Duration, Instant};
            static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
            let mut last = LAST.lock().unwrap_or_else(|err| err.into_inner());
            if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
                *last = Some(Instant::now());
                drop(last);
                log::warn!("[model-metrics] {} failed: {error}", $operation);
            }
        }
    };
}

pub mod entity;
pub mod query;
pub mod runtime;
pub mod store;
