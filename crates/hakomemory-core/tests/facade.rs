//! Acceptance test for #5: a separate Rust consumer can use the engine
//! without the HTTP server and without any `MEMORYBOX_*` env var.

use hakomemory_core::embed::SharedEmbedder;
use hakomemory_core::store::DEFAULT_DIM;
use hakomemory_core::{Engine, EngineConfig};
use std::sync::Arc;

fn temp_dir() -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "hakomemory-core-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn engine_works_without_server_or_env() {
    // Ensure ambient env cannot accidentally make this pass.
    for key in [
        "MEMORYBOX_URL",
        "MEMORYBOX_EMBED_URL",
        "MEMORYBOX_AUTH_SECRET",
        "MEMORYBOX_MODEL",
    ] {
        std::env::remove_var(key);
    }

    let data_dir = temp_dir();
    let root = temp_dir();
    std::fs::write(root.join("lib.rs"), "pub fn probe() -> u32 { 7 }\n").unwrap();

    let embedder = Arc::new(SharedEmbedder::mock(DEFAULT_DIM));
    let engine = Engine::open(EngineConfig::new(&data_dir, embedder)).unwrap();
    let project = engine.project(root.to_string_lossy().as_ref()).unwrap();
    let report = project.scan(&root).unwrap();
    assert!(report.chunks > 0, "scan should produce chunks: {report:?}");

    let hits = project.retrieve("probe", 3, 60).unwrap();
    assert!(!hits.is_empty(), "hybrid retrieval should find the indexed file");
    assert_eq!(hits[0].path, "lib.rs");

    // Project ids survive reattachment (same wrap-around lifetime contract).
    let attached = engine.project_by_id(project.pid()).unwrap();
    assert_eq!(attached.pid(), project.pid());
}

/// Freshness (#57): chunks carry content_hash/indexed_at; an unchanged
/// re-scan skips embedding (report.skipped); editing the source flags
/// hits stale until the next scan.
#[test]
fn freshness_fields_skip_and_stale() {
    let data_dir = temp_dir();
    let root = temp_dir();
    std::fs::write(root.join("lib.rs"), "pub fn probe() -> u32 { 7 }\n").unwrap();

    let embedder = Arc::new(SharedEmbedder::mock(DEFAULT_DIM));
    let engine = Engine::open(EngineConfig::new(&data_dir, embedder)).unwrap();
    let project = engine.project(root.to_string_lossy().as_ref()).unwrap();

    let report1 = project.scan(&root).unwrap();
    assert_eq!(report1.skipped, 0, "first scan indexes everything: {report1:?}");
    let hits = project.retrieve("probe", 3, 60).unwrap();
    assert!(!hits.is_empty());
    let hit = hits.iter().find(|h| h.path == "lib.rs").expect("lib.rs hit");
    assert!(hit.content_hash.is_some(), "hash stamped: {hit:?}");
    assert!(hit.indexed_at.is_some_and(|t| t > 0), "indexed_at stamped: {hit:?}");
    assert!(!hit.stale, "fresh right after scan: {hit:?}");

    // Unchanged re-scan: manifest hit skips the embed/write pass.
    let report2 = project.scan(&root).unwrap();
    assert_eq!(report2.skipped, 1, "unchanged file skipped: {report2:?}");
    let hits = project.retrieve("probe", 3, 60).unwrap();
    assert!(hits.iter().filter(|h| h.path == "lib.rs").all(|h| !h.stale));

    // Edit without reindex: hits now report stale.
    std::fs::write(root.join("lib.rs"), "pub fn probe() -> u32 { 9 }\npub fn other() {}\n").unwrap();
    let hits = project.retrieve("probe", 3, 60).unwrap();
    assert!(
        hits.iter().filter(|h| h.path == "lib.rs").all(|h| h.stale),
        "edited file must flag stale: {hits:?}"
    );

    // Rescan clears staleness (and re-embeds the changed file).
    let report3 = project.scan(&root).unwrap();
    assert_eq!(report3.skipped, 0, "changed file re-embedded: {report3:?}");
    let hits = project.retrieve("probe", 3, 60).unwrap();
    assert!(hits.iter().filter(|h| h.path == "lib.rs").all(|h| !h.stale), "fresh after rescan: {hits:?}");
}

/// #58: the library path owns the watcher lifecycle — after `project()`,
/// a newly written source file is indexed with no HTTP scan call, and
/// edits to a known file are picked up (boot reconcile + notify debounce).
#[test]
fn library_watcher_indexes_changes_without_http() {
    let data_dir = temp_dir();
    let root = temp_dir();
    std::fs::write(root.join("seed.rs"), "pub fn seed() {}\n").unwrap();

    let embedder = Arc::new(SharedEmbedder::mock(DEFAULT_DIM));
    let engine = Engine::open(EngineConfig::new(&data_dir, embedder)).unwrap();
    let project = engine.project(root.to_string_lossy().as_ref()).unwrap();
    let report = project.scan(&root).unwrap();
    assert!(report.chunks > 0);
    assert!(engine.watches().is_watched(project.pid()), "engine reserved a watcher");

    // Write a new source file; wait past the 1.5s debounce + scan.
    std::fs::write(root.join("added.rs"), "pub fn added_marker() {}\n").unwrap();
    // Verify by re-reading the stored doc (content-only FTS on this mock
    // embedder can rank an unrelated seed hit above the new file).
    // id_for(rel,start) in the indexer: first 8 bytes of sha256("rel:start").
    let added_id = {
        use sha2::{Digest, Sha256};
        let bytes = Sha256::digest(b"added.rs:1");
        bytes.iter().take(8).map(|b| format!("{b:02x}")).collect::<String>()
    };
    let mut seen = false;
    for _ in 0..60 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if project.db().get("chunks", &added_id).ok().flatten().is_some() {
            seen = true;
            break;
        }
    }
    assert!(seen, "library watcher must index the new file without HTTP");

    // Watcher death releases the reservation so a later ensure can respawn.
    let reg = engine.watches();
    reg.remove(project.pid());
    assert!(!reg.is_watched(project.pid()));
    let _ = engine.project_by_id(project.pid()).unwrap();
    assert!(reg.is_watched(project.pid()), "respawned after registry release");
}
