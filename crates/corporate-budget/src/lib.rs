//! `corporate-budget` — wire types, registration, approval identity and
//! response binding checks for the `libra.corporate-budget/0.1` enterprise
//! budget authority contract (HORO-2570, ADR-0027,
//! `docs/corporate-budget/contract.md`).
//!
//! This capability is **separate from quota observation**. It has its own
//! registration type (fixed `capability` and `trust_mode` discriminators),
//! so each loader rejects the other's files, and it never references the
//! `quota-observation` crate. The one-shot process mechanism and digest
//! helpers come from the contract-neutral `oneshot-runner` crate.
//!
//! The authority owns the pool balance. Nothing here computes company
//! remaining; [`binding`] only checks that what the connector returned is
//! internally consistent and belongs to the approved binding.
//!
//! [`client`] is the only caller of `oneshot_runner::run_one_shot` with a
//! corporate registration: it re-verifies the approved identity before every
//! spawn, bounds the call, verifies the response and classifies failures.

pub mod binding;
pub mod client;
pub mod identity;
pub mod registration;
pub mod trust;
pub mod wire;
