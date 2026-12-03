//! The read model the CLI implements (ADR-0028 D1). This crate has no ledger,
//! daemon or domain dependency, so documents cross the boundary as JSON values
//! already shaped per `docs/api/libra-local-dashboard-v1.yaml`.
//!
//! The trait is synchronous (ledger reads are blocking SQLite) and is invoked
//! on a blocking thread under a request timeout, so an implementation may
//! block but must not rely on being cancelled. Implementations must be
//! read-only: no ledger writes, no daemon spawn.
//!
//! At most `ServerConfig::max_blocking_reads` calls run at once; further
//! requests get `503 busy`. A call that outlives the request timeout is not
//! cancelled and keeps its slot until it returns, so implementations must
//! bound their own work (the CLI opens SQLite with a busy timeout). The
//! process never waits for such a call at exit (see `serve::launch`).

use serde_json::Value;

/// Failure of one read. Only `BadRequest` text reaches the client; `Internal`
/// is reported as a generic message so paths and driver errors never leak.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("internal: {0}")]
    Internal(String),
}

/// Parsed, range-checked `GET /api/v1/tasks` query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskListQuery {
    /// 1..=200, default 50.
    pub limit: u32,
    pub cursor: Option<String>,
    pub since: Option<String>,
    /// Passed through unvalidated; the model owns the `OutcomeClass` enum.
    pub outcome_class: Option<String>,
}

/// Parsed `GET /api/v1/metrics` query. Timestamps are passed through as text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetricsQuery {
    pub since: Option<String>,
    pub until: Option<String>,
}

pub trait DashboardReadModel: Send + Sync + 'static {
    /// `MetaResponse`. The server overwrites `contract`, `read_only` and
    /// `idle_exit_secs`, so a model cannot misstate them.
    fn meta(&self) -> Result<Value, ReadError>;
    fn budget(&self) -> Result<Value, ReadError>;
    fn list_tasks(&self, query: &TaskListQuery) -> Result<Value, ReadError>;
    /// `Ok(None)` is a 404.
    fn task(&self, id: &str) -> Result<Option<Value>, ReadError>;
    fn metrics(&self, query: &MetricsQuery) -> Result<Value, ReadError>;
    fn sync_status(&self) -> Result<Value, ReadError>;
}
