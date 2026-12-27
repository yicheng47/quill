//! Watches the `.mcp-notify` sentinel file and emits shell events so
//! the frontend can refresh (and an active sync worker can wake) when the MCP
//! subprocess mutates the library.

use std::path::PathBuf;
use std::sync::Arc;

use notify::{recommended_watcher, RecommendedWatcher, RecursiveMode, Watcher};

use crate::host::ShellHost;

/// Spawn a background watcher that observes `sentinel_path` for writes.
/// On each write, reads the JSON payload, emits the appropriate shell event
/// (`mcp:books-changed` or `mcp:collections-changed`), and invokes `on_change`
/// (if provided) so an active sync worker reconciles standalone MCP writes.
///
/// Returns the live watcher handle so `Core` can drop it cleanly on shutdown.
pub fn spawn_watcher(
    sentinel_path: PathBuf,
    host: Arc<dyn ShellHost>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Option<RecommendedWatcher> {
    let watch_dir = sentinel_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    let sentinel_name = sentinel_path
        .file_name()
        .unwrap_or_default()
        .to_os_string();

    let mut watcher = match recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else { return };
        let dominated = event.paths.iter().any(|p| {
            p.file_name()
                .map(|n| n == sentinel_name)
                .unwrap_or(false)
        });
        if !dominated {
            return;
        }
        if let Ok(payload) = std::fs::read_to_string(&sentinel_path) {
            if emit_from_payload(host.as_ref(), &payload) {
                if let Some(ref cb) = on_change {
                    cb();
                }
            }
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            log::warn!("mcp notify: failed to create watcher: {e}");
            return None;
        }
    };

    if let Err(e) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        log::warn!("mcp notify: failed to watch {}: {e}", watch_dir.display());
        return None;
    }

    Some(watcher)
}

fn emit_from_payload(host: &dyn ShellHost, payload: &str) -> bool {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) else {
        return false;
    };
    let domain = json["domain"].as_str().unwrap_or("");
    let event_name = match domain {
        "books" => "mcp:books-changed",
        "collections" => "mcp:collections-changed",
        _ => return false,
    };
    host.emit_json(event_name, &payload);
    true
}
