//! Watcher auto-indexing: pantau root project, debounce event, lalu
//! scan ulang file yang berubah (inkremental, per file).
//!
//! - Hanya file source (ekstensi dikenal + tidak di direktori skip).
//! - Debounce 1.5 s (build tool menyentuh banyak file).
//! - Thread terpisah (notify = std; scan = sync) — tidak menyentuh tokio.

use crate::embed::SharedEmbedder;
use crate::indexer;
use crate::store::ProjectStore;
use hakodb::engine::Hako;
use anyhow::Result;
use notify::{Event, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

const DEBOUNCE: Duration = Duration::from_millis(1500);

/// Registry watcher agar satu project tidak dipantau dobel (#58).
/// `Arc`-nya dipegang Engine dan thread watcher; begitu thread mati
/// pid dicabut supaya `ensure()` berikutnya bisa spawn ulang.
#[derive(Default)]
pub struct WatchRegistry {
    watched: Mutex<HashSet<String>>,
}

impl WatchRegistry {
    /// Reserve `pid`. True only for the first caller (the one that must spawn).
    pub fn ensure(&self, pid: &str) -> bool {
        self.watched.lock().unwrap().insert(pid.to_string())
    }

    /// Release `pid` after a failed/dead watcher so a later ensure respawns.
    pub fn remove(&self, pid: &str) {
        self.watched.lock().unwrap().remove(pid);
    }

    pub fn is_watched(&self, pid: &str) -> bool {
        self.watched.lock().unwrap().contains(pid)
    }
}

fn path_ignored(path: &Path) -> bool {
    for comp in path.components() {
        let s = comp.as_os_str().to_string_lossy();
        if matches!(
            s.as_ref(),
            ".git" | ".hg" | ".svn" | "target" | "node_modules" | "vendor" | "dist"
            | "build" | "__pycache__" | ".venv" | "data"
        ) {
            return true;
        }
    }
    false
}

/// Create/Modify → file yang masih ada; Remove → file source yang hilang
/// (scan nanti melakukan cleanup murni untuk rel-nya).
fn event_paths(ev: &Event) -> Vec<PathBuf> {
    match ev.kind {
        notify::EventKind::Create(_) | notify::EventKind::Modify(_) => ev
            .paths
            .iter()
            .filter(|p| p.is_file())
            .filter(|p| !path_ignored(p))
            .filter(|p| indexer::is_source(p))
            .filter(|p| p.metadata().map(|m| m.len() <= 256 * 1024).unwrap_or(false))
            .cloned()
            .collect(),
        notify::EventKind::Remove(_) => ev
            .paths
            .iter()
            .filter(|p| !path_ignored(p))
            .filter(|p| indexer::is_source(p))
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// Full reconcile (#58): a directory scan over the whole root. Since #57
/// stamps content hashes + a code manifest, unchanged files skip the
/// embedding/chunk rewrite pass — only changed/new files cost work,
/// and files that vanished are cleaned up by the scan's missing_rels.
pub fn reconcile(
    db: &hakodb::engine::Hako,
    embedder: &SharedEmbedder,
    root: &Path,
) -> Result<indexer::ScanReport> {
    indexer::scan(db, embedder, root, root)
}

/// Mulai watcher untuk satu project. Dipanggil dari handler async tapi
/// membentuk thread std sendiri. `registry` is released on any failure or
/// exit so a later ensure can respawn (#58).
pub fn spawn(
    store: Arc<ProjectStore>,
    embedder: Arc<SharedEmbedder>,
    pid: String,
    root: PathBuf,
    registry: Arc<WatchRegistry>,
) -> Result<()> {
    let db = store.get(&pid)?;
    let p = (pid.clone(), root.clone(), registry.clone());
    if let Err(e) = std::thread::Builder::new()
        .name(format!("mb-watch-{pid}"))
        .spawn(move || {
            run(db, store, embedder, p.0, p.1, p.2);
        })
    {
        registry.remove(&pid);
        return Err(e.into());
    }
    Ok(())
}

fn run(
    initial_db: Arc<hakodb::engine::Hako>,
    store: Arc<ProjectStore>,
    embedder: Arc<SharedEmbedder>,
    pid: String,
    root: PathBuf,
    registry: Arc<WatchRegistry>,
) {
    // Any exit path releases the reservation so `ensure()` can respawn.
    struct Guard(Arc<WatchRegistry>, String);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.remove(&self.1);
        }
    }
    let _guard = Guard(registry, pid.clone());

    // Pasang watch LEBIH DULU, lalu reconcile (#58). Event yang terjadi
    // selama reconcile jatuh ke antrean `pending`, jadi tidak ada jendela
    // buta antara "mulai index" dan "mulai dengar perubahan".
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let Ok(mut watcher) = notify::recommended_watcher(tx) else {
        tracing::warn!(pid = %pid, "watcher creation failed");
        return;
    };
    if let Err(e) = watcher.watch(&root, RecursiveMode::Recursive) {
        tracing::warn!(pid = %pid, "watcher.watch failed: {e}");
        return;
    }
    // Jangan pegang Arc<Hako> seumur hidup: itu mengunci project agar tidak
    // pernah bisa di-eviksi LRU. Simpan Weak, upgrade saat flush; kalau sudah
    // ter-eviksi, buka ulang lewat store.get(pid).
    let mut db_weak: Option<Weak<Hako>> = Some(Arc::downgrade(&initial_db));

    let mut pending: HashSet<PathBuf> = HashSet::new();
    match reconcile(&initial_db, &embedder, &root) {
        Ok(r) => tracing::info!(pid = %pid, files = r.files, skipped = r.skipped, "watcher boot reconcile"),
        Err(e) => tracing::warn!(pid = %pid, "watcher boot reconcile failed: {e}"),
    }
    // Event apa pun yang masuk saat reconcile berjalan sudah ter-antre
    // di `pending`; drain sekarang supaya tidak menunggu debounce penuh.
    if !pending.is_empty() {
        let files: Vec<PathBuf> = pending.drain().collect();
        let db = match db_weak.as_ref().and_then(|w| w.upgrade()) {
            Some(db) => db,
            None => match store.get(&pid) {
                Ok(db) => {
                    db_weak = Some(Arc::downgrade(&db));
                    db
                }
                Err(e) => {
                    tracing::warn!(pid = %pid, "post-reconcile reopen failed: {e}");
                    return;
                }
            },
        };
        let mut ok = 0usize;
        for f in &files {
            match indexer::scan(&db, &embedder, &root, f) {
                Ok(_) => ok += 1,
                Err(e) => tracing::warn!("watcher scan {}: {e}", f.display()),
            }
        }
        tracing::info!(pid = %pid, files = ok, "watcher post-reconcile events");
    }

    let mut need_reconcile = false;
    loop {
        match rx.recv_timeout(DEBOUNCE) {
            Ok(Ok(ev)) => {
                for p in event_paths(&ev) {
                    pending.insert(p);
                }
            }
            Ok(Err(e)) => {
                // #58: notify errors (incl. queue overflow / dropped events)
                // are never ignored — a full reconcile is scheduled.
                tracing::warn!(pid = %pid, "watcher notify error: {e}; full reconcile scheduled");
                need_reconcile = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if need_reconcile {
                    need_reconcile = false;
                    let db = match db_weak.as_ref().and_then(|w| w.upgrade()) {
                        Some(db) => db,
                        None => match store.get(&pid) {
                            Ok(db) => {
                                db_weak = Some(Arc::downgrade(&db));
                                db
                            }
                            Err(e) => {
                                tracing::warn!(pid = %pid, "reconcile: reopen failed: {e}");
                                continue;
                            }
                        },
                    };
                    match reconcile(&db, &embedder, &root) {
                        Ok(r) => tracing::info!(pid = %pid, files = r.files, skipped = r.skipped, "watcher reconcile done"),
                        Err(e) => tracing::warn!(pid = %pid, "watcher reconcile failed: {e}"),
                    }
                }
                if pending.is_empty() {
                    continue;
                }
                let db = match db_weak.as_ref().and_then(|w| w.upgrade()) {
                    Some(db) => db,
                    None => {
                        let Ok(db) = store.get(&pid) else {
                            tracing::warn!(pid = %pid, "watcher gagal membuka ulang project");
                            continue;
                        };
                        db_weak = Some(Arc::downgrade(&db));
                        db
                    }
                };
                let files: Vec<PathBuf> = pending.drain().collect();
                let mut ok = 0usize;
                for f in &files {
                    match indexer::scan(&db, &embedder, &root, f) {
                        Ok(_) => ok += 1,
                        Err(e) => {
                            tracing::warn!("watcher scan {}: {e}", f.display())
                        }
                    }
                }
                if !files.is_empty() {
                    tracing::info!(pid = %pid, files = ok, "watcher re-scan selesai");
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}
