//! Integration tests for the realtime change stream (#31).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use futures::StreamExt;
use http_body_util::BodyExt;
use hakomemory_server::auth::{mint_token, AuthConfig, Claims};
use hakomemory_server::router;
use hakomemory_server::state::AppState;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

const SECRET: &[u8] = b"test-secret-jangan-dipakai-di-produksi";

fn temp_root() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "mb-stream-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

async fn call(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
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
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    (status, value)
}

async fn open_project(app: &Router, root: &std::path::Path) -> String {
    let (_, opened) = call(
        app,
        "POST",
        "/v1/projects/open",
        json!({ "path": root.to_string_lossy() }),
    )
    .await;
    opened["project_id"].as_str().unwrap().to_string()
}

/// Open the SSE endpoint. On 200 the returned feed task accumulates
/// response text into `buf` until the stream ends or is aborted.
async fn open_stream(
    app: &Router,
    uri: &str,
    token: Option<&str>,
) -> (StatusCode, Option<(Arc<Mutex<String>>, tokio::task::JoinHandle<()>)>) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    let response = app.clone().oneshot(builder.body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status();
    if status != StatusCode::OK {
        return (status, None);
    }
    let ct = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(ct.contains("text/event-stream"), "content-type: {ct}");
    let mut stream = response.into_body().into_stream();
    let buf = Arc::new(Mutex::new(String::new()));
    let b2 = buf.clone();
    let task = tokio::spawn(async move {
        while let Some(Ok(frame)) = stream.next().await {
            if let Some(bytes) = frame.data_ref() {
                b2.lock().unwrap().push_str(&String::from_utf8_lossy(bytes));
            }
        }
    });
    (status, Some((buf, task)))
}

async fn wait_for(buf: &Arc<Mutex<String>>, needle: &str, from: usize, secs: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        {
            let text = buf.lock().unwrap();
            if text.len() > from && text[from..].contains(needle) {
                return true;
            }
        }
        if std::time::Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn token_scoped(projects: &[&str]) -> String {
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    mint_token(
        &Claims {
            sub: "stream-tester".into(),
            projects: projects.iter().map(|s| s.to_string()).collect(),
            roots: vec![],
            exp,
            admin: false,
            jti: Some("jti-stream-1".into()),
            agents: vec![],
            sessions: vec![],
        },
        SECRET,
    )
    .unwrap()
}

#[tokio::test]
async fn stream_delivers_add_change_remove_and_memory_write() {
    let dir = temp_root();
    let root = temp_root();
    let app = router(AppState::open_mock_with_dim(&dir, 384).unwrap());
    let pid = open_project(&app, &root).await;

    let uri = format!("/v1/stream?project_id={pid}&collections=documents,mem_semantic");
    let (status, feed) = open_stream(&app, &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    let (buf, task) = feed.unwrap();

    let md = "# Title\n\nHello streaming world.\n";
    let (status, up) = call(
        &app,
        "POST",
        "/v1/documents/upsert",
        json!({ "project_id": pid, "source_uri": "wiki/stream.md", "content": md, "collection": "wiki", "strategy": "header" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{up}");
    assert!(wait_for(&buf, "\"kind\":\"add\"", 0, 10).await, "add event: {}", buf.lock().unwrap());
    assert!(
        wait_for(&buf, "\"collection\":\"documents\"", 0, 10).await,
        "documents collection event: {}",
        buf.lock().unwrap()
    );

    let mark = buf.lock().unwrap().len();
    let md2 = "# Title\n\nHello streaming world, changed text.\n";
    let (status, up2) = call(
        &app,
        "POST",
        "/v1/documents/upsert",
        json!({ "project_id": pid, "source_uri": "wiki/stream.md", "content": md2, "collection": "wiki", "strategy": "header" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{up2}");
    assert!(wait_for(&buf, "\"kind\":\"change\"", mark, 10).await, "change event: {}", buf.lock().unwrap());

    let mark = buf.lock().unwrap().len();
    let (status, del) = call(
        &app,
        "POST",
        "/v1/documents/delete",
        json!({ "project_id": pid, "source_uri": "wiki/stream.md" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{del}");
    assert!(wait_for(&buf, "\"kind\":\"remove\"", mark, 10).await, "remove event: {}", buf.lock().unwrap());
    assert!(buf.lock().unwrap()[mark..].contains("\"doc\":null"), "remove carries null doc");

    let mark = buf.lock().unwrap().len();
    let (status, mem) = call(
        &app,
        "POST",
        "/v1/memory/write",
        json!({ "project_id": pid, "kind": "semantic", "text": "streamed memory fact" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{mem}");
    assert!(
        wait_for(&buf, "\"collection\":\"mem_semantic\"", mark, 10).await,
        "memory event: {}",
        buf.lock().unwrap()
    );
    task.abort();
}

#[tokio::test]
async fn stream_rejects_unknown_collection_and_unscoped_project() {
    let dir = temp_root();
    let root = temp_root();
    let state = AppState::open_mock_with_auth(&dir, AuthConfig::Enabled { secret: SECRET.to_vec() }).unwrap();
    let app = router(state);
    // projects/open needs the root claim: mint with the project path root.
    let pid = {
        let tok = token_scoped(&[]);
        let mut req = Request::builder()
            .method("POST")
            .uri("/v1/projects/open")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {tok}"));
        // Use root-scoped token instead (roots-based access path).
        let _ = &mut req;
        let root_token = {
            let exp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600;
            mint_token(
                &Claims {
                    sub: "root-user".into(),
                    projects: vec![],
                    roots: vec![root.to_string_lossy().into_owned()],
                    exp,
                    admin: false,
                    jti: Some("jti-root-1".into()),
                    agents: vec![],
                    sessions: vec![],
                },
                SECRET,
            )
            .unwrap()
        };
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/projects/open")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {root_token}"))
                    .body(Body::from(json!({ "path": root.to_string_lossy() }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let opened: Value = serde_json::from_slice(&bytes).unwrap();
        opened["project_id"].as_str().unwrap().to_string()
    };

    // Unknown collection -> 400.
    let uri = format!("/v1/stream?project_id={pid}&collections=bogus");
    let (status, _) = open_stream(&app, &uri, Some(&token_scoped(&[&pid]))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown collection must 400");

    // Missing collections -> 400.
    let uri = format!("/v1/stream?project_id={pid}");
    let (status, _) = open_stream(&app, &uri, Some(&token_scoped(&[&pid]))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing collections must 400");

    // Token scoped to a different project -> 403, no events.
    let other = token_scoped(&["some-other-project"]);
    let uri = format!("/v1/stream?project_id={pid}&collections=documents");
    let (status, feed) = open_stream(&app, &uri, Some(&other)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unscoped project must 403");
    assert!(feed.is_none());

    // Correctly scoped token streams fine.
    let uri = format!("/v1/stream?project_id={pid}&collections=documents");
    let (status, feed) = open_stream(&app, &uri, Some(&token_scoped(&[&pid]))).await;
    assert_eq!(status, StatusCode::OK);
    feed.unwrap().1.abort();
}

#[tokio::test]
async fn slow_consumer_receives_resync() {
    use hakodb::document::hako_doc::HakoDoc;
    use hakodb::document::value::Value as HakoValue;
    use hakodb::engine::BatchMutation;

    let dir = temp_root();
    let root = temp_root();
    let state = AppState::open_mock_with_dim(&dir, 384).unwrap();
    let app = router(state.clone());
    let pid = open_project(&app, &root).await;

    // Open the stream but do not read the body: the aggregator fills
    // its bounded client channel, then reports resync once we drain.
    let uri = format!("/v1/stream?project_id={pid}&collections=documents");
    let resp = app
        .clone()
        .oneshot(Request::builder().method("GET").uri(&uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.into_body().into_stream();

    // Flood > broadcast (256) + client (64) capacity in one engine
    // batch write (per-doc puts are WAL-tick bound and would take
    // longer than the resync send window). The unread body lets the
    // aggregator fill its client channel and park on the resync send.
    let db = state.store.get(&pid).unwrap();
    let mutations: Vec<BatchMutation> = (0..400)
        .map(|i| {
            let mut doc = HakoDoc::default();
            doc.insert("doc_id", HakoValue::String(format!("flood-{i}")));
            doc.insert("content", HakoValue::String(format!("flood body number {i} with enough text")));
            BatchMutation::Put {
                collection: "documents".into(),
                doc_id: format!("flood-{i}"),
                doc,
            }
        })
        .collect();
    db.write_batch(mutations).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Now drain: buffered events first, then a resync marker, then EOF.
    let mut text = String::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(2), stream.next()).await {
            Ok(Some(Ok(frame))) => {
                if let Some(bytes) = frame.data_ref() {
                    text.push_str(&String::from_utf8_lossy(bytes));
                }
                if text.contains("\"kind\":\"resync\"") {
                    break;
                }
            }
            Ok(Some(Err(_))) | Ok(None) => break,
            Err(_) => {
                if text.contains("\"kind\":\"resync\"") {
                    break;
                }
            }
        }
    }
    assert!(text.contains("\"kind\":\"resync\""), "slow consumer must get resync; got {} bytes", text.len());
}
