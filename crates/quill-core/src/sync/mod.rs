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
//! - `icloud`: macOS iCloud Drive adapter behind `SyncObjectProvider` (M4b).
//! - `worker`: single controlled background sync worker integrated with `Core`
//!   and host lifecycle (M4b).
//! - `reconcile`: multi-writer receive, visible SQLite projection, verified
//!   binary installation, local repair, and safe local-writer pruning (M3c).
//! - `recovery`: read-only local detection, legacy migration preview,
//!   reproducible shared migration baseline, verified rollback, and durable
//!   restart recovery (M5a).

pub mod blob;
pub mod capture;
pub mod controller;
pub mod device;
pub mod format;
pub mod icloud;
pub mod icloud_probe;
pub mod identity;
pub mod merge;
pub mod publish;
pub mod reader_state;
pub mod reconcile;
pub mod recovery;
#[cfg(all(target_os = "macos", feature = "sync-local-test-backend"))]
pub mod test_harness;
pub mod worker;

#[cfg(test)]
mod capture_tests;
#[cfg(test)]
mod controller_tests;
#[cfg(test)]
mod qualification_tests;
#[cfg(test)]
mod reader_state_tests;
