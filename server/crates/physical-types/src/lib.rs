//! Shared types for the physical-tools server and its clients.
//!
//! This crate is the contract. Rust is the source of truth; `schemars` derives a JSON Schema from these types so
//! the Swift (iOS) and TypeScript (web) clients are generated, never hand-copied (see
//! `physical-tools/server-v0-defaults.md`). It has no I/O and no async: types, state-machine rules and tests only.
//!
//! Layers, kept apart on purpose (the "no thread migrations" rule):
//! - [`event`]: what is **stored**. Append-only; a stored row is never rewritten.
//! - the domain types ([`device`], [`filament`], [`printing`], [`permissions`]): what the server works with.
//! - [`api`]: what a **client sees**, per API version. Version differences live here, not in stored data.

pub mod api;
pub mod device;
pub mod event;
pub mod filament;
pub mod ids;
pub mod permissions;
pub mod printing;

pub use ids::*;
