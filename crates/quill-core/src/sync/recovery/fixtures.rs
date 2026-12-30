//! Portable synthetic fixture contract and end-to-end verifier for `#370` M5a
//! and `quill-ios` I3 (`crates/quill-core/src/sync/recovery_fixtures/m5a_i3/`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sync::format::Sha256Digest;
use crate::sync::merge::ReplicaProjection;

use super::legacy_source::LegacyEventBody;
use super::planner::ConflictDecisionChoice;

pub const FIXTURES_REL_DIR: &str = "src/sync/recovery_fixtures/m5a_i3";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureFileRecord {
    pub rel_path: String,
    pub byte_length: u64,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureExpectedBaseline {
    pub file: String,
    pub object_key: String,
    pub byte_length: u64,
    pub digest: String,
    pub baseline_writer_id: String,
    pub baseline_state_digest: String,
    pub source_coverage_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureLocalBookSeed {
    pub id: String,
    pub title: String,
    pub author: String,
    pub description: Option<String>,
    pub genre: Option<String>,
    pub file_path: String,
    pub format: String,
    pub status: String,
    pub progress: i32,
    pub current_cfi: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
    pub cover_path: Option<String>,
    /// Optional relative path under the case dir whose bytes are materialized
    /// into local `books/` before preview (omit to simulate missing local file).
    pub local_file_fixture: Option<String>,
    /// Optional relative path under the case dir whose bytes are stored in
    /// local `books.cover_data`.
    pub local_cover_fixture: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureLocalHighlightSeed {
    pub id: String,
    pub book_id: String,
    pub cfi_range: String,
    pub color: String,
    pub note: Option<String>,
    pub text_content: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub updated_by_device: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FixturePendingEventSeed {
    pub outbox_id: String,
    pub ts: i64,
    pub body: LegacyEventBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FixtureDeviceSeed {
    pub device_label: String,
    pub device_uuid: Option<String>,
    /// Optional pinned v2 `sync_local_state.writer_id` so cross-platform I3
    /// harnesses can compare full `ReplicaProjection` authoring pairs exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2_writer_id: Option<String>,
    pub icloud_enabled: Option<bool>,
    pub books: Vec<FixtureLocalBookSeed>,
    pub highlights: Vec<FixtureLocalHighlightSeed>,
    pub pending_events: Vec<FixturePendingEventSeed>,
    pub decisions: BTreeMap<String, ConflictDecisionChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureExpectedPreview {
    pub can_commit: bool,
    pub will_publish_new_baseline: bool,
    pub books_added_from_source: usize,
    pub stale_local_rows_covered_by_baseline: usize,
    pub suppressed_deleted_book_ids: Vec<String>,
    pub proven_local_edit_entity_ids: Vec<String>,
    pub conflicts_requiring_decision: usize,
    pub required_conflict_ids: Vec<String>,
    pub expected_unresolved_kinds: Vec<String>,
    pub expected_diagnostic_kinds: Vec<String>,
    pub expected_blocker_kinds: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FixtureCaseManifest {
    pub schema_version: u32,
    pub case_id: String,
    pub description: String,
    pub scenario: String,
    pub library_id: Option<String>,
    pub protection_mode: String,
    pub legacy_subdir: String,
    pub subsequent_legacy_subdir: Option<String>,
    pub input_files: Vec<FixtureFileRecord>,
    pub expected_baseline: Option<FixtureExpectedBaseline>,
    pub devices: Vec<FixtureDeviceSeed>,
    pub expected_previews: BTreeMap<String, FixtureExpectedPreview>,
    pub expected_converged_projection: Option<ReplicaProjection>,
    pub expected_subsequent_legacy_write_count: usize,
    pub expected_repeat_join_zero_puts: bool,
    pub forbidden_portable_substrings: Vec<String>,
}

pub fn fixtures_root_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES_REL_DIR)
}

pub fn hash_file_bytes(path: &Path) -> std::io::Result<(u64, String)> {
    let bytes = fs::read(path)?;
    let digest = Sha256Digest::from_bytes(&bytes).as_prefixed_str();
    Ok((bytes.len() as u64, digest))
}

#[cfg(test)]
pub(crate) fn synthetic_epub_bytes(tag: &str) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="uid">urn:uuid:m5a-i3-{tag}</dc:identifier>
    <dc:title>{tag}</dc:title>
    <dc:creator>Synthetic Author</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="ch1"/>
  </spine>
</package>"#
    );
    let ch1 = format!(
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>synthetic-m5a-i3-epub:{tag}</p></body></html>"
    );
    let ncx = br#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap><navPoint id="n1" playOrder="1"><navLabel><text>Ch 1</text></navLabel><content src="ch1.xhtml"/></navPoint></navMap>
</ncx>"#;

    let entries: [(&str, &[u8]); 5] = [
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container_xml),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes()),
        ("OEBPS/toc.ncx", ncx),
    ];

    let mut buf = Vec::new();
    let mut central = Vec::new();
    for (name, data) in &entries {
        let name_bytes = name.as_bytes();
        let offset = buf.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;

        buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(name_bytes);
        buf.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let central_offset = buf.len() as u32;
    let central_size = central.len() as u32;
    buf.extend_from_slice(&central);

    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&central_size.to_le_bytes());
    buf.extend_from_slice(&central_offset.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf
}

#[cfg(test)]
pub(crate) fn synthetic_pdf_bytes(tag: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");
    let obj1_off = out.len();
    out.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
    let obj2_off = out.len();
    out.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
    let obj3_off = out.len();
    out.extend_from_slice(b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >> endobj\n");
    let obj4_off = out.len();
    out.extend_from_slice(format!("4 0 obj << /Title (synthetic-m5a-i3-pdf:{tag}) >> endobj\n").as_bytes());
    let xref_off = out.len();
    out.extend_from_slice(
        format!(
            "xref\n0 5\n\
             0000000000 65535 f \n\
             {obj1_off:010} 00000 n \n\
             {obj2_off:010} 00000 n \n\
             {obj3_off:010} 00000 n \n\
             {obj4_off:010} 00000 n \n\
             trailer << /Size 5 /Root 1 0 R /Info 4 0 R >>\n\
             startxref\n{xref_off}\n%%EOF\n"
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
pub(crate) fn synthetic_png_bytes(tag: &str) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    let hash = Sha256Digest::from_bytes(tag.as_bytes());
    let b = hash.as_bytes();
    let (r, g, bl) = (b[0], b[1], b[2]);

    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut append_chunk = |kind: &[u8; 4], data: &[u8]| {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        png.extend_from_slice(&crc_input);
        png.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    };

    // Valid 1x1 8-bit RGB PNG with deterministic tEXt tag chunk so every tag has
    // a unique valid readable PNG payload.
    append_chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    let mut text_chunk = b"Tag\0".to_vec();
    text_chunk.extend_from_slice(tag.as_bytes());
    append_chunk(b"tEXt", &text_chunk);

    let raw = [0u8, r, g, bl];
    let adler = {
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for byte in raw {
            s1 = (s1 + u32::from(byte)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        (s2 << 16) | s1
    };
    let mut zlib = Vec::with_capacity(15);
    zlib.extend_from_slice(&[0x78, 0x01, 0x01, 0x04, 0x00, 0xFB, 0xFF]);
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());
    append_chunk(b"IDAT", &zlib);
    append_chunk(b"IEND", &[]);
    png
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use tempfile::TempDir;

    use crate::db::Db;
    use crate::sync::capture::load_replica_state;
    use crate::sync::format::{LibraryId, ObjectKey, ProtectionMode};
    use crate::sync::identity::{load_local_state, CaptureState};
    use crate::sync::publish::{
        load_active_destination, DestinationKey, PublicationRuntimeMode, SimulatedProvider,
        SyncObjectProvider,
    };

    use super::super::baseline::{
        decode_migration_baseline, detect_subsequent_legacy_writes,
    };
    use super::super::executor::{
        commit_recovery, resume_recovery, CancellationToken, DefaultSpaceProvider,
        RecoveryConfirmation, StaticAccountObserver,
    };
    use super::super::inventory::inventory_legacy_source;
    use super::super::legacy_source::{
        DirectoryLegacySource, LegacyBookRow, LegacyEvent, LegacyEventBody, LegacyHighlightPayload,
        LegacyHighlightRow, LegacySnapshot, LegacySnapshotState, LegacyTombstoneRow,
        LEGACY_EVENT_SCHEMA_VERSION, LEGACY_SNAPSHOT_SCHEMA_VERSION,
    };
    use super::super::planner::{preview_recovery, PreviewRequest, RecoveryScenario};
    use super::super::{RecoveryBlocker, RecoveryDiagnostic, RecoveryRunPhase, UnresolvedItem};

    fn epub_payload(tag: &str) -> Vec<u8> {
        synthetic_epub_bytes(tag)
    }

    fn pdf_payload(tag: &str) -> Vec<u8> {
        synthetic_pdf_bytes(tag)
    }

    fn png_payload(tag: &str) -> Vec<u8> {
        synthetic_png_bytes(tag)
    }

    fn write_file_and_record(
        case_dir: &Path,
        rel_path: &str,
        bytes: &[u8],
        records: &mut Vec<FixtureFileRecord>,
    ) {
        let abs = case_dir.join(rel_path);
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&abs, bytes).unwrap();
        records.push(FixtureFileRecord {
            rel_path: rel_path.to_string(),
            byte_length: bytes.len() as u64,
            digest: Sha256Digest::from_bytes(bytes).as_prefixed_str(),
        });
    }

    fn seed_db_from_fixture(case_dir: &Path, seed: &FixtureDeviceSeed) -> (TempDir, Db) {
        let dir = TempDir::new().unwrap();
        let db = Db::init(dir.path()).unwrap();
        fs::create_dir_all(dir.path().join("books")).unwrap();

        if let Some(ref writer_id) = seed.v2_writer_id {
            db.with_tx(|tx| {
                tx.execute(
                    "UPDATE sync_local_state SET writer_id = ?1 WHERE id = 1",
                    params![writer_id],
                )?;
                Ok(())
            })
            .unwrap();
        }

        if let Some(ref uuid) = seed.device_uuid {
            let json = serde_json::json!({
                "device_uuid": uuid,
                "created_at": 1_000
            });
            fs::write(
                dir.path().join("device.json"),
                serde_json::to_vec(&json).unwrap(),
            )
            .unwrap();
        }
        if let Some(enabled) = seed.icloud_enabled {
            let json = serde_json::json!({
                "enabled": enabled,
                "data_dir": "/should/never/be/read/by/m5a"
            });
            fs::write(
                dir.path().join(".icloud_setting"),
                serde_json::to_vec(&json).unwrap(),
            )
            .unwrap();
        }

        for b in &seed.books {
            if let Some(ref rel) = b.local_file_fixture {
                let bytes = fs::read(case_dir.join(rel)).unwrap();
                let target = dir.path().join(&b.file_path);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(target, bytes).unwrap();
            }
            let cover_bytes = b
                .local_cover_fixture
                .as_ref()
                .map(|rel| fs::read(case_dir.join(rel)).unwrap());

            db.with_tx(|tx| {
                tx.execute(
                    "INSERT INTO books
                     (id, title, author, description, cover_path, file_path, format, genre, pages,
                      status, progress, current_cfi, created_at, updated_at, updated_by_device, cover_data)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                    params![
                        b.id,
                        b.title,
                        b.author,
                        b.description,
                        b.cover_path,
                        b.file_path,
                        b.format,
                        b.genre,
                        b.status,
                        b.progress,
                        b.current_cfi,
                        b.created_at,
                        b.updated_at,
                        b.updated_by_device,
                        cover_bytes.as_deref(),
                    ],
                )?;
                Ok(())
            })
            .unwrap();
        }

        for h in &seed.highlights {
            db.with_tx(|tx| {
                tx.execute(
                    "INSERT INTO highlights
                     (id, book_id, cfi_range, color, note, text_content, created_at, updated_at, updated_by_device)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        h.id,
                        h.book_id,
                        h.cfi_range,
                        h.color,
                        h.note,
                        h.text_content,
                        h.created_at,
                        h.updated_at,
                        h.updated_by_device,
                    ],
                )?;
                Ok(())
            })
            .unwrap();
        }

        for p in &seed.pending_events {
            db.with_tx(|tx| {
                tx.execute(
                    "INSERT INTO _pending_publish (id, ts, body_json, created_at)
                     VALUES (?1, ?2, ?3, ?2)",
                    params![p.outbox_id, p.ts, serde_json::to_string(&p.body).unwrap()],
                )?;
                Ok(())
            })
            .unwrap();
        }

        (dir, db)
    }

    fn unresolved_kind(u: &UnresolvedItem) -> &'static str {
        match u {
            UnresolvedItem::IncompleteSourceListing { .. } => "incomplete_source_listing",
            UnresolvedItem::EvictedLegacyMetadata { .. } => "evicted_legacy_metadata",
            UnresolvedItem::UnavailableLegacyMetadata { .. } => "unavailable_legacy_metadata",
            UnresolvedItem::MalformedLegacyMetadata { .. } => "malformed_legacy_metadata",
            UnresolvedItem::MalformedLegacyLogLine { .. } => "malformed_legacy_log_line",
            UnresolvedItem::MalformedLegacyEvent { .. } => "malformed_legacy_event",
            UnresolvedItem::MalformedPendingEvent { .. } => "malformed_pending_event",
            UnresolvedItem::EvictedBookOriginal { .. } => "evicted_book_original",
            UnresolvedItem::MissingBookOriginal { .. } => "missing_book_original",
            UnresolvedItem::UnavailableBookOriginal { .. } => "unavailable_book_original",
            UnresolvedItem::EvictedCoverOriginal { .. } => "evicted_cover_original",
            UnresolvedItem::UnavailableCoverOriginal { .. } => "unavailable_cover_original",
            UnresolvedItem::OrphanAnnotation { .. } => "orphan_annotation",
            UnresolvedItem::BrokenCollectionLink { .. } => "broken_collection_link",
        }
    }

    fn diagnostic_kind(d: &RecoveryDiagnostic) -> &'static str {
        match d {
            RecoveryDiagnostic::IncompatibleEntityId { .. } => "incompatible_entity_id",
            RecoveryDiagnostic::UnsupportedBookFormat { .. } => "unsupported_book_format",
            RecoveryDiagnostic::UnsupportedLegacyFormat { .. } => "unsupported_legacy_format",
            RecoveryDiagnostic::UnsupportedRemoteFormat { .. } => "unsupported_remote_format",
            RecoveryDiagnostic::InvalidAssetPayload { .. } => "invalid_asset_payload",
            RecoveryDiagnostic::InvalidEntityField { .. } => "invalid_entity_field",
        }
    }

    fn blocker_kind(b: &RecoveryBlocker) -> &'static str {
        match b {
            RecoveryBlocker::UnresolvedLegacyMetadata { .. } => "unresolved_legacy_metadata",
            RecoveryBlocker::UnresolvedBookOriginals { .. } => "unresolved_book_originals",
            RecoveryBlocker::IncompatibleInputs { .. } => "incompatible_inputs",
            RecoveryBlocker::AnchorConflicts { .. } => "anchor_conflicts",
            RecoveryBlocker::MissingOrDelayedBaseline { .. } => "missing_or_delayed_baseline",
            RecoveryBlocker::MultipleIncompatibleBaselines { .. } => {
                "multiple_incompatible_baselines"
            }
            RecoveryBlocker::IncompatibleRemoteBaseline { .. } => "incompatible_remote_baseline",
            RecoveryBlocker::UnverifiableRemoteBaseline { .. } => "unverifiable_remote_baseline",
            RecoveryBlocker::IncompleteRemoteMigration { .. } => "incomplete_remote_migration",
            RecoveryBlocker::DestinationNotEmpty { .. } => "destination_not_empty",
            RecoveryBlocker::AnotherDestinationActive { .. } => "another_destination_active",
            RecoveryBlocker::AccountMismatch { .. } => "account_mismatch",
            RecoveryBlocker::UnsupportedRemoteFormat { .. } => "unsupported_remote_format",
            RecoveryBlocker::RemoteLibraryMissing { .. } => "remote_library_missing",
            RecoveryBlocker::SiblingLibrariesDetected { .. } => "sibling_libraries_detected",
            RecoveryBlocker::UnresolvedOwnership { .. } => "unresolved_ownership",
            RecoveryBlocker::MissingRequiredSource { .. } => "missing_required_source",
            RecoveryBlocker::SourceAliasesActiveLibrary => "source_aliases_active_library",
            RecoveryBlocker::IncompleteRemoteState { .. } => "incomplete_remote_state",
            RecoveryBlocker::UnverifiableLegacyOperation { .. } => "unverifiable_legacy_operation",
            RecoveryBlocker::PausedDestinationBlocksBinding { .. } => {
                "paused_destination_blocks_binding"
            }
            RecoveryBlocker::CrossDestinationHistoryConflict { .. } => {
                "cross_destination_history_conflict"
            }
            RecoveryBlocker::EmptyLocalLibrary => "empty_local_library",
        }
    }

    fn assert_preview_matches(
        label: &str,
        actual: &super::super::planner::RecoveryPreview,
        expected: &FixtureExpectedPreview,
    ) {
        assert_eq!(
            actual.can_commit, expected.can_commit,
            "{label}: can_commit mismatch (blockers={:?}, unresolved={:?}, diagnostics={:?})",
            actual.blockers, actual.unresolved, actual.diagnostics
        );
        assert_eq!(
            actual.will_publish_new_baseline, expected.will_publish_new_baseline,
            "{label}: will_publish_new_baseline"
        );
        assert_eq!(
            actual.counts.books_added_from_source, expected.books_added_from_source,
            "{label}: books_added_from_source"
        );
        assert_eq!(
            actual.counts.stale_local_rows_covered_by_baseline,
            expected.stale_local_rows_covered_by_baseline,
            "{label}: stale_local_rows_covered_by_baseline"
        );
        assert_eq!(
            actual.suppressed_deleted_book_ids, expected.suppressed_deleted_book_ids,
            "{label}: suppressed_deleted_book_ids"
        );
        let mut actual_proven: Vec<String> = actual
            .proven_local_edits
            .iter()
            .map(|e| e.entity_id.clone())
            .collect();
        actual_proven.sort();
        let mut expected_proven = expected.proven_local_edit_entity_ids.clone();
        expected_proven.sort();
        assert_eq!(actual_proven, expected_proven, "{label}: proven_local_edits");
        assert_eq!(
            actual.counts.conflicts_requiring_decision, expected.conflicts_requiring_decision,
            "{label}: conflicts_requiring_decision ({:?})",
            actual.conflicts
        );
        let mut actual_cids: Vec<String> = actual
            .conflicts
            .iter()
            .filter(|c| c.requires_decision)
            .map(|c| c.conflict_id.clone())
            .collect();
        actual_cids.sort();
        let mut expected_cids = expected.required_conflict_ids.clone();
        expected_cids.sort();
        assert_eq!(actual_cids, expected_cids, "{label}: required_conflict_ids");

        let mut actual_unresolved: Vec<String> = actual
            .unresolved
            .iter()
            .map(|u| unresolved_kind(u).to_string())
            .collect();
        actual_unresolved.sort();
        let mut expected_unresolved = expected.expected_unresolved_kinds.clone();
        expected_unresolved.sort();
        assert_eq!(
            actual_unresolved, expected_unresolved,
            "{label}: unresolved_kinds"
        );

        let mut actual_diag: Vec<String> = actual
            .diagnostics
            .iter()
            .map(|d| diagnostic_kind(d).to_string())
            .collect();
        actual_diag.sort();
        let mut expected_diag = expected.expected_diagnostic_kinds.clone();
        expected_diag.sort();
        assert_eq!(actual_diag, expected_diag, "{label}: diagnostic_kinds");

        let mut actual_blockers: Vec<String> = actual
            .blockers
            .iter()
            .map(|b| blocker_kind(b).to_string())
            .collect();
        actual_blockers.sort();
        let mut expected_blockers = expected.expected_blocker_kinds.clone();
        expected_blockers.sort();
        assert_eq!(actual_blockers, expected_blockers, "{label}: blocker_kinds");
    }

    fn build_signature_legacy_files(case_dir: &Path, records: &mut Vec<FixtureFileRecord>) {
        let dune_bytes = epub_payload("dune-v1");
        let dune_cover = png_payload("dune-cover");
        write_file_and_record(case_dir, "legacy/books/book-dune.epub", &dune_bytes, records);
        write_file_and_record(
            case_dir,
            "legacy/covers/book-dune.img",
            &dune_cover,
            records,
        );

        let mut snap_state = LegacySnapshotState::default();
        snap_state.books.insert(
            "book-dune".to_string(),
            LegacyBookRow {
                title: "Dune".to_string(),
                author: "Frank Herbert".to_string(),
                description: Some("Arrakis".to_string()),
                cover_path: Some("covers/book-dune.img".to_string()),
                file_path: "books/book-dune.epub".to_string(),
                genre: Some("Sci-Fi".to_string()),
                pages: Some(412),
                format: "epub".to_string(),
                status: "reading".to_string(),
                progress: 80,
                current_cfi: Some("epubcfi(/6/16!/4/2)".to_string()),
                created_at: 1_000,
                updated_at: 5_000,
                updated_by_device: "dev-mac-a".to_string(),
                cover_data: None,
            },
        );
        snap_state.highlights.insert(
            "hl-shared".to_string(),
            LegacyHighlightRow {
                book_id: "book-dune".to_string(),
                cfi_range: "epubcfi(/6/4!/2,/1:0,/1:12)".to_string(),
                color: "yellow".to_string(),
                note: Some("Fear is the mind-killer".to_string()),
                text_content: Some("I must not fear".to_string()),
                created_at: 2_500,
                updated_at: 2_500,
                updated_by_device: "dev-mac-a".to_string(),
            },
        );
        snap_state.tombstones.insert(
            "book".to_string(),
            vec![LegacyTombstoneRow {
                id: "book-deleted".to_string(),
                ts: 4_500,
            }],
        );
        let snap_a = LegacySnapshot {
            v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
            id: "01HYZX000000000000000000AA".to_string(),
            device: "dev-mac-a".to_string(),
            generated_at: 5_000,
            truncated_before: None,
            state: snap_state,
        };
        let snap_bytes = serde_json::to_vec(&snap_a).unwrap();
        write_file_and_record(
            case_dir,
            "legacy/logs/dev-mac-a.snapshot.json",
            &snap_bytes,
            records,
        );

        let ev_b1 = LegacyEvent {
            id: "01HYZX000000000000000000B1".to_string(),
            ts: 1_500,
            device: "dev-mac-b".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookImport(super::super::legacy_source::LegacyBookImportPayload {
                id: "book-deleted".to_string(),
                title: "Temporary Draft".to_string(),
                author: "Someone".to_string(),
                description: None,
                cover_path: None,
                file_path: "books/book-deleted.epub".to_string(),
                format: "epub".to_string(),
                genre: None,
                pages: None,
            }),
            extra: serde_json::Map::new(),
        };
        let ev_b2 = LegacyEvent {
            id: "01HYZX000000000000000000B2".to_string(),
            ts: 2_000,
            device: "dev-mac-b".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookProgressSet {
                book: "book-dune".to_string(),
                progress: 20,
                cfi: Some("epubcfi(/6/4!/2)".to_string()),
            },
            extra: serde_json::Map::new(),
        };
        let log_b = format!(
            "{}\n{}\n",
            serde_json::to_string(&ev_b1).unwrap(),
            serde_json::to_string(&ev_b2).unwrap()
        );
        write_file_and_record(
            case_dir,
            "legacy/logs/dev-mac-b.jsonl",
            log_b.as_bytes(),
            records,
        );
    }

    fn generate_case_01(cases_dir: &Path) {
        let case_id = "01_legacy_80_vs_stale_20";
        let case_dir = cases_dir.join(case_id);
        let _ = fs::remove_dir_all(&case_dir);
        fs::create_dir_all(&case_dir).unwrap();

        let mut records = Vec::new();
        build_signature_legacy_files(&case_dir, &mut records);
        let deleted_bytes = epub_payload("temporary-draft");
        write_file_and_record(
            &case_dir,
            "local_only/book-deleted.epub",
            &deleted_bytes,
            &mut records,
        );

        let dev_a_seed = FixtureDeviceSeed {
            device_label: "device_a".to_string(),
            device_uuid: Some("dev-mac-a".to_string()),
            v2_writer_id: Some("11111111-1111-4111-8111-111111111111".to_string()),
            icloud_enabled: Some(true),
            books: vec![FixtureLocalBookSeed {
                id: "book-dune".to_string(),
                title: "Dune".to_string(),
                author: "Frank Herbert".to_string(),
                description: Some("Arrakis".to_string()),
                genre: Some("Sci-Fi".to_string()),
                file_path: "books/book-dune.epub".to_string(),
                format: "epub".to_string(),
                status: "reading".to_string(),
                progress: 80,
                current_cfi: Some("epubcfi(/6/16!/4/2)".to_string()),
                created_at: 1_000,
                updated_at: 5_000,
                updated_by_device: "dev-mac-a".to_string(),
                cover_path: Some("covers/book-dune.img".to_string()),
                local_file_fixture: None,
                local_cover_fixture: None,
            }],
            highlights: vec![FixtureLocalHighlightSeed {
                id: "hl-shared".to_string(),
                book_id: "book-dune".to_string(),
                cfi_range: "epubcfi(/6/4!/2,/1:0,/1:12)".to_string(),
                color: "yellow".to_string(),
                note: Some("Fear is the mind-killer".to_string()),
                text_content: Some("I must not fear".to_string()),
                created_at: 2_500,
                updated_at: 2_500,
                updated_by_device: "dev-mac-a".to_string(),
            }],
            pending_events: vec![],
            decisions: BTreeMap::new(),
        };

        let dev_b_seed = FixtureDeviceSeed {
            device_label: "device_b".to_string(),
            device_uuid: Some("dev-mac-b".to_string()),
            v2_writer_id: Some("22222222-2222-4222-8222-222222222222".to_string()),
            icloud_enabled: Some(true),
            books: vec![
                FixtureLocalBookSeed {
                    id: "book-dune".to_string(),
                    title: "Dune".to_string(),
                    author: "Frank Herbert".to_string(),
                    description: Some("Arrakis".to_string()),
                    genre: Some("Sci-Fi".to_string()),
                    file_path: "books/book-dune.epub".to_string(),
                    format: "epub".to_string(),
                    status: "reading".to_string(),
                    progress: 20,
                    current_cfi: Some("epubcfi(/6/4!/2)".to_string()),
                    created_at: 1_000,
                    updated_at: 2_000,
                    updated_by_device: "dev-mac-b".to_string(),
                    cover_path: Some("covers/book-dune.img".to_string()),
                    local_file_fixture: Some("legacy/books/book-dune.epub".to_string()),
                    local_cover_fixture: Some("legacy/covers/book-dune.img".to_string()),
                },
                FixtureLocalBookSeed {
                    id: "book-deleted".to_string(),
                    title: "Temporary Draft".to_string(),
                    author: "Someone".to_string(),
                    description: None,
                    genre: None,
                    file_path: "books/book-deleted.epub".to_string(),
                    format: "epub".to_string(),
                    status: "unread".to_string(),
                    progress: 0,
                    current_cfi: None,
                    created_at: 1_500,
                    updated_at: 1_500,
                    updated_by_device: "dev-mac-b".to_string(),
                    cover_path: None,
                    local_file_fixture: Some("local_only/book-deleted.epub".to_string()),
                    local_cover_fixture: None,
                },
            ],
            highlights: vec![
                FixtureLocalHighlightSeed {
                    id: "hl-shared".to_string(),
                    book_id: "book-dune".to_string(),
                    cfi_range: "epubcfi(/6/4!/2,/1:0,/1:12)".to_string(),
                    color: "yellow".to_string(),
                    note: Some("Fear is the mind-killer".to_string()),
                    text_content: Some("I must not fear".to_string()),
                    created_at: 2_500,
                    updated_at: 2_500,
                    updated_by_device: "dev-mac-a".to_string(),
                },
                FixtureLocalHighlightSeed {
                    id: "hl-offline-b".to_string(),
                    book_id: "book-dune".to_string(),
                    cfi_range: "epubcfi(/6/6!/4,/1:0,/1:15)".to_string(),
                    color: "blue".to_string(),
                    note: Some("Offline insight on Device B".to_string()),
                    text_content: Some("The spice must flow".to_string()),
                    created_at: 6_000,
                    updated_at: 6_000,
                    updated_by_device: "dev-mac-b".to_string(),
                },
            ],
            pending_events: vec![FixturePendingEventSeed {
                outbox_id: "outbox-b-1".to_string(),
                ts: 6_000,
                body: LegacyEventBody::HighlightAdd(LegacyHighlightPayload {
                    id: "hl-offline-b".to_string(),
                    book_id: "book-dune".to_string(),
                    cfi_range: "epubcfi(/6/6!/4,/1:0,/1:15)".to_string(),
                    color: "blue".to_string(),
                    note: Some("Offline insight on Device B".to_string()),
                    text_content: Some("The spice must flow".to_string()),
                }),
            }],
            decisions: BTreeMap::new(),
        };

        // Run through the real engine to compute the canonical baseline bytes & converged projection.
        let legacy_src = DirectoryLegacySource::new(case_dir.join("legacy"), "case-01-legacy");
        let mut provider = SimulatedProvider::new();
        let dest = DestinationKey::new(
            "sim",
            "acct-i3",
            LibraryId::parse("lib-i3-case-01").unwrap(),
        )
        .unwrap();

        let (_da, db_a) = seed_db_from_fixture(&case_dir, &dev_a_seed);
        let req_a = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-i3".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
        let enc = prev_a.encoded_baseline.clone().unwrap();
        let baseline_rel = "expected/baseline.json";
        fs::create_dir_all(case_dir.join("expected")).unwrap();
        fs::write(case_dir.join(baseline_rel), &enc.bytes).unwrap();

        let cancel = CancellationToken::new();
        let acct_obs = StaticAccountObserver(Some("acct-i3".to_string()));
        let com_a = commit_recovery(
            &db_a,
            &RecoveryConfirmation {
                request: req_a,
                expected_preview_fingerprint: prev_a.preview_fingerprint.clone(),
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(10_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&acct_obs),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_a,
            &com_a.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-i3"),
            Some(10_100),
        )
        .unwrap();

        let (_db, db_b) = seed_db_from_fixture(&case_dir, &dev_b_seed);
        let req_b = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest),
            observed_account_id: Some("acct-i3".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
        let com_b = commit_recovery(
            &db_b,
            &RecoveryConfirmation {
                request: req_b,
                expected_preview_fingerprint: prev_b.preview_fingerprint.clone(),
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(11_000),
            },
            None,
            Some(&mut provider),
            Some(&acct_obs),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_b,
            &com_b.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-i3"),
            Some(11_100),
        )
        .unwrap();

        let converged_proj = load_replica_state(&db_b).unwrap().project();

        let mut expected_previews = BTreeMap::new();
        expected_previews.insert(
            "device_a".to_string(),
            FixtureExpectedPreview {
                can_commit: true,
                will_publish_new_baseline: true,
                books_added_from_source: 0,
                stale_local_rows_covered_by_baseline: 0,
                suppressed_deleted_book_ids: vec![],
                proven_local_edit_entity_ids: vec![],
                conflicts_requiring_decision: 0,
                required_conflict_ids: vec![],
                expected_unresolved_kinds: vec![],
                expected_diagnostic_kinds: vec![],
                expected_blocker_kinds: vec![],
            },
        );
        expected_previews.insert(
            "device_b".to_string(),
            FixtureExpectedPreview {
                can_commit: true,
                will_publish_new_baseline: false,
                books_added_from_source: 0,
                stale_local_rows_covered_by_baseline: 1,
                suppressed_deleted_book_ids: vec!["book-deleted".to_string()],
                proven_local_edit_entity_ids: vec!["hl-offline-b".to_string()],
                conflicts_requiring_decision: 0,
                required_conflict_ids: vec![],
                expected_unresolved_kinds: vec![],
                expected_diagnostic_kinds: vec![],
                expected_blocker_kinds: vec![],
            },
        );

        let manifest = FixtureCaseManifest {
            schema_version: 1,
            case_id: case_id.to_string(),
            description: "Signature 80% migrated vs stale 20% device, deleted book suppression, one genuinely unpublished offline highlight, and zero-PUT repeat join".to_string(),
            scenario: "legacy_migrate_to_v2".to_string(),
            library_id: Some("lib-i3-case-01".to_string()),
            protection_mode: "unencrypted_test_draft".to_string(),
            legacy_subdir: "legacy".to_string(),
            subsequent_legacy_subdir: None,
            input_files: records,
            expected_baseline: Some(FixtureExpectedBaseline {
                file: baseline_rel.to_string(),
                object_key: enc.object_key.as_str(),
                byte_length: enc.bytes.len() as u64,
                digest: enc.baseline_id.as_prefixed_str(),
                baseline_writer_id: enc.baseline.baseline_writer_id,
                baseline_state_digest: enc.baseline.baseline_state_digest,
                source_coverage_digest: enc.baseline.source_coverage_digest,
            }),
            devices: vec![dev_a_seed, dev_b_seed],
            expected_previews,
            expected_converged_projection: Some(converged_proj),
            expected_subsequent_legacy_write_count: 0,
            expected_repeat_join_zero_puts: true,
            forbidden_portable_substrings: vec![
                "dev-mac-a".to_string(),
                "dev-mac-b".to_string(),
                "/should/never/be/read".to_string(),
                "/Users/".to_string(),
                "/Volumes/".to_string(),
            ],
        };
        fs::write(
            case_dir.join("case.json"),
            serde_json::to_string_pretty(&manifest).unwrap() + "\n",
        )
        .unwrap();
    }

    fn generate_case_02(cases_dir: &Path) {
        let case_id = "02_remote_only_copy_back_epub_pdf";
        let case_dir = cases_dir.join(case_id);
        let _ = fs::remove_dir_all(&case_dir);
        fs::create_dir_all(&case_dir).unwrap();

        let mut records = Vec::new();
        let epub = epub_payload("neuromancer");
        let pdf = pdf_payload("sicp");
        let cov_e = png_payload("neuromancer-cov");
        let cov_p = png_payload("sicp-cov");
        write_file_and_record(&case_dir, "legacy/books/book-e.epub", &epub, &mut records);
        write_file_and_record(&case_dir, "legacy/books/book-p.pdf", &pdf, &mut records);
        write_file_and_record(&case_dir, "legacy/covers/book-e.img", &cov_e, &mut records);
        write_file_and_record(&case_dir, "legacy/covers/book-p.img", &cov_p, &mut records);

        let mut state = LegacySnapshotState::default();
        state.books.insert(
            "book-e".to_string(),
            LegacyBookRow {
                title: "Neuromancer".to_string(),
                author: "William Gibson".to_string(),
                description: None,
                cover_path: Some("covers/book-e.img".to_string()),
                file_path: "books/book-e.epub".to_string(),
                genre: None,
                pages: None,
                format: "epub".to_string(),
                status: "reading".to_string(),
                progress: 40,
                current_cfi: Some("epubcfi(/6/8!)".to_string()),
                created_at: 1_000,
                updated_at: 3_000,
                updated_by_device: "dev-old-mac".to_string(),
                cover_data: None,
            },
        );
        state.books.insert(
            "book-p".to_string(),
            LegacyBookRow {
                title: "SICP".to_string(),
                author: "Abelson & Sussman".to_string(),
                description: None,
                cover_path: Some("covers/book-p.img".to_string()),
                file_path: "books/book-p.pdf".to_string(),
                genre: None,
                pages: None,
                format: "pdf".to_string(),
                status: "reading".to_string(),
                progress: 12,
                current_cfi: Some("pdf:v1:p12".to_string()),
                created_at: 1_100,
                updated_at: 3_100,
                updated_by_device: "dev-old-mac".to_string(),
                cover_data: None,
            },
        );
        let snap = LegacySnapshot {
            v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
            id: "01HYZX000000000000000000C1".to_string(),
            device: "dev-old-mac".to_string(),
            generated_at: 3_500,
            truncated_before: None,
            state,
        };
        write_file_and_record(
            &case_dir,
            "legacy/logs/dev-old-mac.snapshot.json",
            &serde_json::to_vec(&snap).unwrap(),
            &mut records,
        );

        let mac_seed = FixtureDeviceSeed {
            device_label: "upgraded_mac".to_string(),
            device_uuid: Some("dev-old-mac".to_string()),
            v2_writer_id: None,
            icloud_enabled: Some(true),
            books: vec![FixtureLocalBookSeed {
                id: "book-e".to_string(),
                title: "Neuromancer (Post-M1 Edit)".to_string(),
                author: "William Gibson".to_string(),
                description: None,
                genre: None,
                file_path: "books/book-e.epub".to_string(),
                format: "epub".to_string(),
                status: "reading".to_string(),
                progress: 40,
                current_cfi: Some("epubcfi(/6/8!)".to_string()),
                created_at: 1_000,
                updated_at: 9_000,
                updated_by_device: "dev-old-mac".to_string(),
                cover_path: Some("covers/book-e.img".to_string()),
                local_file_fixture: None,
                local_cover_fixture: None,
            }],
            highlights: vec![FixtureLocalHighlightSeed {
                id: "hl-post-m1".to_string(),
                book_id: "book-e".to_string(),
                cfi_range: "epubcfi(/6/8!/2,/1:0,/1:9)".to_string(),
                color: "green".to_string(),
                note: Some("Post-M1 offline note".to_string()),
                text_content: Some("The sky above the port".to_string()),
                created_at: 9_500,
                updated_at: 9_500,
                updated_by_device: "migration".to_string(),
            }],
            pending_events: vec![],
            decisions: BTreeMap::new(),
        };

        let legacy_src = DirectoryLegacySource::new(case_dir.join("legacy"), "case-02-legacy");
        let (_dir, db) = seed_db_from_fixture(&case_dir, &mac_seed);
        let req = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        let enc = prev.encoded_baseline.clone().unwrap();
        let baseline_rel = "expected/baseline.json";
        fs::create_dir_all(case_dir.join("expected")).unwrap();
        fs::write(case_dir.join(baseline_rel), &enc.bytes).unwrap();

        let mut expected_previews = BTreeMap::new();
        expected_previews.insert(
            "upgraded_mac".to_string(),
            FixtureExpectedPreview {
                can_commit: true,
                will_publish_new_baseline: false,
                books_added_from_source: 1,
                stale_local_rows_covered_by_baseline: 0,
                suppressed_deleted_book_ids: vec![],
                proven_local_edit_entity_ids: vec!["book-e".to_string(), "hl-post-m1".to_string()],
                conflicts_requiring_decision: 0,
                required_conflict_ids: vec![],
                expected_unresolved_kinds: vec![],
                expected_diagnostic_kinds: vec![],
                expected_blocker_kinds: vec![],
            },
        );

        let manifest = FixtureCaseManifest {
            schema_version: 1,
            case_id: case_id.to_string(),
            description: "Upgraded Mac with remote-only EPUB/PDF originals executes local-only copy-back preserving post-M1 edits without binding or publishing".to_string(),
            scenario: "legacy_local_copy_back".to_string(),
            library_id: None,
            protection_mode: "unencrypted_test_draft".to_string(),
            legacy_subdir: "legacy".to_string(),
            subsequent_legacy_subdir: None,
            input_files: records,
            expected_baseline: Some(FixtureExpectedBaseline {
                file: baseline_rel.to_string(),
                object_key: enc.object_key.as_str(),
                byte_length: enc.bytes.len() as u64,
                digest: enc.baseline_id.as_prefixed_str(),
                baseline_writer_id: enc.baseline.baseline_writer_id,
                baseline_state_digest: enc.baseline.baseline_state_digest,
                source_coverage_digest: enc.baseline.source_coverage_digest,
            }),
            devices: vec![mac_seed],
            expected_previews,
            expected_converged_projection: None,
            expected_subsequent_legacy_write_count: 0,
            expected_repeat_join_zero_puts: false,
            forbidden_portable_substrings: vec![
                "dev-old-mac".to_string(),
                "/should/never/be/read".to_string(),
                "/Users/".to_string(),
            ],
        };
        fs::write(
            case_dir.join("case.json"),
            serde_json::to_string_pretty(&manifest).unwrap() + "\n",
        )
        .unwrap();
    }

    fn generate_case_03(cases_dir: &Path) {
        let case_id = "03_post_m1_edits_and_subsequent_legacy_write";
        let case_dir = cases_dir.join(case_id);
        let _ = fs::remove_dir_all(&case_dir);
        fs::create_dir_all(&case_dir).unwrap();

        let mut records = Vec::new();
        build_signature_legacy_files(&case_dir, &mut records);

        // Build subsequent_legacy/ copy containing an un-upgraded legacy client
        // appending a brand-new event after migration baseline was established.
        let copy_rels: Vec<String> = records.iter().map(|r| r.rel_path.clone()).collect();
        for rel in copy_rels {
            if let Some(sub) = rel.strip_prefix("legacy/") {
                let bytes = fs::read(case_dir.join(&rel)).unwrap();
                write_file_and_record(
                    &case_dir,
                    &format!("subsequent_legacy/{sub}"),
                    &bytes,
                    &mut records,
                );
            }
        }
        let late_ev = LegacyEvent {
            id: "01HYZX9999999999999999LATE".to_string(),
            ts: 99_000,
            device: "dev-legacy-old".to_string(),
            v: LEGACY_EVENT_SCHEMA_VERSION,
            body: LegacyEventBody::BookProgressSet {
                book: "book-dune".to_string(),
                progress: 85,
                cfi: Some("epubcfi(/6/18!)".to_string()),
            },
            extra: serde_json::Map::new(),
        };
        let late_log = format!("{}\n", serde_json::to_string(&late_ev).unwrap());
        write_file_and_record(
            &case_dir,
            "subsequent_legacy/logs/dev-legacy-old.jsonl",
            late_log.as_bytes(),
            &mut records,
        );

        let dev_post_m1 = FixtureDeviceSeed {
            device_label: "post_m1_title_bump".to_string(),
            device_uuid: Some("dev-mac-b".to_string()),
            v2_writer_id: None,
            icloud_enabled: Some(true),
            books: vec![FixtureLocalBookSeed {
                id: "book-dune".to_string(),
                title: "Dune (Post-M1 Title)".to_string(),
                author: "Frank Herbert".to_string(),
                description: Some("Arrakis".to_string()),
                genre: Some("Sci-Fi".to_string()),
                file_path: "books/book-dune.epub".to_string(),
                format: "epub".to_string(),
                status: "reading".to_string(),
                progress: 40,
                current_cfi: Some("epubcfi(/6/8!)".to_string()),
                created_at: 1_000,
                updated_at: 9_000,
                updated_by_device: "dev-mac-b".to_string(),
                cover_path: Some("covers/book-dune.img".to_string()),
                local_file_fixture: None,
                local_cover_fixture: None,
            }],
            highlights: vec![],
            pending_events: vec![],
            decisions: BTreeMap::new(),
        };

        let legacy_src = DirectoryLegacySource::new(case_dir.join("legacy"), "case-03-legacy");
        let (_dir, db) = seed_db_from_fixture(&case_dir, &dev_post_m1);
        let req = PreviewRequest {
            scenario: RecoveryScenario::LegacyLocalCopyBack,
            destination: None,
            observed_account_id: None,
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
        let enc = prev.encoded_baseline.clone().unwrap();
        let baseline_rel = "expected/baseline.json";
        fs::create_dir_all(case_dir.join("expected")).unwrap();
        fs::write(case_dir.join(baseline_rel), &enc.bytes).unwrap();

        let mut expected_previews = BTreeMap::new();
        expected_previews.insert(
            "post_m1_title_bump".to_string(),
            FixtureExpectedPreview {
                can_commit: true,
                will_publish_new_baseline: false,
                books_added_from_source: 0,
                stale_local_rows_covered_by_baseline: 0,
                suppressed_deleted_book_ids: vec![],
                proven_local_edit_entity_ids: vec![],
                conflicts_requiring_decision: 2,
                required_conflict_ids: vec![
                    "book:book-dune:reading_state".to_string(),
                    "book:book-dune:title".to_string(),
                ],
                expected_unresolved_kinds: vec![],
                expected_diagnostic_kinds: vec![],
                expected_blocker_kinds: vec![],
            },
        );

        let manifest = FixtureCaseManifest {
            schema_version: 1,
            case_id: case_id.to_string(),
            description: "Cross-device post-M1 row-level updated_at bump refuses silent overwrite of another device's title or 80% progress by surfacing explicit field decisions, plus detection of subsequent legacy writes".to_string(),
            scenario: "legacy_local_copy_back".to_string(),
            library_id: None,
            protection_mode: "unencrypted_test_draft".to_string(),
            legacy_subdir: "legacy".to_string(),
            subsequent_legacy_subdir: Some("subsequent_legacy".to_string()),
            input_files: records,
            expected_baseline: Some(FixtureExpectedBaseline {
                file: baseline_rel.to_string(),
                object_key: enc.object_key.as_str(),
                byte_length: enc.bytes.len() as u64,
                digest: enc.baseline_id.as_prefixed_str(),
                baseline_writer_id: enc.baseline.baseline_writer_id,
                baseline_state_digest: enc.baseline.baseline_state_digest,
                source_coverage_digest: enc.baseline.source_coverage_digest,
            }),
            devices: vec![dev_post_m1],
            expected_previews,
            expected_converged_projection: None,
            expected_subsequent_legacy_write_count: 1,
            expected_repeat_join_zero_puts: false,
            forbidden_portable_substrings: vec![
                "dev-mac-a".to_string(),
                "dev-mac-b".to_string(),
                "dev-legacy-old".to_string(),
            ],
        };
        fs::write(
            case_dir.join("case.json"),
            serde_json::to_string_pretty(&manifest).unwrap() + "\n",
        )
        .unwrap();
    }

    fn generate_case_04(cases_dir: &Path) {
        let case_id = "04_unresolved_ambiguous_and_incompatible";
        let case_dir = cases_dir.join(case_id);
        let _ = fs::remove_dir_all(&case_dir);
        fs::create_dir_all(&case_dir).unwrap();

        let mut records = Vec::new();
        // Evicted book placeholder + truncated log + incompatible mobi/bad-id snapshot
        write_file_and_record(
            &case_dir,
            "legacy/books/.book-delayed.epub.icloud",
            b"icloud-evicted-placeholder",
            &mut records,
        );
        write_file_and_record(
            &case_dir,
            "legacy/logs/dev-trunc.jsonl",
            br#"{"id":"ev1","ts":1000,"device":"dev-trunc","v":1,"type":"book.delete","payload":{"id":"x""#,
            &mut records,
        );
        let mut bad_state = LegacySnapshotState::default();
        bad_state.books.insert(
            "book-delayed".to_string(),
            LegacyBookRow {
                title: "Delayed Book".to_string(),
                author: "Author D".to_string(),
                description: None,
                cover_path: None,
                file_path: "books/book-delayed.epub".to_string(),
                genre: None,
                pages: None,
                format: "epub".to_string(),
                status: "unread".to_string(),
                progress: 0,
                current_cfi: None,
                created_at: 1_000,
                updated_at: 1_000,
                updated_by_device: "dev-bad".to_string(),
                cover_data: None,
            },
        );
        bad_state.books.insert(
            "bad/id".to_string(),
            LegacyBookRow {
                title: "Bad Format".to_string(),
                author: "Author X".to_string(),
                description: None,
                cover_path: None,
                file_path: "books/bad.mobi".to_string(),
                genre: None,
                pages: None,
                format: "mobi".to_string(),
                status: "unread".to_string(),
                progress: 0,
                current_cfi: None,
                created_at: 1_000,
                updated_at: 1_000,
                updated_by_device: "dev-bad".to_string(),
                cover_data: None,
            },
        );
        let bad_snap = LegacySnapshot {
            v: LEGACY_SNAPSHOT_SCHEMA_VERSION,
            id: "01HYZX00000000000000000BAD".to_string(),
            device: "dev-bad".to_string(),
            generated_at: 2_000,
            truncated_before: None,
            state: bad_state,
        };
        write_file_and_record(
            &case_dir,
            "legacy/logs/dev-bad.snapshot.json",
            &serde_json::to_vec(&bad_snap).unwrap(),
            &mut records,
        );

        let empty_dev = FixtureDeviceSeed {
            device_label: "empty_observer".to_string(),
            device_uuid: Some("dev-observer".to_string()),
            v2_writer_id: None,
            icloud_enabled: None,
            books: vec![],
            highlights: vec![],
            pending_events: vec![],
            decisions: BTreeMap::new(),
        };

        let mut expected_previews = BTreeMap::new();
        expected_previews.insert(
            "empty_observer".to_string(),
            FixtureExpectedPreview {
                can_commit: false,
                will_publish_new_baseline: false,
                books_added_from_source: 0,
                stale_local_rows_covered_by_baseline: 0,
                suppressed_deleted_book_ids: vec![],
                proven_local_edit_entity_ids: vec![],
                conflicts_requiring_decision: 0,
                required_conflict_ids: vec![],
                expected_unresolved_kinds: vec![
                    "evicted_book_original".to_string(),
                    "malformed_legacy_log_line".to_string(),
                    "malformed_legacy_log_line".to_string(),
                    "missing_book_original".to_string(),
                ],
                expected_diagnostic_kinds: vec![
                    "incompatible_entity_id".to_string(),
                    "unsupported_book_format".to_string(),
                ],
                expected_blocker_kinds: vec![
                    "incompatible_inputs".to_string(),
                    "unresolved_book_originals".to_string(),
                    "unresolved_legacy_metadata".to_string(),
                ],
            },
        );

        let manifest = FixtureCaseManifest {
            schema_version: 1,
            case_id: case_id.to_string(),
            description: "Evicted .icloud original, truncated JSONL log, unsupported mobi format, and incompatible entity ID fail closed with recoverable diagnostics".to_string(),
            scenario: "legacy_local_copy_back".to_string(),
            library_id: None,
            protection_mode: "unencrypted_test_draft".to_string(),
            legacy_subdir: "legacy".to_string(),
            subsequent_legacy_subdir: None,
            input_files: records,
            expected_baseline: None,
            devices: vec![empty_dev],
            expected_previews,
            expected_converged_projection: None,
            expected_subsequent_legacy_write_count: 0,
            expected_repeat_join_zero_puts: false,
            forbidden_portable_substrings: vec![],
        };
        fs::write(
            case_dir.join("case.json"),
            serde_json::to_string_pretty(&manifest).unwrap() + "\n",
        )
        .unwrap();
    }

    fn generate_case_05(cases_dir: &Path) {
        let case_id = "05_ambiguous_keep_both_conflict";
        let case_dir = cases_dir.join(case_id);
        let _ = fs::remove_dir_all(&case_dir);
        fs::create_dir_all(&case_dir).unwrap();

        let mut records = Vec::new();
        build_signature_legacy_files(&case_dir, &mut records);

        let dev_a_seed = FixtureDeviceSeed {
            device_label: "device_a".to_string(),
            device_uuid: Some("dev-mac-a".to_string()),
            v2_writer_id: Some("33333333-3333-4333-8333-333333333333".to_string()),
            icloud_enabled: Some(true),
            books: vec![],
            highlights: vec![],
            pending_events: vec![],
            decisions: BTreeMap::new(),
        };

        let mut decisions_c = BTreeMap::new();
        decisions_c.insert(
            "book:book-dune:reading_state".to_string(),
            ConflictDecisionChoice::KeepBothAsConflict,
        );
        let dev_c_seed = FixtureDeviceSeed {
            device_label: "device_c_uncovered".to_string(),
            device_uuid: Some("dev-uncovered-c".to_string()),
            v2_writer_id: Some("44444444-4444-4444-8444-444444444444".to_string()),
            icloud_enabled: None,
            books: vec![FixtureLocalBookSeed {
                id: "book-dune".to_string(),
                title: "Dune".to_string(),
                author: "Frank Herbert".to_string(),
                description: Some("Arrakis".to_string()),
                genre: Some("Sci-Fi".to_string()),
                file_path: "books/book-dune.epub".to_string(),
                format: "epub".to_string(),
                status: "reading".to_string(),
                progress: 65,
                current_cfi: Some("epubcfi(/6/12!/4)".to_string()),
                created_at: 1_000,
                updated_at: 4_000,
                updated_by_device: "dev-uncovered-c".to_string(),
                cover_path: Some("covers/book-dune.img".to_string()),
                local_file_fixture: Some("legacy/books/book-dune.epub".to_string()),
                local_cover_fixture: Some("legacy/covers/book-dune.img".to_string()),
            }],
            highlights: vec![],
            pending_events: vec![],
            decisions: decisions_c.clone(),
        };

        let legacy_src = DirectoryLegacySource::new(case_dir.join("legacy"), "case-05-legacy");
        let mut provider = SimulatedProvider::new();
        let dest = DestinationKey::new(
            "sim",
            "acct-i3",
            LibraryId::parse("lib-i3-case-05").unwrap(),
        )
        .unwrap();

        let (_da, db_a) = seed_db_from_fixture(&case_dir, &dev_a_seed);
        let req_a = PreviewRequest {
            scenario: RecoveryScenario::LegacyMigrateToV2,
            destination: Some(dest.clone()),
            observed_account_id: Some("acct-i3".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
        let enc = prev_a.encoded_baseline.clone().unwrap();
        let baseline_rel = "expected/baseline.json";
        fs::create_dir_all(case_dir.join("expected")).unwrap();
        fs::write(case_dir.join(baseline_rel), &enc.bytes).unwrap();

        let cancel = CancellationToken::new();
        let acct_obs = StaticAccountObserver(Some("acct-i3".to_string()));
        let com_a = commit_recovery(
            &db_a,
            &RecoveryConfirmation {
                request: req_a,
                expected_preview_fingerprint: prev_a.preview_fingerprint.clone(),
                decisions: BTreeMap::new(),
                publish_approved: true,
                now_ms: Some(10_000),
            },
            Some(&legacy_src),
            Some(&mut provider),
            Some(&acct_obs),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_a,
            &com_a.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-i3"),
            Some(10_100),
        )
        .unwrap();

        let (_dc, db_c) = seed_db_from_fixture(&case_dir, &dev_c_seed);
        let req_c = PreviewRequest {
            scenario: RecoveryScenario::JoinExistingV2,
            destination: Some(dest),
            observed_account_id: Some("acct-i3".to_string()),
            protection_mode: ProtectionMode::UnencryptedTestDraft,
            runtime_mode: PublicationRuntimeMode::OfflineSimulator,
            explicit_baseline_selection: None,
        };
        let prev_c = preview_recovery(&db_c, &req_c, None, Some(&provider)).unwrap();
        let com_c = commit_recovery(
            &db_c,
            &RecoveryConfirmation {
                request: req_c,
                expected_preview_fingerprint: prev_c.preview_fingerprint.clone(),
                decisions: decisions_c,
                publish_approved: true,
                now_ms: Some(11_000),
            },
            None,
            Some(&mut provider),
            Some(&acct_obs),
            &cancel,
            &DefaultSpaceProvider,
            None,
            None,
        )
        .unwrap();
        provider.confirm_all_staged().unwrap();
        resume_recovery(
            &db_c,
            &com_c.run_id,
            Some(&mut provider),
            PublicationRuntimeMode::OfflineSimulator,
            Some("acct-i3"),
            Some(11_100),
        )
        .unwrap();

        let converged_proj = load_replica_state(&db_c).unwrap().project();
        assert!(converged_proj.reading_states["book-dune"].has_conflict);

        let mut expected_previews = BTreeMap::new();
        expected_previews.insert(
            "device_a".to_string(),
            FixtureExpectedPreview {
                can_commit: true,
                will_publish_new_baseline: true,
                books_added_from_source: 1,
                stale_local_rows_covered_by_baseline: 0,
                suppressed_deleted_book_ids: vec![],
                proven_local_edit_entity_ids: vec![],
                conflicts_requiring_decision: 0,
                required_conflict_ids: vec![],
                expected_unresolved_kinds: vec![],
                expected_diagnostic_kinds: vec![],
                expected_blocker_kinds: vec![],
            },
        );
        expected_previews.insert(
            "device_c_uncovered".to_string(),
            FixtureExpectedPreview {
                can_commit: true,
                will_publish_new_baseline: false,
                books_added_from_source: 0,
                stale_local_rows_covered_by_baseline: 0,
                suppressed_deleted_book_ids: vec![],
                proven_local_edit_entity_ids: vec![],
                conflicts_requiring_decision: 1,
                required_conflict_ids: vec!["book:book-dune:reading_state".to_string()],
                expected_unresolved_kinds: vec![],
                expected_diagnostic_kinds: vec![],
                expected_blocker_kinds: vec![],
            },
        );

        let manifest = FixtureCaseManifest {
            schema_version: 1,
            case_id: case_id.to_string(),
            description: "Uncovered local device with ambiguous reading progress (65% vs 80%) surfaces conflict requiring decision and preserves real M2 alternate position under keep_both_as_conflict".to_string(),
            scenario: "legacy_migrate_to_v2".to_string(),
            library_id: Some("lib-i3-case-05".to_string()),
            protection_mode: "unencrypted_test_draft".to_string(),
            legacy_subdir: "legacy".to_string(),
            subsequent_legacy_subdir: None,
            input_files: records,
            expected_baseline: Some(FixtureExpectedBaseline {
                file: baseline_rel.to_string(),
                object_key: enc.object_key.as_str(),
                byte_length: enc.bytes.len() as u64,
                digest: enc.baseline_id.as_prefixed_str(),
                baseline_writer_id: enc.baseline.baseline_writer_id,
                baseline_state_digest: enc.baseline.baseline_state_digest,
                source_coverage_digest: enc.baseline.source_coverage_digest,
            }),
            devices: vec![dev_a_seed, dev_c_seed],
            expected_previews,
            expected_converged_projection: Some(converged_proj),
            expected_subsequent_legacy_write_count: 0,
            expected_repeat_join_zero_puts: true,
            forbidden_portable_substrings: vec![
                "dev-mac-a".to_string(),
                "dev-mac-b".to_string(),
                "dev-uncovered-c".to_string(),
            ],
        };
        fs::write(
            case_dir.join("case.json"),
            serde_json::to_string_pretty(&manifest).unwrap() + "\n",
        )
        .unwrap();
    }

    /// Run with `cargo test -p quill-core --lib sync::recovery::fixtures::tests::regenerate_m5a_i3_fixtures_on_disk -- --ignored`
    /// only when intentionally updating the checked-in synthetic fixtures.
    #[test]
    #[ignore]
    fn regenerate_m5a_i3_fixtures_on_disk() {
        let cases_dir = fixtures_root_dir().join("cases");
        fs::create_dir_all(&cases_dir).unwrap();
        generate_case_01(&cases_dir);
        generate_case_02(&cases_dir);
        generate_case_03(&cases_dir);
        generate_case_04(&cases_dir);
        generate_case_05(&cases_dir);
    }

    #[test]
    fn verify_all_checked_in_m5a_i3_fixtures() {
        let cases_dir = fixtures_root_dir().join("cases");
        let expected_case_ids = [
            "01_legacy_80_vs_stale_20",
            "02_remote_only_copy_back_epub_pdf",
            "03_post_m1_edits_and_subsequent_legacy_write",
            "04_unresolved_ambiguous_and_incompatible",
            "05_ambiguous_keep_both_conflict",
        ];

        for case_id in expected_case_ids {
            let case_dir = cases_dir.join(case_id);
            let manifest_bytes = fs::read(case_dir.join("case.json"))
                .unwrap_or_else(|e| panic!("missing case.json for {case_id}: {e}"));
            let manifest: FixtureCaseManifest = serde_json::from_slice(&manifest_bytes)
                .unwrap_or_else(|e| panic!("invalid case.json for {case_id}: {e}"));
            assert_eq!(manifest.case_id, case_id);
            assert_eq!(manifest.schema_version, 1);

            // 1. Independently verify every checked-in input file's byte length and SHA-256.
            for rec in &manifest.input_files {
                let (len, digest) = hash_file_bytes(&case_dir.join(&rec.rel_path))
                    .unwrap_or_else(|e| panic!("{case_id}: missing {}: {e}", rec.rel_path));
                assert_eq!(len, rec.byte_length, "{case_id}: {} byte_length", rec.rel_path);
                assert_eq!(digest, rec.digest, "{case_id}: {} digest", rec.rel_path);
            }

            // 2. Verify checked-in expected baseline bytes, digest, decoding, and privacy hygiene.
            let expected_baseline_bytes = manifest.expected_baseline.as_ref().map(|eb| {
                let bytes = fs::read(case_dir.join(&eb.file)).unwrap();
                assert_eq!(bytes.len() as u64, eb.byte_length, "{case_id}: baseline length");
                assert_eq!(
                    Sha256Digest::from_bytes(&bytes).as_prefixed_str(),
                    eb.digest,
                    "{case_id}: baseline digest"
                );
                let text = std::str::from_utf8(&bytes).unwrap();
                for forbidden in &manifest.forbidden_portable_substrings {
                    assert!(
                        !text.contains(forbidden),
                        "{case_id}: portable baseline leaked forbidden substring {forbidden:?}"
                    );
                }
                let key = ObjectKey::parse(&eb.object_key).unwrap();
                let lib_id = key.library_id().clone();
                let decoded = decode_migration_baseline(
                    &lib_id,
                    PublicationRuntimeMode::OfflineSimulator,
                    &key,
                    &bytes,
                )
                .unwrap();
                assert_eq!(decoded.baseline_writer_id, eb.baseline_writer_id);
                assert_eq!(decoded.baseline_state_digest, eb.baseline_state_digest);
                assert_eq!(decoded.source_coverage_digest, eb.source_coverage_digest);
                (eb.clone(), bytes, decoded)
            });

            let legacy_src = DirectoryLegacySource::new(
                case_dir.join(&manifest.legacy_subdir),
                format!("{case_id}-legacy"),
            );
            let orig_tree_digest = legacy_src.original_tree_digest().unwrap();

            // 3. Execute the scenario end-to-end against real disposable SQLite DBs.
            let scenario = RecoveryScenario::parse(&manifest.scenario).unwrap();
            let protection_mode = ProtectionMode::parse(&manifest.protection_mode).unwrap();

            if scenario == RecoveryScenario::LegacyMigrateToV2 {
                let lib_id = LibraryId::parse(manifest.library_id.as_ref().unwrap()).unwrap();
                let dest = DestinationKey::new("sim", "acct-i3", lib_id).unwrap();
                let mut provider = SimulatedProvider::new();

                // Device 0 establishes migration baseline & Gen 1.
                let seed_a = &manifest.devices[0];
                let (_dir_a, db_a) = seed_db_from_fixture(&case_dir, seed_a);
                let req_a = PreviewRequest {
                    scenario: RecoveryScenario::LegacyMigrateToV2,
                    destination: Some(dest.clone()),
                    observed_account_id: Some("acct-i3".to_string()),
                    protection_mode,
                    runtime_mode: PublicationRuntimeMode::OfflineSimulator,
                    explicit_baseline_selection: None,
                };
                let prev_a = preview_recovery(&db_a, &req_a, Some(&legacy_src), Some(&provider)).unwrap();
                assert_preview_matches(
                    &format!("{case_id}/{}", seed_a.device_label),
                    &prev_a,
                    &manifest.expected_previews[&seed_a.device_label],
                );
                if let Some((ref eb, ref eb_bytes, _)) = expected_baseline_bytes {
                    let actual_enc = prev_a.encoded_baseline.as_ref().unwrap();
                    assert_eq!(actual_enc.object_key.as_str(), eb.object_key);
                    assert_eq!(&actual_enc.bytes, eb_bytes);
                }

                let cancel = CancellationToken::new();
                let acct_obs = StaticAccountObserver(Some("acct-i3".to_string()));
                let com_a = commit_recovery(
                    &db_a,
                    &RecoveryConfirmation {
                        request: req_a,
                        expected_preview_fingerprint: prev_a.preview_fingerprint.clone(),
                        decisions: seed_a.decisions.clone(),
                        publish_approved: true,
                        now_ms: Some(10_000),
                    },
                    Some(&legacy_src),
                    Some(&mut provider),
                    Some(&acct_obs),
                    &cancel,
                    &DefaultSpaceProvider,
                    None,
                    None,
                )
                .unwrap();
                provider.confirm_all_staged().unwrap();
                let res_a = resume_recovery(
                    &db_a,
                    &com_a.run_id,
                    Some(&mut provider),
                    PublicationRuntimeMode::OfflineSimulator,
                    Some("acct-i3"),
                    Some(10_100),
                )
                .unwrap();
                assert_eq!(res_a.final_phase, RecoveryRunPhase::Completed);

                // Device 1 joins with ZERO shared local state!
                let seed_b = &manifest.devices[1];
                let (_dir_b, db_b) = seed_db_from_fixture(&case_dir, seed_b);
                let req_b = PreviewRequest {
                    scenario: RecoveryScenario::JoinExistingV2,
                    destination: Some(dest),
                    observed_account_id: Some("acct-i3".to_string()),
                    protection_mode,
                    runtime_mode: PublicationRuntimeMode::OfflineSimulator,
                    explicit_baseline_selection: None,
                };
                let prev_b = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
                assert_preview_matches(
                    &format!("{case_id}/{}", seed_b.device_label),
                    &prev_b,
                    &manifest.expected_previews[&seed_b.device_label],
                );
                let com_b = commit_recovery(
                    &db_b,
                    &RecoveryConfirmation {
                        request: req_b.clone(),
                        expected_preview_fingerprint: prev_b.preview_fingerprint.clone(),
                        decisions: seed_b.decisions.clone(),
                        publish_approved: true,
                        now_ms: Some(11_000),
                    },
                    None,
                    Some(&mut provider),
                    Some(&acct_obs),
                    &cancel,
                    &DefaultSpaceProvider,
                    None,
                    None,
                )
                .unwrap();
                provider.confirm_all_staged().unwrap();
                let res_b = resume_recovery(
                    &db_b,
                    &com_b.run_id,
                    Some(&mut provider),
                    PublicationRuntimeMode::OfflineSimulator,
                    Some("acct-i3"),
                    Some(11_100),
                )
                .unwrap();
                assert_eq!(res_b.final_phase, RecoveryRunPhase::Completed);

                if let Some(ref expected_proj) = manifest.expected_converged_projection {
                    let actual_proj = load_replica_state(&db_b).unwrap().project();
                    assert_eq!(&actual_proj, expected_proj, "{case_id}: converged projection");
                }

                if manifest.expected_repeat_join_zero_puts {
                    let puts_before = provider.metrics().put_requests;
                    let prev_repeat = preview_recovery(&db_b, &req_b, None, Some(&provider)).unwrap();
                    assert!(prev_repeat.already_migrated_repeat_join);
                    assert!(prev_repeat.can_commit);
                    let com_repeat = commit_recovery(
                        &db_b,
                        &RecoveryConfirmation {
                            request: req_b,
                            expected_preview_fingerprint: prev_repeat.preview_fingerprint,
                            decisions: BTreeMap::new(),
                            publish_approved: true,
                            now_ms: Some(11_200),
                        },
                        None,
                        Some(&mut provider),
                        Some(&acct_obs),
                        &cancel,
                        &DefaultSpaceProvider,
                        None,
                        None,
                    )
                    .unwrap();
                    assert_eq!(com_repeat.phase, RecoveryRunPhase::Completed);
                    assert_eq!(provider.metrics().put_requests, puts_before);
                }

                // Check privacy across EVERY uploaded v2 wire object.
                for entry in provider.list_prefix("v2/libraries/").unwrap() {
                    let raw = provider.get(&entry.key).unwrap();
                    if let Ok(text) = std::str::from_utf8(&raw) {
                        for forbidden in &manifest.forbidden_portable_substrings {
                            assert!(
                                !text.contains(forbidden),
                                "{case_id}: wire object {} leaked {forbidden:?}",
                                entry.key
                            );
                        }
                    }
                }
            } else {
                // Local-only copy-back / failure / subsequent-write case.
                let seed = &manifest.devices[0];
                let (dir, db) = seed_db_from_fixture(&case_dir, seed);
                let req = PreviewRequest {
                    scenario,
                    destination: None,
                    observed_account_id: None,
                    protection_mode,
                    runtime_mode: PublicationRuntimeMode::OfflineSimulator,
                    explicit_baseline_selection: None,
                };
                let prev = preview_recovery::<SimulatedProvider>(&db, &req, Some(&legacy_src), None).unwrap();
                assert_preview_matches(
                    &format!("{case_id}/{}", seed.device_label),
                    &prev,
                    &manifest.expected_previews[&seed.device_label],
                );
                if let Some((ref eb, ref eb_bytes, ref decoded)) = expected_baseline_bytes {
                    let actual_enc = prev.encoded_baseline.as_ref().unwrap();
                    assert_eq!(actual_enc.object_key.as_str(), eb.object_key);
                    assert_eq!(&actual_enc.bytes, eb_bytes);

                    if let Some(ref sub_rel) = manifest.subsequent_legacy_subdir {
                        let sub_src = DirectoryLegacySource::new(
                            case_dir.join(sub_rel),
                            format!("{case_id}-subsequent"),
                        );
                        let sub_inv = inventory_legacy_source(&sub_src).unwrap();
                        let subsequent = detect_subsequent_legacy_writes(decoded, &sub_inv);
                        assert_eq!(
                            subsequent.len(),
                            manifest.expected_subsequent_legacy_write_count,
                            "{case_id}: subsequent legacy write count"
                        );
                    }
                }

                if prev.can_commit && prev.counts.conflicts_requiring_decision == 0 {
                    let cancel = CancellationToken::new();
                    let com = commit_recovery::<SimulatedProvider>(
                        &db,
                        &RecoveryConfirmation {
                            request: req,
                            expected_preview_fingerprint: prev.preview_fingerprint,
                            decisions: seed.decisions.clone(),
                            publish_approved: false,
                            now_ms: Some(20_000),
                        },
                        Some(&legacy_src),
                        None,
                        None,
                        &cancel,
                        &DefaultSpaceProvider,
                        None,
                        None,
                    )
                    .unwrap();
                    assert_eq!(com.phase, RecoveryRunPhase::Completed);
                    assert_eq!(load_local_state(&db).unwrap().capture_state, CaptureState::Inactive);
                    assert!(load_active_destination(&db).unwrap().is_none());
                    // Verify copied EPUB/PDF bytes on disk match legacy originals.
                    for rec in &manifest.input_files {
                        if let Some(book_rel) = rec.rel_path.strip_prefix("legacy/") {
                            if book_rel.starts_with("books/") {
                                let copied = fs::read(dir.path().join(book_rel)).unwrap();
                                assert_eq!(
                                    Sha256Digest::from_bytes(&copied).as_prefixed_str(),
                                    rec.digest
                                );
                            }
                        }
                    }
                }
            }

            // Legacy originals NEVER mutated!
            assert_eq!(
                legacy_src.original_tree_digest().unwrap(),
                orig_tree_digest,
                "{case_id}: legacy source tree was mutated!"
            );
        }
    }
}
