//! Local-first library sync primitives (#370).
//!
//! `device` holds the per-install device identity; `merge` implements the
//! deterministic, field-level causal reconciliation engine.

pub mod device;
pub mod merge;
