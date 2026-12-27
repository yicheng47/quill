//! Local-first library sync primitives (#370).
//!
//! - `device`: per-install device identity (`device.json`).
//! - `merge`: deterministic, field-level causal reconciliation engine (M2a + M2b).
//! - `blob`: streaming SHA-256 content addressing outside SQLite write locks.
//! - `identity`: replica writer UUID, backup-excluded installation token, and
//!   lossless writer rotation (M3a).
//! - `capture`: durable incremental SQLite local history capture and initial
//!   library seeding (M3a).
//! - `format`: draft versioned offline library wire format and fail-closed validator (M3b).
//! - `publish`: minimal simulated object provider and resumable publication planner (M3b).
//! - `icloud_probe`: isolated opt-in macOS ubiquity container resolution check (M4a).
//! - `reconcile`: multi-writer receive, visible SQLite projection, verified
//!   binary installation, local repair, and safe local-writer pruning (M3c).

pub mod blob;
pub mod capture;
pub mod device;
pub mod format;
pub mod icloud_probe;
pub mod identity;
pub mod merge;
pub mod publish;
pub mod reconcile;

#[cfg(test)]
mod capture_tests;
