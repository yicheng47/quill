//! Content-addressed hashing helpers for immutable book and cover blobs (#370 M3a).
//!
//! All file I/O and SHA-256 hashing happens outside SQLite write transactions
//! using bounded streaming buffers so large PDFs/EPUBs never spike RAM or hold
//! the database write lock.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::{AppError, AppResult};
use crate::sync::merge::{BookFormat, ContentRef};

const STREAM_BUFFER_BYTES: usize = 64 * 1024;

/// Detect the image MIME type from magic bytes, matching `cover_blob_to_data_uri`.
pub fn detect_image_media_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() > 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/png"
    }
}

pub fn book_media_type(format: BookFormat) -> &'static str {
    match format {
        BookFormat::Epub => "application/epub+zip",
        BookFormat::Pdf => "application/pdf",
    }
}

pub fn format_sha256_digest(hash: &[u8]) -> String {
    let mut out = String::with_capacity("sha256:".len() + hash.len() * 2);
    out.push_str("sha256:");
    for byte in hash {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Compute a `ContentRef` for an in-memory byte slice (e.g. cover image BLOB).
pub fn content_ref_from_bytes(bytes: &[u8], media_type: &str) -> AppResult<ContentRef> {
    let digest = format_sha256_digest(&Sha256::digest(bytes));
    ContentRef::new(digest, bytes.len() as u64, media_type)
        .map_err(|e| AppError::Other(format!("sync content_ref: {e}")))
}

/// Compute a `ContentRef` for an optional cover image byte slice.
pub fn cover_ref_from_bytes(bytes: Option<&[u8]>) -> AppResult<Option<ContentRef>> {
    let Some(bytes) = bytes.filter(|b| !b.is_empty()) else {
        return Ok(None);
    };
    let media_type = detect_image_media_type(bytes);
    content_ref_from_bytes(bytes, media_type).map(Some)
}

/// Stream a file from disk and compute its SHA-256 `ContentRef` with bounded memory.
pub fn content_ref_from_file(path: &Path, media_type: &str) -> AppResult<ContentRef> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut total_bytes: u64 = 0;

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_bytes = total_bytes
            .checked_add(n as u64)
            .ok_or_else(|| AppError::Other("file byte length overflow".into()))?;
    }

    let digest = format_sha256_digest(&hasher.finalize());
    ContentRef::new(digest, total_bytes, media_type)
        .map_err(|e| AppError::Other(format!("sync content_ref: {e}")))
}

/// Stream-copy `src` to `dest` while computing the exact SHA-256 `ContentRef`
/// in a single pass. Removes any partial destination file on error.
pub fn copy_file_and_hash(src: &Path, dest: &Path, media_type: &str) -> AppResult<ContentRef> {
    let mut input = File::open(src)?;
    let mut output = File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut total_bytes: u64 = 0;

    let copy_res: AppResult<()> = (|| {
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            total_bytes = total_bytes
                .checked_add(n as u64)
                .ok_or_else(|| AppError::Other("file byte length overflow".into()))?;
        }
        output.flush()?;
        Ok(())
    })();

    if let Err(err) = copy_res {
        drop(output);
        let _ = fs::remove_file(dest);
        return Err(err);
    }

    let digest = format_sha256_digest(&hasher.finalize());
    ContentRef::new(digest, total_bytes, media_type)
        .map_err(|e| AppError::Other(format!("sync content_ref: {e}")))
}
