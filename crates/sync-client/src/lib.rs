//! The opt-in metadata-sync client (ADR-0028 D6/D9, HORO-2912).
//!
//! This crate is the only network code of the sync lane. It is **off by
//! default**: nothing here runs unless the daemon's `sync_tick` calls it, and
//! that only happens when the operator enrolled and approved the field set.
//!
//! Rules enforced here (each pinned by a test):
//! - HTTPS only; plaintext `http` only to a loopback literal behind the
//!   explicit dev flag [`ClientConfig::allow_loopback_dev`];
//! - redirects are never followed (any 3xx is a failed delivery);
//! - proxies are never used (no proxy environment variable is read);
//! - every resolved address is checked against the destination deny-list at
//!   every connect, and the client connects to the checked address itself;
//! - request body at most [`MAX_REQUEST_BYTES`], response at most
//!   [`MAX_RESPONSE_BYTES`], bounded connect and total timeouts;
//! - the credential is a [`Credential`]: redacted in `Debug`, never in an
//!   error, never logged.
//!
//! No response, error or outage is allowed to affect admission: this crate
//! returns an outcome and the caller (off the hot path) decides.

mod backoff;
mod client;
mod envelope;
mod outcome;
mod policy;
mod trust;

pub use backoff::{backoff_delay, jitter_unit, BACKOFF_BASE, BACKOFF_CAP};
pub use client::{
    BlockingSyncClient, ClientConfig, ClientError, Credential, Endpoint, Lookup, LookupFuture,
    SyncClient, CONNECT_TIMEOUT, INGEST_PATH, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES,
    REQUEST_TIMEOUT,
};
pub use envelope::{
    build_batch, fit_record_count, BuiltBatch, EnvelopeError, EnvelopeInput, MAX_BATCH_RECORDS,
};
pub use outcome::{
    classify_response, BatchOutcome, PauseReason, RecordResult, RecordStatus, RetryReason,
    SentBatch,
};
pub use policy::{DenyReason, DestinationPolicy};
pub use trust::{
    canonical_pem, fingerprint_hex, parse_ca_pem, root_store, CaError, MAX_CA_CERTS,
    MAX_CA_PEM_BYTES,
};
