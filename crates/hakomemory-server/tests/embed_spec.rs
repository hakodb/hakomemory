//! Test model-agnostik: spec dipersisten, mismatch ditolak, 768d bekerja.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use hakomemory_server::router;
use hakomemory_server::state::AppState;
use hakomemory_server::store::{read_embed_spec, EmbeddingSpec, ProjectStore};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use tower::ServiceExt;

/// #75: reopening a data dir right after `drop(store)` can race the engine
/// background threads still releasing `hako.lock` (the engine has no
/// synchronous close barrier). Poll `get` for a bounded window, but ONLY
/// while the error is the lock-contention one — spec errors return
/// immediately, and a lock error that outlives the window fails with its
/// own message instead of masquerading as a spec mismatch.
fn get_past_lock_race(store: &ProjectStore, pid: &str, ok_msg: &str) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match store.get(pid) {
            Ok(_) => panic!("{ok_msg}"),
            Err(e) => {
                let msg = e.to_string();
                let is_lock = msg.contains("already open by another") || msg.contains("hako.lock");
                if !is_lock {
                    return msg;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "lock hako.lock tidak lepas dalam 10s setelah drop(store) — race pelepasan lock, bukan mismatch spec: {msg}"
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

fn temp_root() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "mb-spec-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

async fn call(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    (status, value)
}

#[test]
fn spec_tersimpan_dan_mismatch_ditolak() {
    let dir = temp_root();
    let path = "/tmp/project-agnostik";
    let pid = {
        let store = ProjectStore::new(dir.clone(), EmbeddingSpec::local(384));
        let (pid, db) = store.open_project(path).unwrap();
        let spec = read_embed_spec(&db).unwrap().expect("spec belum tersimpan");
        assert_eq!(spec.dim, 384);
        assert_eq!(spec.metric, "Cosine");
        assert_eq!(spec.provider, "local");
        drop(db);
        drop(store); // lepas lock hako.lock
        pid
    };
    // Konfigurasi 768d membuka data lama 384d â†’ harus error jelas
    let store2 = ProjectStore::new(dir, EmbeddingSpec::local(768));
    let err = get_past_lock_race(&store2, &pid, "mismatch dimensi harus ditolak");
    assert!(err.contains("384d") && err.contains("768d"), "error harus menyebut dimensi: {err}");
    assert!(err.contains("migrasi"), "error harus menyarankan migrasi: {err}");
}

#[tokio::test]
async fn project_768d_bekerja_end_to_end() {
    let dir = temp_root();
    let root = temp_root();
    let app = router(AppState::open_mock_with_dim(&dir, 768).unwrap());
    let (_, opened) = call(
        &app,
        "POST",
        "/v1/projects/open",
        json!({ "path": root.to_string_lossy() }),
    )
    .await;
    let pid = opened["project_id"].as_str().unwrap();

    std::fs::write(root.join("lib.rs"), "pub fn probe() -> u32 { 7 }\n").unwrap();
    let (status, report) = call(
        &app,
        "POST",
        "/v1/index/scan",
        json!({ "project_id": pid, "path": root.to_string_lossy() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let (status, hits) = call(
        &app,
        "POST",
        "/v1/retrieve",
        json!({ "project_id": pid, "query": "probe", "k": 3 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{hits}");
    assert!(!hits["hits"].as_array().unwrap().is_empty(), "vektor 768d harus bisa di-query");

    let (status, written) = call(
        &app,
        "POST",
        "/v1/memory/write",
        json!({ "project_id": pid, "kind": "semantic", "text": "memori 768 dimensi" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{written}");
    let (status, found) = call(
        &app,
        "POST",
        "/v1/memory/search",
        json!({ "project_id": pid, "query": "memori 768 dimensi", "k": 3 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!found["hits"].as_array().unwrap().is_empty());
}

#[test]
fn model_id_sama_dim_tetap_ditolak() {
    let dir = temp_root();
    let path = "/tmp/project-drift-model";
    let base = EmbeddingSpec {
        model_id: "local-model-a".into(),
        dim: 384,
        metric: "Cosine".into(),
        provider: "local".into(),
    };
    let pid = {
        let store = ProjectStore::with_limits_and_spec(dir.clone(), 2, std::time::Duration::ZERO, base.clone());
        let (pid, db) = store.open_project(path).unwrap();
        drop(db);
        drop(store);
        pid
    };
    let changed = EmbeddingSpec { model_id: "local-model-b".into(), ..base };
    let store = ProjectStore::with_limits_and_spec(dir, 2, std::time::Duration::ZERO, changed);
    let err = get_past_lock_race(&store, &pid, "model_id berubah dengan dim sama harus ditolak");
    assert!(err.contains("model") && err.contains("re-embed"), "error tidak jelas: {err}");
}

#[test]
fn provider_sama_dim_tetap_ditolak() {
    let dir = temp_root();
    let path = "/tmp/project-drift-provider";
    let base = EmbeddingSpec {
        model_id: "embed-v1".into(),
        dim: 384,
        metric: "Cosine".into(),
        provider: "local".into(),
    };
    let pid = {
        let store = ProjectStore::with_limits_and_spec(dir.clone(), 2, std::time::Duration::ZERO, base.clone());
        let (pid, db) = store.open_project(path).unwrap();
        drop(db);
        drop(store);
        pid
    };
    let changed = EmbeddingSpec { provider: "http".into(), ..base };
    let store = ProjectStore::with_limits_and_spec(dir, 2, std::time::Duration::ZERO, changed);
    let err = get_past_lock_race(&store, &pid, "provider berubah dengan dim sama harus ditolak");
    assert!(err.contains("provider") && err.contains("re-embed"), "error tidak jelas: {err}");
}