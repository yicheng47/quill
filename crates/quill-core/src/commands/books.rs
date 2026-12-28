use std::fs;
use std::io::Cursor;
use std::path::Path;

use base64::Engine;
use image::ImageFormat;
use pdfium_render::prelude::*;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::Db;
use crate::epub;
use crate::error::{AppError, AppResult};
use crate::host::Core;
use crate::pdfium;
use crate::sync::blob::{
    book_media_type, copy_file_and_hash, cover_ref_from_bytes, detect_image_media_type,
};
use crate::sync::capture::{
    normalize_reading_position, parse_book_format, parse_reading_status, with_synced_tx,
    BookCreateInput,
};
use crate::sync::identity::prepare_write_guard;
use crate::sync::merge::{BookFormat, ContentRef, ReadingPosition, ReadingStatus};

pub(crate) fn cover_blob_to_data_uri(bytes: &[u8]) -> String {
    let mime = detect_image_media_type(bytes);
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    format!("data:{mime};base64,{b64}")
}

struct PdfExtracted {
    title: String,
    author: String,
    description: Option<String>,
    pages: i32,
    cover: Option<Vec<u8>>,
}

/// Single pdfium pass: load the doc once (streaming via `Read + Seek`
/// internally — bounded memory regardless of PDF size), pull
/// title/author/page-count from its metadata, and render page 1 to JPEG.
/// Avoids the multi-second `lopdf::Document::load_mem` parse on large
/// PDFs (lopdf walks the full document up front; pdfium is lazy).
///
/// Best-effort throughout: any failure falls back to the filename-derived
/// title + "Unknown Author" + 0 pages + no cover, so the import still
/// succeeds. The cover sub-step has its own fallback inside.
fn extract_pdf(path: &Path, fallback_title: &str) -> PdfExtracted {
    let fallback = || PdfExtracted {
        title: fallback_title.to_string(),
        author: "Unknown Author".into(),
        description: None,
        pages: 0,
        cover: None,
    };

    let Ok(extracted) = pdfium::with_pdfium(|pdfium| {
        let Ok(doc) = pdfium
            .load_pdf_from_file(path, None)
            .inspect_err(|e| log::warn!("extract_pdf: load_pdf_from_file({}): {e}", path.display()))
        else {
            return fallback();
        };

        // Read from the PDF Info dictionary via pdfium (`FPDF_GetMetaText`).
        // The old frontend pdf.js path also tried the XMP `/Metadata` stream
        // (dc:title / dc:creator / dc:description) before falling back to
        // Info, but in practice almost every PDF that has XMP also fills in
        // Info with matching values — the XMP-only population is dominated
        // by PDF/A archival and PDF/X print-prep files, which aren't typical
        // reading material. Falling back to filename for that tail keeps
        // this code path simple; revisit if a real-world bug surfaces.
        let metadata = doc.metadata();
        let info = |tag: PdfDocumentMetadataTagType| {
            metadata
                .get(tag)
                .map(|t| t.value().to_string())
                .filter(|s| !s.trim().is_empty())
        };

        let title =
            info(PdfDocumentMetadataTagType::Title).unwrap_or_else(|| fallback_title.to_string());
        let author =
            info(PdfDocumentMetadataTagType::Author).unwrap_or_else(|| "Unknown Author".into());
        let description = info(PdfDocumentMetadataTagType::Subject);
        let pages = doc.pages().len();
        let cover = render_first_page(&doc);

        PdfExtracted { title, author, description, pages, cover }
    })
    .inspect_err(|e| log::warn!("extract_pdf: pdfium unavailable: {e}"))
    else {
        return fallback();
    };

    extracted
}

/// Render page 1 of an already-loaded PDF to JPEG bytes.
/// Returns `None` on any rendering or encoding failure.
fn render_first_page(doc: &PdfDocument) -> Option<Vec<u8>> {
    let page = doc.pages().first().ok()?;
    let bitmap = page
        .render_with_config(
            &PdfRenderConfig::new()
                .set_target_width(600)
                .render_form_data(false)
                .render_annotations(false),
        )
        .ok()?;
    let mut buf = Vec::new();
    bitmap
        .as_image()
        .ok()?
        .into_rgb8()
        .write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
        .ok()?;
    Some(buf)
}


/// Sanitize a book title into a safe filename slug.
/// Keeps alphanumeric, spaces (→ hyphens), and common punctuation, then truncates.
fn slugify(title: &str) -> String {
    let slug: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    // Truncate to ~60 bytes at a word boundary, but never slice into
    // a multi-byte UTF-8 character. Naive `slug[..60]` panics on
    // non-ASCII titles (e.g. CJK) where byte 60 lands mid-codepoint —
    // which surfaces as `import_book` returning a command-runtime
    // panic the UI sees as "spinner forever". `floor_char_boundary`
    // walks back to the previous char start.
    if slug.len() <= 60 {
        slug
    } else {
        let cut = floor_char_boundary(&slug, 60);
        let head = &slug[..cut];
        head.rfind('-').map_or(head, |i| &head[..i]).to_string()
    }
}

/// Largest valid char-boundary `<= max_bytes`. Stable equivalent of
/// `str::floor_char_boundary` (which is still nightly-only as of
/// rustc 1.85). Walks at most 3 bytes back since UTF-8 codepoints are
/// at most 4 bytes wide.
fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut i = max_bytes.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Build a human-readable filename: `{slug}_{short-id}.{ext}`
fn book_filename(title: &str, book_id: &str, ext: &str) -> String {
    let slug = slugify(title);
    let short_id = &book_id[..8]; // first 8 chars of UUID
    if slug.is_empty() {
        format!("{}.{}", book_id, ext)
    } else {
        format!("{}_{}.{}", slug, short_id, ext)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Book {
    pub id: String,
    pub title: String,
    pub author: String,
    pub description: Option<String>,
    pub cover_path: Option<String>,
    pub file_path: String,
    pub format: String,
    pub genre: Option<String>,
    pub pages: Option<i32>,
    pub status: String,
    pub progress: i32,
    pub current_cfi: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Whether the book file exists locally on disk.
    #[serde(default = "default_true")]
    pub available: bool,
    /// Base64-encoded cover image bytes. Rendered as data URI on the frontend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_data: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Resolve relative paths in a Book to absolute using data_dir,
/// and check real local availability (including synced length and download queue).
fn resolve_book_paths(book: &mut Book, db: &Db) {
    resolve_paths(book, db);
    book.available =
        crate::sync::reader_state::is_book_file_fast_available(db, &book.id, Path::new(&book.file_path));
}

fn resolve_paths(book: &mut Book, db: &Db) {
    if !Path::new(&book.file_path).is_absolute() {
        book.file_path = db
            .resolve_path(&book.file_path)
            .to_string_lossy()
            .to_string();
    }
    if let Some(ref cover) = book.cover_path {
        if cover != "none" && !Path::new(cover).is_absolute() {
            book.cover_path = Some(
                db.resolve_path(cover)
                    .to_string_lossy()
                    .to_string(),
            );
        }
    }
}

pub(crate) fn do_import_epub(file_path: &str, db: &Db) -> AppResult<Book> {
    // Reject pre-upgrade DBs and verify local identity before any file I/O
    // so a rejected import leaves zero stray files on disk.
    prepare_write_guard(db)?;

    let books_dir = db.data_dir.join("books");
    fs::create_dir_all(&books_dir)?;

    let book_id = uuid::Uuid::new_v4().to_string();
    let src = Path::new(file_path);

    let metadata = epub::extract_metadata(src)
        .inspect_err(|e| log::error!("import_book: extract_metadata failed for {file_path}: {e}"))?;
    let pages = epub::count_chapters(src)
        .inspect_err(|e| log::error!("import_book: count_chapters failed for {file_path}: {e}"))? as i32;

    let filename = book_filename(&metadata.title, &book_id, "epub");
    let dest = books_dir.join(&filename);
    // Stream-copy and SHA-256 hash in one pass outside SQLite's write lock.
    let file_ref = copy_file_and_hash(src, &dest, book_media_type(BookFormat::Epub))?;
    let cover_ref = cover_ref_from_bytes(metadata.cover_data.as_deref())?;

    let now = chrono::Utc::now().timestamp_millis();
    let rel_file_path = format!("books/{}", filename);
    let cover_data_b64 = metadata.cover_data.as_deref().map(cover_blob_to_data_uri);

    let mut book = Book {
        id: book_id,
        title: metadata.title,
        author: metadata.author,
        description: metadata.description,
        cover_path: None,
        file_path: rel_file_path,
        format: "epub".to_string(),
        genre: None,
        pages: Some(pages),
        status: "unread".to_string(),
        progress: 0,
        current_cfi: None,
        created_at: now,
        updated_at: now,
        available: true,
        cover_data: cover_data_b64,
    };

    // Persist the raw metadata representation so reads project HTML -> plain text
    // exactly once (matching legacy rows and avoiding double-parsing literal tags/entities).
    if let Err(err) = do_insert_book(&book, metadata.cover_data.as_deref(), file_ref, cover_ref, db) {
        let _ = fs::remove_file(&dest);
        return Err(err);
    }
    book.description = book
        .description
        .as_deref()
        .and_then(crate::html::clean_description);

    log::info!("import_book: complete id={} title={:?}", book.id, book.title);
    Ok(book)
}

pub(crate) fn do_import_pdf(file_path: &str, db: &Db) -> AppResult<Book> {
    prepare_write_guard(db)?;

    let books_dir = db.data_dir.join("books");
    fs::create_dir_all(&books_dir)?;

    let book_id = uuid::Uuid::new_v4().to_string();
    let src = Path::new(file_path);

    let fallback_title = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled");
    // pdfium streams via Read+Seek so memory stays bounded regardless of
    // PDF size; copy_file_and_hash then streams the file to its destination
    // while computing SHA-256 with a bounded 64 KiB buffer outside the lock.
    let t1 = std::time::Instant::now();
    let extracted = extract_pdf(src, fallback_title);
    let t_extract = t1.elapsed();

    let filename = book_filename(&extracted.title, &book_id, "pdf");
    let dest = books_dir.join(&filename);
    let t2 = std::time::Instant::now();
    let file_ref = copy_file_and_hash(src, &dest, book_media_type(BookFormat::Pdf))?;
    let cover_ref = cover_ref_from_bytes(extracted.cover.as_deref())?;
    let t_copy = t2.elapsed();

    let now = chrono::Utc::now().timestamp_millis();
    let rel_file_path = format!("books/{}", filename);
    let cover_data_b64 = extracted.cover.as_deref().map(cover_blob_to_data_uri);

    let mut book = Book {
        id: book_id,
        title: extracted.title,
        author: extracted.author,
        description: extracted.description,
        cover_path: None,
        file_path: rel_file_path,
        format: "pdf".to_string(),
        genre: None,
        pages: Some(extracted.pages),
        status: "unread".to_string(),
        progress: 0,
        current_cfi: None,
        created_at: now,
        updated_at: now,
        available: true,
        cover_data: cover_data_b64,
    };

    if let Err(err) = do_insert_book(&book, extracted.cover.as_deref(), file_ref, cover_ref, db) {
        let _ = fs::remove_file(&dest);
        return Err(err);
    }
    book.description = book
        .description
        .as_deref()
        .and_then(crate::html::clean_description);

    log::info!(
        "import_book: complete id={} title={:?} format=pdf cover={} | extract={:?} copy={:?}",
        book.id,
        book.title,
        extracted.cover.is_some(),
        t_extract,
        t_copy,
    );
    Ok(book)
}

fn do_insert_book(
    book: &Book,
    cover_bytes: Option<&[u8]>,
    file_ref: ContentRef,
    cover_ref: Option<ContentRef>,
    db: &Db,
) -> AppResult<()> {
    let initial_position =
        normalize_reading_position(&book.status, book.progress, book.current_cfi.clone())?;
    let format = parse_book_format(&book.format);
    with_synced_tx(db, |tx, ctx| {
        tx.execute(
            "INSERT INTO books (id, title, author, description, cover_path, file_path, format, genre, pages, status, progress, current_cfi, created_at, updated_at, cover_data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                book.id,
                book.title,
                book.author,
                book.description,
                book.cover_path,
                book.file_path,
                book.format,
                book.genre,
                book.pages,
                book.status,
                book.progress,
                book.current_cfi,
                book.created_at,
                book.updated_at,
                cover_bytes,
            ],
        )?;
        ctx.record_book_created(
            tx,
            BookCreateInput {
                id: &book.id,
                format,
                file_ref: file_ref.clone(),
                cover_ref: cover_ref.clone(),
                created_at: book.created_at,
                title: &book.title,
                author: &book.author,
                description: book.description.as_deref(),
                genre: book.genre.as_deref(),
                initial_position: initial_position.clone(),
            },
        )?;
        Ok(())
    })
}

pub fn import_book(core: &Core, file_path: String) -> AppResult<Book> {
    let ext = file_path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_lowercase();
    log::info!("import_book: start file={file_path} format={ext}");
    let mut book = match ext.as_str() {
        "pdf" => do_import_pdf(&file_path, &core.db)?,
        _ => do_import_epub(&file_path, &core.db)?,
    };
    resolve_book_paths(&mut book, &core.db);
    Ok(book)
}


/// Shared query helper. Returns books with the **relative** `file_path`
/// and `cover_path` as stored in SQLite (`books/<slug>.epub`,
/// `covers/<id>.jpg`). The Tauri `list_books` wrapper resolves these to
/// absolute paths for the frontend; the MCP `list_books` tool returns
/// them as-is so the response doesn't leak this user's home directory
/// layout to AI clients.
/// Paginated response for `list_books`.
#[derive(Debug, serde::Serialize)]
pub struct BookPage {
    pub books: Vec<Book>,
    pub next_cursor: Option<String>,
    pub total: usize,
}

pub(crate) fn query_books(
    db: &Db,
    filter: Option<&str>,
    search: Option<&str>,
    collection_id: Option<&str>,
    cursor: Option<&str>,
    limit: usize,
) -> AppResult<BookPage> {
    let conn = db.reader();

    let use_collection = collection_id.is_some();
    let from_clause = if use_collection {
        "books INNER JOIN collection_books cb ON cb.book_id = books.id"
    } else {
        "books"
    };

    let mut conditions: Vec<String> = Vec::new();
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(cid) = collection_id {
        conditions.push("cb.collection_id = ?".to_string());
        param_values.push(Box::new(cid.to_string()));
    }

    if let Some(f) = filter {
        match f {
            "reading" | "finished" | "unread" => {
                conditions.push("books.status = ?".to_string());
                param_values.push(Box::new(f.to_string()));
            }
            "all" => {}
            genre => {
                conditions.push("books.genre = ?".to_string());
                param_values.push(Box::new(genre.to_string()));
            }
        }
    }

    if let Some(q) = search {
        if !q.is_empty() {
            conditions.push("(LOWER(books.title) LIKE ? OR LOWER(books.author) LIKE ?)".to_string());
            let pattern = format!("%{}%", q.to_lowercase());
            param_values.push(Box::new(pattern.clone()));
            param_values.push(Box::new(pattern));
        }
    }

    // Cursor: "updated_at:id" — books older than cursor position.
    if let Some(c) = cursor {
        if let Some((ts_str, cid)) = c.split_once(':') {
            if let Ok(ts) = ts_str.parse::<i64>() {
                conditions.push(
                    "(books.updated_at < ? OR (books.updated_at = ? AND books.id > ?))".to_string(),
                );
                param_values.push(Box::new(ts));
                param_values.push(Box::new(ts));
                param_values.push(Box::new(cid.to_string()));
            }
        }
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };

    // Count conditions = same as main conditions but without cursor.
    let count_where = {
        let mut cc: Vec<String> = Vec::new();
        if let Some(cid) = collection_id {
            cc.push("cb.collection_id = ?".to_string());
            let _ = cid;
        }
        if let Some(f) = filter {
            match f {
                "reading" | "finished" | "unread" => cc.push("books.status = ?".to_string()),
                "all" => {}
                _ => cc.push("books.genre = ?".to_string()),
            }
        }
        if search.is_some_and(|q| !q.is_empty()) {
            cc.push("(LOWER(books.title) LIKE ? OR LOWER(books.author) LIKE ?)".to_string());
        }
        if cc.is_empty() { String::new() } else { format!(" WHERE {}", cc.join(" AND ")) }
    };
    let count_sql = format!("SELECT COUNT(*) FROM {from_clause}{count_where}");
    let mut count_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(cid) = collection_id {
        count_params.push(Box::new(cid.to_string()));
    }
    if let Some(f) = filter {
        match f {
            "reading" | "finished" | "unread" | "all" => {
                if f != "all" { count_params.push(Box::new(f.to_string())); }
            }
            _ => { count_params.push(Box::new(f.to_string())); }
        }
    }
    if let Some(q) = search {
        if !q.is_empty() {
            let pattern = format!("%{}%", q.to_lowercase());
            count_params.push(Box::new(pattern.clone()));
            count_params.push(Box::new(pattern));
        }
    }
    let count_refs: Vec<&dyn rusqlite::types::ToSql> = count_params.iter().map(|p| p.as_ref()).collect();
    let total: usize = conn.query_row(&count_sql, count_refs.as_slice(), |r| r.get(0))?;

    // Main query with cursor + limit.
    let sql = format!(
        "SELECT books.id, books.title, books.author, books.description, books.cover_path, books.file_path, books.format, books.genre, books.pages, books.status, books.progress, books.current_cfi, books.created_at, books.updated_at, books.cover_data FROM {from_clause}{where_clause} ORDER BY books.updated_at DESC, books.id ASC LIMIT ?",
    );
    param_values.push(Box::new((limit + 1) as i64));

    let params_refs: Vec<&dyn rusqlite::types::ToSql> = param_values.iter().map(|p| p.as_ref()).collect();

    let mut stmt = conn.prepare(&sql)?;
    let mut books: Vec<Book> = stmt.query_map(params_refs.as_slice(), |row| {
        let cover_blob: Option<Vec<u8>> = row.get(14)?;
        let raw_description: Option<String> = row.get(3)?;
        Ok(Book {
            id: row.get(0)?,
            title: row.get(1)?,
            author: row.get(2)?,
            description: raw_description.and_then(|s| crate::html::clean_description(&s)),
            cover_path: row.get(4)?,
            file_path: row.get(5)?,
            format: row.get(6)?,
            genre: row.get(7)?,
            pages: row.get(8)?,
            status: row.get(9)?,
            progress: row.get(10)?,
            current_cfi: row.get(11)?,
            created_at: row.get(12)?,
            updated_at: row.get(13)?,
            available: true,
            cover_data: cover_blob.filter(|b| !b.is_empty()).map(|b| cover_blob_to_data_uri(&b)),
        })
    })?
    .collect::<Result<Vec<_>, _>>()?;

    let next_cursor = if books.len() > limit {
        books.truncate(limit);
        let last = &books[limit - 1];
        Some(format!("{}:{}", last.updated_at, last.id))
    } else {
        None
    };

    Ok(BookPage { books, next_cursor, total })
}

/// Shared query helper for the single-book lookup. Same relative-path
/// guarantee as `query_books`.
pub(crate) fn query_book(db: &Db, id: &str) -> AppResult<Book> {
    let conn = db.reader();
    let book = conn.query_row(
        "SELECT id, title, author, description, cover_path, file_path, format, genre, pages, status, progress, current_cfi, created_at, updated_at, cover_data FROM books WHERE id = ?1",
        params![id],
        |row| {
            let cover_blob: Option<Vec<u8>> = row.get(14)?;
            let raw_description: Option<String> = row.get(3)?;
            Ok(Book {
                id: row.get(0)?,
                title: row.get(1)?,
                author: row.get(2)?,
                description: raw_description.and_then(|s| crate::html::clean_description(&s)),
                cover_path: row.get(4)?,
                file_path: row.get(5)?,
                format: row.get(6)?,
                genre: row.get(7)?,
                pages: row.get(8)?,
                status: row.get(9)?,
                progress: row.get(10)?,
                current_cfi: row.get(11)?,
                created_at: row.get(12)?,
                updated_at: row.get(13)?,
                available: true,
                cover_data: cover_blob.filter(|b| !b.is_empty()).map(|b| cover_blob_to_data_uri(&b)),
            })
        },
    )?;
    Ok(book)
}

/// Lightweight book query for MCP — computes `has_cover` from the BLOB
/// without actually loading/encoding cover bytes. Prevents hundreds of
/// MB of wasted DB reads + base64 allocations when MCP lists 1000 books.
pub(crate) fn query_books_lite(
    db: &Db,
    filter: Option<&str>,
    search: Option<&str>,
    limit: usize,
) -> AppResult<Vec<Book>> {
    let conn = db.reader();
    let mut conditions: Vec<String> = Vec::new();
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(f) = filter {
        match f {
            "reading" | "finished" | "unread" => {
                conditions.push("status = ?".to_string());
                param_values.push(Box::new(f.to_string()));
            }
            "all" => {}
            genre => {
                conditions.push("genre = ?".to_string());
                param_values.push(Box::new(genre.to_string()));
            }
        }
    }
    if let Some(q) = search {
        if !q.is_empty() {
            conditions.push("(LOWER(title) LIKE ? OR LOWER(author) LIKE ?)".to_string());
            let pattern = format!("%{}%", q.to_lowercase());
            param_values.push(Box::new(pattern.clone()));
            param_values.push(Box::new(pattern));
        }
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };

    let sql = format!(
        "SELECT id, title, author, description, cover_path, file_path, format, genre, pages, status, progress, current_cfi, created_at, updated_at, (cover_data IS NOT NULL AND LENGTH(cover_data) > 0) AS has_cover FROM books{where_clause} ORDER BY updated_at DESC LIMIT ?",
    );
    param_values.push(Box::new(limit as i64));
    let params_refs: Vec<&dyn rusqlite::types::ToSql> = param_values.iter().map(|p| p.as_ref()).collect();

    let mut stmt = conn.prepare(&sql)?;
    let books = stmt
        .query_map(params_refs.as_slice(), |row| {
            let has_cover: bool = row.get(14)?;
            let raw_description: Option<String> = row.get(3)?;
            Ok(Book {
                id: row.get(0)?,
                title: row.get(1)?,
                author: row.get(2)?,
                description: raw_description.and_then(|s| crate::html::clean_description(&s)),
                cover_path: row.get(4)?,
                file_path: row.get(5)?,
                format: row.get(6)?,
                genre: row.get(7)?,
                pages: row.get(8)?,
                status: row.get(9)?,
                progress: row.get(10)?,
                current_cfi: row.get(11)?,
                created_at: row.get(12)?,
                updated_at: row.get(13)?,
                available: true,
                cover_data: if has_cover { Some("has_cover".to_string()) } else { None },
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(books)
}

const DEFAULT_PAGE_SIZE: usize = 20;

pub fn list_books(
    core: &Core,
    filter: Option<String>,
    search: Option<String>,
    collection_id: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
) -> AppResult<BookPage> {
    let page_size = limit.unwrap_or(DEFAULT_PAGE_SIZE);
    let mut page = query_books(
        &core.db,
        filter.as_deref(),
        search.as_deref(),
        collection_id.as_deref(),
        cursor.as_deref(),
        page_size,
    )?;
    for book in &mut page.books {
        resolve_book_paths(book, &core.db);
    }
    Ok(page)
}

#[derive(Debug, serde::Serialize)]
pub struct BookCounts {
    pub all: usize,
    pub reading: usize,
    pub finished: usize,
    pub unread: usize,
}

pub(crate) fn query_book_counts(db: &Db, collection_id: Option<&str>) -> AppResult<BookCounts> {
    let conn = db.reader();
    if let Some(cid) = collection_id {
        let all: usize = conn.query_row(
            "SELECT COUNT(*) FROM books b INNER JOIN collection_books cb ON cb.book_id = b.id WHERE cb.collection_id = ?1",
            params![cid],
            |r| r.get(0),
        )?;
        let reading: usize = conn.query_row(
            "SELECT COUNT(*) FROM books b INNER JOIN collection_books cb ON cb.book_id = b.id WHERE cb.collection_id = ?1 AND b.status = 'reading'",
            params![cid],
            |r| r.get(0),
        )?;
        let finished: usize = conn.query_row(
            "SELECT COUNT(*) FROM books b INNER JOIN collection_books cb ON cb.book_id = b.id WHERE cb.collection_id = ?1 AND b.status = 'finished'",
            params![cid],
            |r| r.get(0),
        )?;
        let unread: usize = conn.query_row(
            "SELECT COUNT(*) FROM books b INNER JOIN collection_books cb ON cb.book_id = b.id WHERE cb.collection_id = ?1 AND b.status = 'unread'",
            params![cid],
            |r| r.get(0),
        )?;
        return Ok(BookCounts { all, reading, finished, unread });
    }
    let all: usize = conn.query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))?;
    let reading: usize = conn.query_row(
        "SELECT COUNT(*) FROM books WHERE status = 'reading'", [], |r| r.get(0),
    )?;
    let finished: usize = conn.query_row(
        "SELECT COUNT(*) FROM books WHERE status = 'finished'", [], |r| r.get(0),
    )?;
    let unread: usize = conn.query_row(
        "SELECT COUNT(*) FROM books WHERE status = 'unread'", [], |r| r.get(0),
    )?;
    Ok(BookCounts { all, reading, finished, unread })
}

pub fn get_book_counts(core: &Core, collection_id: Option<String>) -> AppResult<BookCounts> {
    query_book_counts(&core.db, collection_id.as_deref())
}

pub fn get_book(core: &Core, id: String) -> AppResult<Book> {
    let mut book = query_book(&core.db, &id)?;
    resolve_book_paths(&mut book, &core.db);
    Ok(book)
}

pub(crate) fn do_delete_book_checked_with_prune(
    id: &str,
    expected_delete_token: Option<&str>,
    db: &Db,
) -> AppResult<(String, Vec<String>, crate::sync::reader_state::PrunedAncestors)> {
    with_synced_tx(db, |tx, ctx| {
        crate::sync::reader_state::ensure_no_unreviewed_survival_on(tx, "book", id)?;
        if let Some(expected_token) = expected_delete_token {
            let current_token =
                crate::sync::reader_state::compute_book_delete_token_on(tx, id)?;
            if current_token != expected_token {
                return Err(AppError::Other("sync_error:delete_stale".to_string()));
            }
        }
        let file_path: String = tx.query_row(
            "SELECT file_path FROM books WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        let mut collection_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT collection_id FROM collection_books WHERE book_id = ?1",
            )?;
            let rows = stmt
                .query_map(params![id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        if tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sync_collection_memberships')",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false)
        {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT collection_id FROM sync_collection_memberships WHERE book_id = ?1",
            )?;
            let sync_cols = stmt
                .query_map(params![id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for col_id in sync_cols {
                if !collection_ids.contains(&col_id) {
                    collection_ids.push(col_id);
                }
            }
        }
        ctx.record_book_deleted(tx, id)?;
        tx.execute(
            "DELETE FROM chat_messages WHERE chat_id IN (SELECT id FROM chats WHERE book_id = ?1)",
            params![id],
        )?;
        tx.execute("DELETE FROM chats WHERE book_id = ?1", params![id])?;
        tx.execute("DELETE FROM collection_books WHERE book_id = ?1", params![id])?;
        tx.execute("DELETE FROM highlights WHERE book_id = ?1", params![id])?;
        tx.execute("DELETE FROM bookmarks WHERE book_id = ?1", params![id])?;
        tx.execute("DELETE FROM vocab_words WHERE book_id = ?1", params![id])?;
        tx.execute("DELETE FROM book_settings WHERE book_id = ?1", params![id])?;
        tx.execute("DELETE FROM books WHERE id = ?1", params![id])?;

        let mut pruned = crate::sync::reader_state::PrunedAncestors::default();
        for col_id in &collection_ids {
            let step = crate::sync::reader_state::prune_newly_suppressed_ancestors_on(
                tx,
                None,
                Some(col_id),
                None,
            )?;
            pruned.affected.merge_from(&step.affected);
            pruned.deleted_book_files.extend(step.deleted_book_files);
        }
        Ok((file_path, collection_ids, pruned))
    })
}

pub(crate) fn do_delete_book_checked(
    id: &str,
    expected_delete_token: Option<&str>,
    db: &Db,
) -> AppResult<()> {
    let (file_path, _collection_ids, pruned) =
        do_delete_book_checked_with_prune(id, expected_delete_token, db)?;
    let mut files = vec![(id.to_string(), file_path)];
    files.extend(pruned.deleted_book_files);
    crate::sync::reader_state::unlink_pruned_book_files_on_db(db, &files);
    Ok(())
}

pub(crate) fn do_delete_book(id: &str, db: &Db) -> AppResult<()> {
    do_delete_book_checked(id, None, db)
}

pub fn delete_book_checked(
    core: &Core,
    id: String,
    expected_delete_token: Option<String>,
) -> AppResult<()> {
    let (file_path, collection_ids, pruned) =
        do_delete_book_checked_with_prune(&id, expected_delete_token.as_deref(), &core.db)?;
    crate::sync::reader_state::remove_open_sessions_for_book(core, &id);
    crate::sync::reader_state::unlink_pruned_book_files_on_db(
        &core.db,
        &[(id.clone(), file_path)],
    );
    let pruned_affected = crate::sync::reader_state::finalize_pruned_ancestors(core, pruned);
    let mut affected = crate::sync::reconcile::AffectedIds::default();
    affected.book_ids.insert(id);
    affected.collection_ids.extend(collection_ids);
    affected.merge_from(&pruned_affected);
    crate::sync::reader_state::emit_affected_ids(core, &affected);
    Ok(())
}

#[cfg(test)]
#[allow(dead_code)]
pub fn delete_book(core: &Core, id: String) -> AppResult<()> {
    delete_book_checked(core, id, None)
}

pub(crate) fn do_update_reading_progress_with_options(
    id: &str,
    progress: i32,
    cfi: Option<&str>,
    initial_layout: bool,
    db: &Db,
) -> AppResult<()> {
    let now = chrono::Utc::now().timestamp_millis();
    let clamped = progress.clamp(0, 100) as u8;
    let locator = cfi.map(str::to_string);
    with_synced_tx(db, |tx, ctx| {
        let current_row: Option<(String, i32, Option<String>)> = tx
            .query_row(
                "SELECT status, progress, current_cfi FROM books WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((status_raw, cur_progress, cur_cfi)) = current_row else {
            return Ok(());
        };
        let current = normalize_reading_position(&status_raw, cur_progress, cur_cfi)?;
        let next = if initial_layout {
            current.open()
        } else {
            current
                .relocate(clamped, locator.clone())
                .map_err(|e| AppError::Other(e.to_string()))?
        };
        let Some(next) = next else {
            return Ok(());
        };
        tx.execute(
            "UPDATE books SET status = ?1, progress = ?2, current_cfi = ?3, updated_at = ?4 WHERE id = ?5",
            params![
                next.status.as_str(),
                i32::from(next.progress),
                next.locator,
                now,
                id
            ],
        )?;
        ctx.record_reading_position(tx, id, next)?;
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn do_update_reading_progress(
    id: &str,
    progress: i32,
    cfi: Option<&str>,
    db: &Db,
) -> AppResult<()> {
    do_update_reading_progress_with_options(id, progress, cfi, false, db)
}

pub fn update_reading_progress(
    core: &Core,
    id: String,
    progress: i32,
    cfi: Option<String>,
    initial_layout: bool,
) -> AppResult<()> {
    update_reading_progress_with_session(core, id, progress, cfi, initial_layout, None)
}

pub fn update_reading_progress_with_session(
    core: &Core,
    id: String,
    progress: i32,
    cfi: Option<String>,
    initial_layout: bool,
    session_id: Option<String>,
) -> AppResult<()> {
    if let Some(sid) = session_id {
        return crate::sync::reader_state::update_reading_progress_in_session(
            core,
            &id,
            &sid,
            progress,
            cfi.as_deref(),
            initial_layout,
        );
    }
    do_update_reading_progress_with_options(&id, progress, cfi.as_deref(), initial_layout, &core.db)?;
    crate::sync::reader_state::emit_single_book_affected(core, &id);
    Ok(())
}

pub fn update_book_pages(core: &Core, id: String, pages: i32) -> AppResult<()> {
    let conn = core.db.conn.lock().map_err(|e| AppError::Other(e.to_string()))?;
    conn.execute(
        "UPDATE books SET pages = ?1 WHERE id = ?2",
        params![pages, id],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn do_mark_finished(id: &str, db: &Db) -> AppResult<()> {
    let _ = do_mark_finished_with_candidate(id, db)?;
    Ok(())
}

fn do_mark_finished_with_candidate(
    id: &str,
    db: &Db,
) -> AppResult<Option<(ReadingPosition, Option<crate::sync::merge::FieldCandidate<ReadingPosition>>)>>
{
    let now = chrono::Utc::now().timestamp_millis();
    with_synced_tx(db, |tx, ctx| {
        let current_row: Option<(String, i32, Option<String>)> = tx
            .query_row(
                "SELECT status, progress, current_cfi FROM books WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((status_raw, cur_progress, cur_cfi)) = current_row else {
            return Ok(None);
        };
        if status_raw == "finished" && cur_progress == 100 {
            return Ok(None);
        }
        let next = ReadingPosition::new(ReadingStatus::Finished, 100, cur_cfi)
            .map_err(|e| AppError::Other(e.to_string()))?;
        tx.execute(
            "UPDATE books SET status = 'finished', progress = 100, updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        let cand = ctx.record_reading_position_returning_candidate(tx, id, next.clone())?;
        Ok(Some((next, cand)))
    })
}

pub fn mark_finished(core: &Core, id: String) -> AppResult<()> {
    if let Some((next, cand)) = do_mark_finished_with_candidate(&id, &core.db)? {
        crate::sync::reader_state::update_open_sessions_for_book(
            core,
            &id,
            &next,
            cand.as_ref(),
        );
        crate::sync::reader_state::emit_single_book_affected(core, &id);
    }
    Ok(())
}

pub(crate) fn do_update_book(
    id: &str,
    title: Option<&str>,
    author: Option<&str>,
    genre: Option<&str>,
    status: Option<&str>,
    db: &Db,
) -> AppResult<Book> {
    let (book, _) = do_update_book_with_pos(id, title, author, genre, status, db)?;
    Ok(book)
}

#[allow(clippy::type_complexity)]
fn do_update_book_with_pos(
    id: &str,
    title: Option<&str>,
    author: Option<&str>,
    genre: Option<&str>,
    status: Option<&str>,
    db: &Db,
) -> AppResult<(
    Book,
    Option<(
        ReadingPosition,
        Option<crate::sync::merge::FieldCandidate<ReadingPosition>>,
    )>,
)> {
    let parsed_status = match status {
        Some(s) => Some(parse_reading_status(s)?),
        None => None,
    };
    let now = chrono::Utc::now().timestamp_millis();
    let updated_pos = with_synced_tx(db, |tx, ctx| {
        let (cur_title, cur_author, cur_genre, cur_status, cur_progress, cur_cfi): (
            String,
            String,
            Option<String>,
            String,
            i32,
            Option<String>,
        ) = tx.query_row(
            "SELECT title, author, genre, status, progress, current_cfi FROM books WHERE id = ?1",
            params![id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?;

        if let Some(t) = title {
            if t != cur_title {
                tx.execute(
                    "UPDATE books SET title = ?1, updated_at = ?2 WHERE id = ?3",
                    params![t, now, id],
                )?;
                ctx.record_book_title(tx, id, t.to_string())?;
            }
        }
        if let Some(a) = author {
            if a != cur_author {
                tx.execute(
                    "UPDATE books SET author = ?1, updated_at = ?2 WHERE id = ?3",
                    params![a, now, id],
                )?;
                ctx.record_book_author(tx, id, a.to_string())?;
            }
        }
        if let Some(g) = genre {
            if cur_genre.as_deref() != Some(g) {
                tx.execute(
                    "UPDATE books SET genre = ?1, updated_at = ?2 WHERE id = ?3",
                    params![g, now, id],
                )?;
                ctx.record_book_genre(tx, id, Some(g.to_string()))?;
            }
        }
        let mut pos_update = None;
        if let Some(target_status) = parsed_status {
            let current_pos = normalize_reading_position(&cur_status, cur_progress, cur_cfi)?;
            let next_pos = match target_status {
                ReadingStatus::Finished => current_pos.mark_finished(),
                ReadingStatus::Unread => current_pos.mark_unread(),
                ReadingStatus::Reading => current_pos.mark_reading(),
            };
            if let Some(next) = next_pos {
                tx.execute(
                    "UPDATE books SET status = ?1, progress = ?2, updated_at = ?3 WHERE id = ?4",
                    params![next.status.as_str(), i32::from(next.progress), now, id],
                )?;
                let cand = ctx.record_reading_position_returning_candidate(tx, id, next.clone())?;
                pos_update = Some((next, cand));
            } else if target_status == ReadingStatus::Finished && cur_progress != 100 {
                tx.execute(
                    "UPDATE books SET status = 'finished', progress = 100, updated_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
                let cand =
                    ctx.record_reading_position_returning_candidate(tx, id, current_pos.clone())?;
                pos_update = Some((current_pos, cand));
            }
        }
        Ok(pos_update)
    })?;
    Ok((query_book(db, id)?, updated_pos))
}

pub fn update_book_status(core: &Core, id: String, status: String) -> AppResult<()> {
    let (_, pos_update) = do_update_book_with_pos(&id, None, None, None, Some(&status), &core.db)?;
    if let Some((next, cand)) = pos_update {
        crate::sync::reader_state::update_open_sessions_for_book(
            core,
            &id,
            &next,
            cand.as_ref(),
        );
    }
    crate::sync::reader_state::emit_single_book_affected(core, &id);
    Ok(())
}

pub fn update_book_metadata(
    core: &Core,
    id: String,
    title: String,
    author: String,
) -> AppResult<()> {
    do_update_book(&id, Some(&title), Some(&author), None, None, &core.db)?;
    crate::sync::reader_state::emit_single_book_affected(core, &id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use rusqlite::params;
    use tempfile::TempDir;

    /// Regression: slugify of a CJK title used to panic when the
    /// 60-byte truncation point landed mid-codepoint. The user-facing
    /// symptom was `import_book` hanging forever (Tauri's command
    /// runtime swallows the panic so the spinner never resolves).
    /// This particular title — "百年孤独 (root edition note)" — slugs
    /// to exactly 62 bytes so the cut at byte 60 falls inside the
    /// last `删` character.
    #[test]
    fn slugify_does_not_panic_on_cjk_title_at_byte_boundary() {
        let title = "百年孤独(根据马尔克斯指定版本翻译,未做任何增删)";
        let slug = slugify(title);
        // Must be valid UTF-8 (the .to_string() in slugify would have
        // panicked if the slice were invalid) and not empty.
        assert!(!slug.is_empty());
        assert!(slug.chars().count() > 0);
        // Must round-trip into book_filename without panicking.
        let _ = book_filename(title, "abcdef0123456789", "epub");
    }

    /// ASCII titles still get a meaningful slug after the truncation
    /// fix (regression safety on the common path).
    #[test]
    fn slugify_truncates_long_ascii_at_word_boundary() {
        let title = "the quick brown fox jumps over the lazy dog and then keeps on running";
        let slug = slugify(title);
        assert!(slug.len() <= 60);
        assert!(slug.starts_with("the-quick-brown-fox"));
        assert!(!slug.ends_with('-'));
    }

    fn setup() -> (TempDir, Db) {
        let dir = TempDir::new().unwrap();
        let db = Db::init(dir.path()).unwrap();
        (dir, db)
    }

    fn insert_book(db: &Db, id: &str, format: &str) {
        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, format, status, progress, created_at, updated_at)
             VALUES (?1, 'Test', 'Author', 'books/test.epub', ?2, 'reading', 0, ?3, ?3)",
            params![id, format, now],
        ).unwrap();
    }

    #[test]
    fn test_format_defaults_to_epub() {
        let (_dir, db) = setup();
        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, status, progress, created_at, updated_at)
             VALUES ('b1', 'Test', 'Author', 'books/test.epub', 'reading', 0, ?1, ?1)",
            params![now],
        ).unwrap();

        let format: String = conn.query_row(
            "SELECT format FROM books WHERE id = 'b1'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(format, "epub");
    }

    #[test]
    fn test_format_pdf() {
        let (_dir, db) = setup();
        insert_book(&db, "b1", "pdf");

        let conn = db.conn.lock().unwrap();
        let format: String = conn.query_row(
            "SELECT format FROM books WHERE id = 'b1'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(format, "pdf");
    }

    #[test]
    fn test_import_pdf_inserts_with_correct_format() {
        let (dir, db) = setup();

        let src_path = dir.path().join("test.pdf");
        fs::write(&src_path, b"%PDF-1.4 fake content").unwrap();

        let conn = db.conn.lock().unwrap();
        let book_id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp_millis();
        let rel_file_path = format!("books/{}.pdf", book_id);

        let dest = dir.path().join("books").join(format!("{}.pdf", book_id));
        fs::copy(&src_path, &dest).unwrap();

        conn.execute(
            "INSERT INTO books (id, title, author, file_path, format, status, progress, pages, created_at, updated_at)
             VALUES (?1, 'My PDF', 'PDF Author', ?2, 'pdf', 'unread', 0, 42, ?3, ?3)",
            params![book_id, rel_file_path, now],
        ).unwrap();

        let (title, format, pages): (String, String, i32) = conn.query_row(
            "SELECT title, format, pages FROM books WHERE id = ?1",
            params![book_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();

        assert_eq!(title, "My PDF");
        assert_eq!(format, "pdf");
        assert_eq!(pages, 42);
        assert!(dest.exists());
    }

    #[test]
    fn test_import_pdf_with_cover() {
        let (_dir, db) = setup();
        let book_id = "cover-test";
        let cover_bytes = b"\x89PNG fake png data";

        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();

        conn.execute(
            "INSERT INTO books (id, title, author, file_path, format, cover_data, status, progress, created_at, updated_at)
             VALUES (?1, 'PDF With Cover', 'Author', 'books/test.pdf', 'pdf', ?2, 'unread', 0, ?3, ?3)",
            params![book_id, cover_bytes.as_slice(), now],
        ).unwrap();

        let db_cover: Option<Vec<u8>> = conn.query_row(
            "SELECT cover_data FROM books WHERE id = ?1",
            params![book_id],
            |r| r.get(0),
        ).unwrap();

        assert_eq!(db_cover.as_deref(), Some(cover_bytes.as_slice()));
    }

    #[test]
    fn test_list_books_returns_format() {
        let (_dir, db) = setup();
        insert_book(&db, "b1", "epub");
        insert_book(&db, "b2", "pdf");

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, author, description, cover_path, file_path, format, genre, pages, status, progress, current_cfi, created_at, updated_at FROM books ORDER BY id",
        ).unwrap();
        let books: Vec<Book> = stmt.query_map([], |row| {
            Ok(Book {
                id: row.get(0)?,
                title: row.get(1)?,
                author: row.get(2)?,
                description: row.get(3)?,
                cover_path: row.get(4)?,
                file_path: row.get(5)?,
                format: row.get(6)?,
                genre: row.get(7)?,
                pages: row.get(8)?,
                status: row.get(9)?,
                progress: row.get(10)?,
                current_cfi: row.get(11)?,
                created_at: row.get(12)?,
                updated_at: row.get(13)?,
                available: true,
                cover_data: None,
            })
        }).unwrap().collect::<Result<Vec<_>, _>>().unwrap();

        assert_eq!(books.len(), 2);
        assert_eq!(books[0].format, "epub");
        assert_eq!(books[1].format, "pdf");
    }

    #[test]
    fn test_import_pdf_none_author_defaults() {
        let (_dir, db) = setup();
        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();

        // Simulate import_pdf with author = None — exercise the same fallback
        // expression the command uses without literally writing
        // `None.unwrap_or_else(...)`, which clippy now flags.
        fn resolve(author: Option<String>) -> String {
            author.unwrap_or_else(|| "Unknown Author".to_string())
        }
        let resolved_author = resolve(None);

        conn.execute(
            "INSERT INTO books (id, title, author, file_path, format, status, progress, created_at, updated_at)
             VALUES ('b1', 'No Author PDF', ?1, 'books/test.pdf', 'pdf', 'unread', 0, ?2, ?2)",
            params![resolved_author, now],
        ).unwrap();

        let author_val: String = conn.query_row(
            "SELECT author FROM books WHERE id = 'b1'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(author_val, "Unknown Author");
    }

    #[test]
    fn test_import_pdf_with_all_metadata() {
        let (dir, db) = setup();

        let src = dir.path().join("academic-paper.pdf");
        fs::write(&src, b"%PDF-1.7 fake").unwrap();

        let book_id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp_millis();
        let rel_path = format!("books/{}.pdf", book_id);
        let cover_bytes = b"\x89PNG fake cover";

        let dest = dir.path().join("books").join(format!("{}.pdf", book_id));
        fs::copy(&src, &dest).unwrap();

        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO books (id, title, author, description, file_path, format, pages, status, progress, created_at, updated_at, cover_data)
             VALUES (?1, 'Deep Learning', 'Ian Goodfellow, Yoshua Bengio', 'A comprehensive textbook', ?2, 'pdf', 800, 'unread', 0, ?3, ?3, ?4)",
            params![book_id, rel_path, now, cover_bytes.as_slice()],
        ).unwrap();

        let (title, author, desc, format, pages, has_cover): (String, String, Option<String>, String, Option<i32>, bool) = conn.query_row(
            "SELECT title, author, description, format, pages, (cover_data IS NOT NULL) FROM books WHERE id = ?1",
            params![book_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        ).unwrap();

        assert_eq!(title, "Deep Learning");
        assert_eq!(author, "Ian Goodfellow, Yoshua Bengio");
        assert_eq!(desc, Some("A comprehensive textbook".to_string()));
        assert_eq!(format, "pdf");
        assert_eq!(pages, Some(800));
        assert!(has_cover);
        assert!(dest.exists());
    }

    #[test]
    fn test_update_metadata_title_and_author() {
        let (_dir, db) = setup();
        insert_book(&db, "b1", "epub");

        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE books SET title = ?1, author = ?2, updated_at = ?3 WHERE id = ?4",
            params!["New Title", "New Author", now, "b1"],
        ).unwrap();

        let (title, author): (String, String) = conn.query_row(
            "SELECT title, author FROM books WHERE id = 'b1'", [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(title, "New Title");
        assert_eq!(author, "New Author");
    }

    #[test]
    fn test_update_metadata_title_only() {
        let (_dir, db) = setup();
        insert_book(&db, "b1", "epub");

        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE books SET title = ?1, author = ?2, updated_at = ?3 WHERE id = ?4",
            params!["Changed Title", "Author", now, "b1"],
        ).unwrap();

        let (title, author): (String, String) = conn.query_row(
            "SELECT title, author FROM books WHERE id = 'b1'", [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(title, "Changed Title");
        assert_eq!(author, "Author"); // unchanged (same value passed)
    }

    #[test]
    fn test_update_metadata_updates_timestamp() {
        let (_dir, db) = setup();
        insert_book(&db, "b1", "epub");

        let conn = db.conn.lock().unwrap();
        let before: i64 = conn.query_row(
            "SELECT updated_at FROM books WHERE id = 'b1'", [], |r| r.get(0),
        ).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(10));
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE books SET title = ?1, author = ?2, updated_at = ?3 WHERE id = ?4",
            params!["New", "New", now, "b1"],
        ).unwrap();

        let after: i64 = conn.query_row(
            "SELECT updated_at FROM books WHERE id = 'b1'", [], |r| r.get(0),
        ).unwrap();
        assert_ne!(before, after);
    }

    #[test]
    fn test_update_metadata_nonexistent_book() {
        let (_dir, db) = setup();

        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let rows = conn.execute(
            "UPDATE books SET title = ?1, author = ?2, updated_at = ?3 WHERE id = ?4",
            params!["Title", "Author", now, "nonexistent"],
        ).unwrap();
        assert_eq!(rows, 0); // no rows affected
    }

    #[test]
    fn test_get_book_returns_format() {
        let (_dir, db) = setup();
        insert_book(&db, "b1", "pdf");

        let conn = db.conn.lock().unwrap();
        let book: Book = conn.query_row(
            "SELECT id, title, author, description, cover_path, file_path, format, genre, pages, status, progress, current_cfi, created_at, updated_at FROM books WHERE id = 'b1'",
            [],
            |row| Ok(Book {
                id: row.get(0)?, title: row.get(1)?, author: row.get(2)?,
                description: row.get(3)?, cover_path: row.get(4)?, file_path: row.get(5)?,
                format: row.get(6)?, genre: row.get(7)?, pages: row.get(8)?,
                status: row.get(9)?, progress: row.get(10)?, current_cfi: row.get(11)?,
                created_at: row.get(12)?, updated_at: row.get(13)?, available: true, cover_data: None,
            }),
        ).unwrap();

        assert_eq!(book.format, "pdf");
        assert_eq!(book.id, "b1");
    }

    // -----------------------------------------------------------------------
    // Pagination
    // -----------------------------------------------------------------------

    fn insert_book_with_ts(db: &Db, id: &str, status: &str, updated_at: i64) {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO books (id, title, author, file_path, format, status, progress, created_at, updated_at)
             VALUES (?1, ?2, 'Author', 'books/test.epub', 'epub', ?3, 0, ?4, ?4)",
            params![id, format!("Book {id}"), status, updated_at],
        ).unwrap();
    }

    #[test]
    fn pagination_returns_first_page() {
        let (_dir, db) = setup();
        for i in 0..5 {
            insert_book_with_ts(&db, &format!("b{i}"), "reading", 1000 + i);
        }
        let page = query_books(&db, None, None, None, None, 3).unwrap();
        assert_eq!(page.books.len(), 3);
        assert_eq!(page.total, 5);
        assert!(page.next_cursor.is_some());
    }

    #[test]
    fn pagination_cursor_returns_next_page() {
        let (_dir, db) = setup();
        for i in 0..5 {
            insert_book_with_ts(&db, &format!("b{i}"), "reading", 1000 + i);
        }
        let page1 = query_books(&db, None, None, None, None, 3).unwrap();
        let page2 = query_books(&db, None, None, None, page1.next_cursor.as_deref(), 3).unwrap();
        assert_eq!(page2.books.len(), 2);
        assert_eq!(page2.total, 5);
        assert!(page2.next_cursor.is_none());
    }

    #[test]
    fn pagination_no_more_pages() {
        let (_dir, db) = setup();
        for i in 0..3 {
            insert_book_with_ts(&db, &format!("b{i}"), "reading", 1000 + i);
        }
        let page = query_books(&db, None, None, None, None, 5).unwrap();
        assert_eq!(page.books.len(), 3);
        assert!(page.next_cursor.is_none());
    }

    #[test]
    fn pagination_filter_by_status() {
        let (_dir, db) = setup();
        insert_book_with_ts(&db, "b1", "reading", 1000);
        insert_book_with_ts(&db, "b2", "finished", 1001);
        insert_book_with_ts(&db, "b3", "reading", 1002);
        let page = query_books(&db, Some("reading"), None, None, None, 10).unwrap();
        assert_eq!(page.books.len(), 2);
        assert_eq!(page.total, 2);
    }

    #[test]
    fn pagination_search() {
        let (_dir, db) = setup();
        insert_book_with_ts(&db, "b1", "reading", 1000);
        insert_book_with_ts(&db, "b2", "reading", 1001);
        let page = query_books(&db, None, Some("Book b1"), None, None, 10).unwrap();
        assert_eq!(page.books.len(), 1);
        assert_eq!(page.books[0].id, "b1");
    }

    #[test]
    fn pagination_collection_filter() {
        let (_dir, db) = setup();
        insert_book_with_ts(&db, "b1", "reading", 1000);
        insert_book_with_ts(&db, "b2", "reading", 1001);
        insert_book_with_ts(&db, "b3", "reading", 1002);
        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device)
             VALUES ('c1', 'Fiction', 0, ?1, ?1, 'dev')",
            params![now],
        ).unwrap();
        conn.execute(
            "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device)
             VALUES ('c1', 'b1', ?1, ?1, 'dev')",
            params![now],
        ).unwrap();
        conn.execute(
            "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device)
             VALUES ('c1', 'b3', ?1, ?1, 'dev')",
            params![now],
        ).unwrap();
        drop(conn);
        let page = query_books(&db, None, None, Some("c1"), None, 10).unwrap();
        assert_eq!(page.books.len(), 2);
        assert_eq!(page.total, 2);
    }

    #[test]
    fn pagination_collection_with_cursor() {
        let (_dir, db) = setup();
        for i in 0..5 {
            insert_book_with_ts(&db, &format!("b{i}"), "reading", 1000 + i);
        }
        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device)
             VALUES ('c1', 'All Five', 0, ?1, ?1, 'dev')",
            params![now],
        ).unwrap();
        for i in 0..5 {
            conn.execute(
                "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device)
                 VALUES ('c1', ?1, ?2, ?2, 'dev')",
                params![format!("b{i}"), now],
            ).unwrap();
        }
        drop(conn);
        let page1 = query_books(&db, None, None, Some("c1"), None, 3).unwrap();
        assert_eq!(page1.books.len(), 3);
        assert_eq!(page1.total, 5);
        assert!(page1.next_cursor.is_some());
        let page2 = query_books(&db, None, None, Some("c1"), page1.next_cursor.as_deref(), 3).unwrap();
        assert_eq!(page2.books.len(), 2);
        assert!(page2.next_cursor.is_none());
    }

    /// Build a minimal one-page PDF on disk. The page has a single
    /// filled rectangle so pdfium has something visible to rasterize —
    /// otherwise an empty page is technically valid but bitmap output
    /// could be all-white in a way that depends on background fill
    /// semantics we don't want to depend on.
    fn write_fixture_pdf(path: &std::path::Path) {
        write_fixture_pdf_with_subject(path, None);
    }

    fn write_fixture_pdf_with_subject(path: &std::path::Path, subject: Option<&str>) {
        use lopdf::content::{Content, Operation};
        use lopdf::{Document, Object, Stream, dictionary};

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let content = Content {
            operations: vec![
                Operation::new("q", vec![]),
                Operation::new("rg", vec![0.2.into(), 0.4.into(), 0.8.into()]),
                Operation::new("re", vec![100.into(), 100.into(), 200.into(), 300.into()]),
                Operation::new("f", vec![]),
                Operation::new("Q", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {},
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        if let Some(subj) = subject {
            let info_id = doc.add_object(dictionary! {
                "Subject" => Object::string_literal(subj),
            });
            doc.trailer.set("Info", info_id);
        }
        doc.save(path).unwrap();
    }

    #[test]
    fn extract_pdf_renders_cover_for_valid_pdf() {
        let dir = TempDir::new().unwrap();
        let pdf = dir.path().join("fixture.pdf");
        write_fixture_pdf(&pdf);

        let out = extract_pdf(&pdf, "fallback");
        let cover = out.cover.expect("cover should be populated");
        // JPEG magic: FF D8 FF
        assert_eq!(&cover[..3], &[0xFF, 0xD8, 0xFF]);
        let decoded = image::load_from_memory(&cover).expect("output decodes as image");
        assert!(decoded.width() > 100 && decoded.height() > 100);
        assert_eq!(out.pages, 1);
    }

    #[test]
    fn extract_pdf_returns_fallback_for_corrupt_pdf() {
        let dir = TempDir::new().unwrap();
        let bogus = dir.path().join("bogus.pdf");
        std::fs::write(&bogus, b"this is not a PDF").unwrap();
        let out = extract_pdf(&bogus, "myfile");
        assert_eq!(out.title, "myfile");
        assert_eq!(out.author, "Unknown Author");
        assert_eq!(out.pages, 0);
        assert!(out.cover.is_none());
    }

    #[test]
    fn extract_pdf_returns_fallback_for_missing_file() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("nope.pdf");
        let out = extract_pdf(&missing, "myfile");
        assert_eq!(out.title, "myfile");
        assert!(out.cover.is_none());
    }

    #[test]
    fn do_import_pdf_populates_cover_data() {
        let (dir, db) = setup();
        let pdf = dir.path().join("fixture.pdf");
        write_fixture_pdf(&pdf);

        let book = do_import_pdf(pdf.to_str().unwrap(), &db).unwrap();
        assert_eq!(book.format, "pdf");
        assert!(book.cover_data.is_some(), "cover_data should be populated");

        let conn = db.conn.lock().unwrap();
        let stored: Option<Vec<u8>> = conn
            .query_row(
                "SELECT cover_data FROM books WHERE id = ?1",
                params![book.id],
                |r| r.get(0),
            )
            .unwrap();
        let bytes = stored.expect("cover_data BLOB present");
        assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF], "stored bytes are JPEG");
    }

    #[test]
    fn query_book_counts_reports_all_statuses() {
        let (_dir, db) = setup();
        let empty = query_book_counts(&db, None).unwrap();
        assert_eq!(empty.all, 0);
        assert_eq!(empty.reading, 0);
        assert_eq!(empty.finished, 0);
        assert_eq!(empty.unread, 0);

        insert_book_with_ts(&db, "b1", "reading", 1000);
        insert_book_with_ts(&db, "b2", "finished", 1001);
        insert_book_with_ts(&db, "b3", "unread", 1002);
        insert_book_with_ts(&db, "b4", "unread", 1003);

        let counts = query_book_counts(&db, None).unwrap();
        assert_eq!(counts.all, 4);
        assert_eq!(counts.reading, 1);
        assert_eq!(counts.finished, 1);
        assert_eq!(counts.unread, 2);

        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO collections (id, name, sort_order, created_at, updated_at, updated_by_device)
             VALUES ('c1', 'Sci-Fi', 0, ?1, ?1, 'dev')",
            params![now],
        ).unwrap();
        for bid in ["b1", "b3"] {
            conn.execute(
                "INSERT INTO collection_books (collection_id, book_id, created_at, updated_at, updated_by_device)
                 VALUES ('c1', ?1, ?2, ?2, 'dev')",
                params![bid, now],
            ).unwrap();
        }
        drop(conn);

        let coll_counts = query_book_counts(&db, Some("c1")).unwrap();
        assert_eq!(coll_counts.all, 2);
        assert_eq!(coll_counts.reading, 1);
        assert_eq!(coll_counts.finished, 0);
        assert_eq!(coll_counts.unread, 1);
    }

    #[test]
    fn book_queries_clean_legacy_html_descriptions() {
        let (_dir, db) = setup();
        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO books (id, title, author, description, file_path, format, status, progress, created_at, updated_at)
             VALUES (?1, 'Witcher 1', 'Andrzej Sapkowski', ?2, 'books/w1.epub', 'epub', 'unread', 0, ?3, ?3)",
            params![
                "b-html",
                r#"<div> <p style="font-family: 'Amazon Ember'"><strong>Introducing Geralt &amp; Ciri.</strong></p><p>Next line.</p></div>"#,
                now + 1
            ],
        ).unwrap();
        conn.execute(
            "INSERT INTO books (id, title, author, description, file_path, format, status, progress, created_at, updated_at)
             VALUES (?1, 'Empty Markup', 'Author', ?2, 'books/empty.epub', 'epub', 'unread', 0, ?3, ?3)",
            params!["b-empty", "<div><p>&nbsp;<br/></p></div>", now],
        ).unwrap();
        drop(conn);

        let expected = Some("Introducing Geralt & Ciri. Next line.");

        let page = query_books(&db, None, None, None, None, 10).unwrap();
        assert_eq!(page.books.len(), 2);
        assert_eq!(page.books[0].id, "b-html");
        assert_eq!(page.books[0].description.as_deref(), expected);
        assert_eq!(page.books[1].id, "b-empty");
        assert_eq!(page.books[1].description, None);

        let single = query_book(&db, "b-html").unwrap();
        assert_eq!(single.description.as_deref(), expected);
        assert_eq!(query_book(&db, "b-empty").unwrap().description, None);

        let lite = query_books_lite(&db, None, None, 10).unwrap();
        assert_eq!(lite[0].description.as_deref(), expected);
        assert_eq!(lite[1].description, None);
    }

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

    fn write_fixture_epub(path: &std::path::Path, xml_escaped_description: &str) {
        use std::io::Write;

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
    <dc:identifier id="uid">urn:uuid:12345</dc:identifier>
    <dc:title>Witcher 1: The Last Wish</dc:title>
    <dc:creator>Andrzej Sapkowski</dc:creator>
    <dc:language>en</dc:language>
    <dc:description>{xml_escaped_description}</dc:description>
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
        let ch1 = b"<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>Hi</p></body></html>";
        let ncx = br#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap><navPoint id="n1" playOrder="1"><navLabel><text>Ch 1</text></navLabel><content src="ch1.xhtml"/></navPoint></navMap>
</ncx>"#;

        let entries: [(&str, &[u8]); 5] = [
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container_xml),
            ("OEBPS/content.opf", opf.as_bytes()),
            ("OEBPS/ch1.xhtml", ch1),
            ("OEBPS/toc.ncx", ncx),
        ];

        let mut buf = Vec::new();
        let mut central = Vec::new();

        for (name, data) in entries {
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
        let count = entries.len() as u16;
        buf.extend_from_slice(&central);

        buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&central_size.to_le_bytes());
        buf.extend_from_slice(&central_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());

        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(&buf).unwrap();
    }

    #[test]
    fn import_epub_cleans_description_once_and_agrees_with_all_queries() {
        let (dir, db) = setup();
        let epub_path = dir.path().join("escaped-tags.epub");
        // After OPF XML decoding, dc:description is:
        // <p>Learn &lt;script&gt; safely &amp;copy;. The rest of the summary.</p>
        write_fixture_epub(
            &epub_path,
            "&lt;p&gt;Learn &amp;lt;script&amp;gt; safely &amp;amp;copy;. The rest of the summary.&lt;/p&gt;",
        );

        let imported = do_import_epub(epub_path.to_str().unwrap(), &db).unwrap();
        let expected = Some("Learn <script> safely &copy;. The rest of the summary.");

        assert_eq!(imported.description.as_deref(), expected);

        // Storage preserves the raw representation so reads parse it only once.
        let stored: Option<String> = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT description FROM books WHERE id = ?1",
                params![imported.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stored.as_deref(),
            Some("<p>Learn &lt;script&gt; safely &amp;copy;. The rest of the summary.</p>")
        );

        let listed = query_books(&db, None, None, None, None, 10).unwrap();
        assert_eq!(listed.books[0].description.as_deref(), expected);

        let fetched = query_book(&db, &imported.id).unwrap();
        assert_eq!(fetched.description.as_deref(), expected);

        let lite = query_books_lite(&db, None, None, 10).unwrap();
        assert_eq!(lite[0].description.as_deref(), expected);
    }

    #[test]
    fn import_pdf_cleans_html_subject_once_and_agrees_with_all_queries() {
        let (dir, db) = setup();
        let pdf_path = dir.path().join("html-subject.pdf");
        let raw_subject =
            "<p>Guide to &lt;script&gt; &amp;copy; and <strong>HTML</strong> &mdash; notes.</p>";
        write_fixture_pdf_with_subject(&pdf_path, Some(raw_subject));

        let imported = do_import_pdf(pdf_path.to_str().unwrap(), &db).unwrap();
        let expected = Some("Guide to <script> &copy; and HTML \u{2014} notes.");

        assert_eq!(imported.description.as_deref(), expected);

        let listed = query_books(&db, None, None, None, None, 10).unwrap();
        assert_eq!(listed.books[0].description.as_deref(), expected);

        let fetched = query_book(&db, &imported.id).unwrap();
        assert_eq!(fetched.description.as_deref(), expected);

        let lite = query_books_lite(&db, None, None, 10).unwrap();
        assert_eq!(lite[0].description.as_deref(), expected);
    }

    #[test]
    fn resolve_book_paths_sets_available_from_local_file_existence() {
        let (dir, db) = setup();
        insert_book(&db, "b1", "epub");

        let mut missing = query_book(&db, "b1").unwrap();
        resolve_book_paths(&mut missing, &db);
        assert!(!missing.available);

        fs::write(dir.path().join("books/test.epub"), b"epub").unwrap();
        let mut present = query_book(&db, "b1").unwrap();
        resolve_book_paths(&mut present, &db);
        assert!(present.available);
    }
}
