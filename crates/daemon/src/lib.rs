//! `libra-governor-daemon` — the local long-running Governor daemon:
//! Unix-socket server, bounded reconnaissance, and Completion Contract
//! drafting.
//!
//! See `ARCHITECTURE.md` for how this fits the overall system shape:
//! Claude Code hooks/statusline talk to this daemon over the protocol
//! defined in `libra-governor-protocol`; the daemon is the only
//! component that reads the repository or writes to the ledger.

pub mod config_file;
pub mod contract;
pub mod enterprise_binding;
pub mod enterprise_budget;
pub mod enterprise_tick;
mod execution_owner;
pub mod extension_authority;
pub mod features;
pub mod gateway_authority;
pub mod host_binding;
pub mod host_runtime;
pub mod launch_gate;
pub mod legacy_executor;
pub mod log;
pub mod metered_pool;
pub mod outcome_authority_wiring;
pub mod paths;
pub mod pidfile;
pub mod recon;
pub mod server;
pub mod shared_budget;
pub mod shared_budget_file;
pub mod sync_tick;
#[cfg(feature = "trusted-principal")]
pub mod trusted_principal;
pub mod usage;

pub use server::{
    begin_gateway, bind_or_detect_running, default_admission_policy, handle_connection,
    legacy_bounded_policy, serve, serve_with_limits, serve_with_tick, serve_with_ticks,
    ConnectionLimits, DaemonConfig, DaemonError, GatewayStartup, DEFAULT_PROGRESSIVE_INTERVAL_SECS,
};

pub mod write_lock;
