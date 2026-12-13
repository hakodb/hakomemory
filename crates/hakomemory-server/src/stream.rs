//! Realtime change stream (#31): `GET /v1/stream` (SSE) over HakoDB
//! `watch_collection`, mirroring hakobackend's `spawn_bridge` +
//! `WireEvent` contract. One bridge thread per (project, collection)
//! feeds a tokio broadcast; subscribers hold the project's `Arc<Hako>`
//! for the stream's lifetime, which keeps the LRU from evicting the
//! project while anyone is listening (existing strong-count guard).

use crate::api::{auth_err, err400, err500};
use crate::auth::AuthContext;
use crate::state::AppState;
use anyhow::anyhow;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, KeepAliveStream, Sse};
use axum::Json as AxumJson;
use hakodb::document::hako_doc::HakoDoc;
use hakodb::document::value::Value as HakoValue;
use hakodb::engine::{ChangeKind, Hako};
use serde::Deserialize;
use serde_json::{json, Value as Json};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_stream::wrappers::ReceiverStream;

const BROADCAST_CAP: usize = 256;
const CLIENT_CAP: usize = 64;
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Collections a client may subscribe to (issue #31 contract).
const STREAM_COLLECTIONS: [&str; 7] = [
    "documents",
    "chunks",
    "mem_episodic",
    "mem_semantic",
    "mem_procedural",
    "symbols",
    "edges",
];

/// Per-(project, collection) bridge registry. Entries are pruned
/// lazily: a sender with zero receivers is replaced on next subscribe
/// (its bridge thread reaps itself within one recv tick).
pub struct BridgeRegistry {
    inner: Mutex<HashMap<(String, String), broadcast::Sender<Json>>>,
}

impl Default for BridgeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl BridgeRegistry {
    pub fn new() -> Self {
        Self { inner: Mutex::new(HashMap::new()) }
    }

    /// Subscribe to one collection, spawning the engine bridge on
    /// first use (or after the previous bridge reaped itself).
    pub fn subscribe(&self, db: Arc<Hako>, pid: &str, collection: &str) -> broadcast::Receiver<Json> {
        let key = (pid.to_string(), collection.to_string());
        let mut map = self.inner.lock().unwrap();
        if let Some(tx) = map.get(&key) {
            if tx.receiver_count() > 0 {
                return tx.subscribe();
            }
        }
        let (tx, rx) = broadcast::channel(BROADCAST_CAP);
        map.insert(key, tx.clone());
        spawn_bridge(db, pid.to_string(), collection.to_string(), tx);
        rx
    }
}

/// One bridge thread: engine watch -> re-read on Put -> broadcast.
/// Mirrors hakobackend's `spawn_bridge` (500 ms recv tick; exits when
/// no receivers remain, entry pruned lazily by the registry).
/// Add/change classification comes from ids seen since bridge start:
/// the first Put for an id is `add`, later Puts are `change`.
fn spawn_bridge(db: Arc<Hako>, pid: String, collection: String, tx: broadcast::Sender<Json>) {
    std::thread::spawn(move || {
        let rx = db.watch_collection(&collection);
        let mut seen: HashSet<String> = HashSet::new();
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(ev) => {
                    if tx.receiver_count() == 0 {
                        continue;
                    }
                    let id = ev.path.to_string();
                    match ev.kind {
                        ChangeKind::Put => {
                            if let Ok(Some(doc)) = db.get(&collection, &id) {
                                let kind = if seen.insert(id.clone()) { "add" } else { "change" };
                                let _ = tx.send(json!({
                                    "kind": kind,
                                    "collection": collection,
                                    "id": id,
                                    "doc": hako_doc_to_json(&doc),
                                    "project_id": pid,
                                }));
                            }
                        }
                        ChangeKind::Delete => {
                            seen.remove(&id);
                            let _ = tx.send(json!({
                                "kind": "remove",
                                "collection": collection,
                                "id": id,
                                "doc": Json::Null,
                                "project_id": pid,
                            }));
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if tx.receiver_count() == 0 {
                        return;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
}

/// Engine doc -> wire JSON. The `emb` vector field is excluded
/// (clients read vectors through search/get, not the change feed);
/// everything else converts structurally.
fn hako_doc_to_json(doc: &HakoDoc) -> Json {
    let mut obj = serde_json::Map::new();
    for (k, v) in &doc.fields {
        if k.as_ref() == "emb" {
            continue;
        }
        obj.insert(k.to_string(), value_to_json(v));
    }
    Json::Object(obj)
}

fn value_to_json(v: &HakoValue) -> Json {
    match v {
        HakoValue::Null | HakoValue::ServerTimestamp | HakoValue::BlobLink { .. } => Json::Null,
        HakoValue::Bool(b) => json!(*b),
        HakoValue::Int(i) => json!(*i),
        HakoValue::Float(f) => serde_json::Number::from_f64(*f).map(Json::Number).unwrap_or(Json::Null),
        HakoValue::String(s) => json!(s),
        HakoValue::Binary(b) => Json::Array(b.iter().map(|x| json!(*x)).collect()),
        HakoValue::Reference { collection, doc_id } => json!({ "__ref__": format!("{collection}/{doc_id}") }),
        HakoValue::Timestamp(t) => json!(*t),
        HakoValue::Map(m) => {
            Json::Object(m.iter().map(|(k, v)| (k.to_string(), value_to_json(v))).collect())
        }
        HakoValue::Array(a) => Json::Array(a.iter().map(value_to_json).collect()),
    }
}

#[derive(Deserialize)]
pub struct StreamParams {
    pub project_id: String,
    /// Comma-separated collection names (allowlist enforced).
    #[serde(default)]
    pub collections: String,
}

/// `GET /v1/stream` (#31): SSE change feed for one project.
/// Contract: no snapshot burst (list first, then subscribe; reconcile
/// via list on reconnect/resync). Heartbeat `: ping` every 15 s.
/// A lagging subscriber gets one `{"kind":"resync"}` event and the
/// connection closes.
pub async fn stream(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Query(params): Query<StreamParams>,
) -> Result<Sse<KeepAliveStream<ReceiverStream<Result<Event, Infallible>>>>, (StatusCode, AxumJson<Json>)> {
    state.authorize_project(&auth, &params.project_id).map_err(auth_err)?;
    let collections: Vec<String> = params
        .collections
        .split(',')
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect();
    if collections.is_empty() {
        return Err(err400(anyhow!("collections query parameter is required")));
    }
    let mut deduped: Vec<String> = Vec::new();
    for c in &collections {
        if !STREAM_COLLECTIONS.contains(&c.as_str()) {
            return Err(err400(anyhow!(
                "unknown stream collection '{c}' (allowed: {})",
                STREAM_COLLECTIONS.join(", ")
            )));
        }
        if !deduped.contains(c) {
            deduped.push(c.clone());
        }
    }
    // Holding this Arc for the stream's lifetime keeps the project
    // resident in the LRU (sweep only evicts strong_count == 1).
    let db = state.store.get(&params.project_id).map_err(err500)?;
    let mut receivers: Vec<broadcast::Receiver<Json>> = Vec::new();
    for c in &deduped {
        receivers.push(state.bridges.subscribe(db.clone(), &params.project_id, c));
    }

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(CLIENT_CAP);
    tokio::spawn(async move {
        let _hold_db = db;
        let mut receivers = receivers;
        'outer: loop {
            if receivers.is_empty() {
                break;
            }
            let futs: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = Result<Json, broadcast::error::RecvError>> + Send>>> =
                receivers
                    .iter_mut()
                    .map(|r| -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Json, broadcast::error::RecvError>> + Send>> {
                        Box::pin(r.recv())
                    })
                    .collect();
            let (out, idx, _) = futures::future::select_all(futs).await;
            match out {
                Ok(payload) => {
                    let ev = Event::default().data(payload.to_string());
                    match tx.try_send(Ok(ev)) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            // Slow consumer: one resync marker (bounded wait
                            // for the client to drain), then close so it
                            // reconciles via list instead of growing queues.
                            let resync = Event::default().data(json!({ "kind": "resync" }).to_string());
                            let _ = tokio::time::timeout(SEND_TIMEOUT, tx.send(Ok(resync))).await;
                            break 'outer;
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break 'outer,
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let ev = Event::default().data(json!({ "kind": "resync" }).to_string());
                    let _ = tokio::time::timeout(SEND_TIMEOUT, tx.send(Ok(ev))).await;
                    break 'outer;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    receivers.remove(idx);
                }
            }
        }
    });

    Ok(Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping")))
}
