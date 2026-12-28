//! Process-wide PDFium binding.
//!
//! Both the Electron desktop app (`quill-node`) and the `quill-mcp` stdio
//! subprocess share the same executable layout, so the same path-resolution
//! logic works in both contexts. The dylib is loaded lazily on first call to
//! `with_pdfium` and reused for the lifetime of the process behind one mutex.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use pdfium_render::prelude::*;

static CONFIGURED_PDFIUM_PATH: OnceLock<PathBuf> = OnceLock::new();
static PDFIUM: OnceLock<Result<Pdfium, String>> = OnceLock::new();
// libpdfium is not thread-safe; serialize initialization, parsing, rendering,
// and document teardown behind one process-wide lock.
static PDFIUM_LOCK: Mutex<()> = Mutex::new(());

pub fn set_configured_path(path: PathBuf) {
    let _ = CONFIGURED_PDFIUM_PATH.set(path);
}

/// Runs `f` with exclusive access to the process-wide `Pdfium` instance, or
/// returns an error string suitable for logging. All `PdfDocument` values
/// created inside `f` must be dropped before returning so PDFium C++ state is
/// never accessed concurrently across threads.
pub fn with_pdfium<R>(f: impl FnOnce(&Pdfium) -> R) -> Result<R, &'static str> {
    let _guard = PDFIUM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let result = PDFIUM.get_or_init(|| {
        let path = locate_pdfium_lib().ok_or_else(|| {
            "could not locate pdfium dylib next to executable or in bundle".to_string()
        })?;
        let bindings = Pdfium::bind_to_library(&path)
            .map_err(|e| format!("Pdfium::bind_to_library({}): {e}", path.display()))?;
        Ok(Pdfium::new(bindings))
    });
    match result.as_ref() {
        Ok(pdfium) => Ok(f(pdfium)),
        Err(msg) => Err(msg.as_str()),
    }
}

fn locate_pdfium_lib() -> Option<PathBuf> {
    if let Some(configured) = CONFIGURED_PDFIUM_PATH.get() {
        if configured.exists() {
            return Some(configured.clone());
        }
    }

    let lib_name = Pdfium::pdfium_platform_library_name();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            // 1. Alongside the executable. Windows installer, Linux, dev `cargo run`
            //    if the dylib was copied into target/.
            let candidate = exe_dir.join(&lib_name);
            if candidate.exists() {
                return Some(candidate);
            }
            // 2. macOS .app bundle: Contents/MacOS/quill → Contents/Resources/<lib>
            let bundle_resources = exe_dir.join("..").join("Resources").join(&lib_name);
            if bundle_resources.exists() {
                return Some(bundle_resources);
            }
            // 3. macOS .app bundle alternate: Contents/Frameworks/
            let bundle_frameworks = exe_dir.join("..").join("Frameworks").join(&lib_name);
            if bundle_frameworks.exists() {
                return Some(bundle_frameworks);
            }
        }
    }

    // 4. Dev fallback: build.rs emits PDFIUM_DEV_LIB_PATH pointing at the
    //    binary it downloaded into crates/quill-core/binaries/<target>/. This is
    //    what cargo test and development builds pick up.
    if let Some(dev_path) = option_env!("PDFIUM_DEV_LIB_PATH") {
        let p = PathBuf::from(dev_path);
        if p.exists() {
            return Some(p);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    #[test]
    fn with_pdfium_serializes_concurrent_pdf_loads_and_renders() {
        use lopdf::{dictionary, Document, Object, Stream};

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(dictionary! {}, Vec::new()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();
        let pdf_bytes = Arc::new(pdf_bytes);

        let threads = 6usize;
        let iters = 4usize;
        let rendered = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let bytes = Arc::clone(&pdf_bytes);
            let b = Arc::clone(&barrier);
            let rendered_ref = Arc::clone(&rendered);
            handles.push(std::thread::spawn(move || {
                b.wait();
                for _ in 0..iters {
                    with_pdfium(|pdfium| {
                        let loaded = pdfium.load_pdf_from_byte_slice(&bytes, None).unwrap();
                        assert_eq!(loaded.pages().len(), 1);
                        let page = loaded.pages().first().unwrap();
                        let bitmap = page
                            .render_with_config(&PdfRenderConfig::new().set_target_width(64))
                            .unwrap();
                        assert!(bitmap.width() > 0 && bitmap.height() > 0);
                        rendered_ref.fetch_add(1, Ordering::Relaxed);
                    })
                    .expect("PDFium dylib must load and render in workspace test environment");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(rendered.load(Ordering::Relaxed), threads * iters);
    }
}
