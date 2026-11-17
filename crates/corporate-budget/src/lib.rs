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
//! The process client (`client.rs`) is a later slice (HORO-2570 P4).

pub mod binding;
pub mod identity;
pub mod registration;
pub mod wire;
