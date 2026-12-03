//! Loopback-only, read-only HTTP layer for the Libra local dashboard
//! (ADR-0028 D1-D4, contract `docs/api/libra-local-dashboard-v1.yaml`).
//!
//! Scope: routing for the OpenAPI paths, the security middleware, static
//! assets from an embedded table, and the [`DashboardReadModel`] trait the CLI
//! implements. No ledger, daemon or domain dependency, no economics logic, and
//! no HTTP client: `hyper`/`hyper-util` are built server-side only, which the
//! egress guard asserts.

pub mod assets;
mod assets_table;
pub mod config;
mod http;
pub mod model;
mod query;
pub mod serve;
pub mod token;

pub use assets::Asset;
pub use config::{ConfigError, ServerConfig};
pub use model::{DashboardReadModel, MetricsQuery, ReadError, TaskListQuery};

#[cfg(test)]
mod tests;
