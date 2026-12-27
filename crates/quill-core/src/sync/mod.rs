//! Local-first library sync primitives (#370).
//!
//! - `device`: per-install device identity (`device.json`).
//! - `merge`: deterministic, field-level causal reconciliation engine (M2a + M2b).
//! - `blob`: streaming SHA-256 content addressing outside SQLite write locks.
//! - `identity`: replica writer UUID, backup-excluded installation token, and
//!   lossless writer rotation (M3a).
//! - `capture`: durable incremental SQLite local history capture and initial
//!   library seeding (M3a).

pub mod blob;
pub mod capture;
pub mod device;
pub mod identity;
pub mod merge;

#[cfg(test)]
mod capture_tests;
