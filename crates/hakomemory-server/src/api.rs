//! Handler HTTP /v1.

use crate::auth::AuthContext;
use crate::indexer;
use crate::state::AppState;
use crate::store::project_id;
use anyhow::{anyhow, Result};
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use hakodb::document::hako_doc::HakoDoc;
use hakodb::document::value::Value;
use hakodb::query::filter::{Filter, Operator};
use serde::Deserialize;
use std::sync::Arc;

pub async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok" }))
}

// ---- helper ----

fn request_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:x}-{:x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}

pub(crate) fn error_response(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(serde_json::json!({
            "error": {
                "code": code,
                "message": message.into(),
                "request_id": request_id(),
            }
        })),
    )
}

pub(crate) fn err500(e: anyhow::Error) -> (StatusCode, Json<serde_json::Value>) {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, "E_STORAGE", e.to_string())
}

pub(crate) fn err400(e: anyhow::Error) -> (StatusCode, Json<serde_json::Value>) {
    error_response(StatusCode::BAD_REQUEST, "E_INPUT", e.to_string())
}

fn require_admin(auth: &AuthContext) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if auth.admin {
        Ok(())
    } else {
        Err(auth_err(StatusCode::FORBIDDEN))
    }
}

/// Konversi kegagalan otorisasi ke respons API.
pub(crate) fn auth_err(code: StatusCode) -> (StatusCode, Json<serde_json::Value>) {
    let (code_name, message) = match code {
        StatusCode::UNAUTHORIZED => ("E_AUTH", "unauthorized"),
        StatusCode::FORBIDDEN => ("E_AUTH", "forbidden"),
        StatusCode::TOO_MANY_REQUESTS => ("E_RATE", "rate limit exceeded"),
        _ => ("E_INPUT", "request rejected"),
    };
    error_response(code, code_name, message)
}

/// Lexical check plus canonical check: `..` and symlinks must not escape the
/// token roots. Both the caller's spelling and the canonical form are checked
/// because Windows canonicalize produces 8.3 short paths.
fn validate_ingest_path(
    auth: &AuthContext,
    path: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    // require_path checks both lexical and canonical forms (symlink-safe,
    // 8.3-path tolerant on Windows).
    auth.require_path(path).map_err(auth_err)
}

#[derive(Deserialize)]
pub struct ProjectsOpen {
    /// path canonical project (kompatibel dengan klien lama)
    pub path: Option<String>,
    /// alias yang dipilih klien; path diputuskan server dari registry
    #[serde(default)]
    pub alias: Option<String>,
}

pub async fn projects_open(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<ProjectsOpen>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let sub = auth.sub.clone();
    let (pid_resolved, path): (String, String) = if let Some(alias) = input.alias.as_deref() {
        match state.resolve_alias(&sub, alias) {
            Some(entry) => (entry.pid, entry.path),
            None => {
                let raw = input.path.clone().ok_or_else(|| {
                    err400(anyhow!("alias belum terdaftar; sertakan path untuk mendaftar"))
                })?;
                auth.require_path(&raw).map_err(auth_err)?;
                let canonical = std::fs::canonicalize(&raw)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or(raw);
                let pid = project_id(&canonical);
                state
                    .register_project(&sub, Some(alias), &pid, &canonical)
                    .map_err(err500)?;
                (pid, canonical)
            }
        }
    } else if let Some(raw) = input.path.clone() {
        auth.require_path(&raw).map_err(auth_err)?;
        let canonical = std::fs::canonicalize(&raw)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or(raw);
        let pid = project_id(&canonical);
        state
            .register_project(&sub, None, &pid, &canonical)
            .map_err(err500)?;
        (pid, canonical)
    } else {
        return Err(err400(anyhow!("path atau alias wajib")));
    };
    // pastikan pid yang dipilih server memang diizinkan untuk user ini
    state.authorize_project(&auth, &pid_resolved).map_err(auth_err)?;
    let app = state.clone();
    let pid = pid_resolved;
    let res = tokio::task::spawn_blocking(move || {
        let (_, db) = app.store.open_project(&path)?;
        if !db.await_quiescent(std::time::Duration::from_secs(600)) {
            return Err(anyhow!("recovery index timeout"));
        }
        // #58: the Engine owns watcher lifecycle (registry + boot
        // reconcile + respawn); `MEMORYBOX_WATCH=0` maps to auto_watch
        // on Engine creation. Equivalent library paths are covered too.
        let _ = app.engine.project(&path)?;
        Ok::<_, anyhow::Error>(pid)
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(serde_json::json!({ "project_id": res })))
}

#[derive(Deserialize)]
pub struct IndexScan {
    pub project_id: String,
    /// root direktori/file yang di-index
    pub path: String,
}

pub async fn index_scan(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<IndexScan>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    validate_ingest_path(&auth, &input.path)?;
    let engine = state.engine.clone();
    let embedder = state.embedder.clone();
    // Feed the original path to the indexer: canonicalize on Windows yields
    // short (8.3) paths that break relative-path computation against `meta`.
    let (pid, path) = (input.project_id.clone(), input.path.clone());
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        // rel selalu terhadap root project (meta); fallback: path scan
        let base = crate::store::read_root(db)?.unwrap_or_else(|| path.clone());
        indexer::scan(db, &embedder, std::path::Path::new(&base), std::path::Path::new(&path))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(serde_json::to_value(res).map_err(|e| err500(anyhow!("serialize: {e}")))?))
}

#[derive(Deserialize)]
pub struct IndexRemove {
    pub project_id: String,
    /// path file (rel terhadap root project, atau absolut)
    pub path: String,
}

/// Hapus semua chunk/simbol/edge milik satu file (file terhapus).
pub async fn index_remove(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<IndexRemove>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let engine = state.engine.clone();
    let (pid, path) = (input.project_id.clone(), input.path.clone());
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        let base = crate::store::read_root(db)?.unwrap_or_default();
        // terima rel atau absolut
        let rel = if std::path::Path::new(&path).is_absolute() {
            indexer::rel_of_pub(std::path::Path::new(&path), std::path::Path::new(&base))
        } else {
            path
        };
        let removed = indexer::remove_rel(db, &rel)?;
        Ok::<_, anyhow::Error>(serde_json::json!({ "removed": removed, "rel": rel }))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct IndexStatus {
    pub project_id: String,
}

pub async fn index_status(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Query(input): Query<IndexStatus>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let engine = state.engine.clone();
    let pid = input.project_id.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        Ok::<_, anyhow::Error>(serde_json::json!({
            "vector_complete": db.vector_index_complete("chunks", "emb"),
            "quiescent": db.is_quiescent(),
        }))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct Retrieve {
    pub project_id: String,
    pub query: String,
    #[serde(default = "default_k")]
    pub k: usize,
}

fn default_k() -> usize {
    5
}

pub async fn retrieve(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<Retrieve>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let (pid, query, k) = (input.project_id.clone(), input.query.clone(), input.k);
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let hits = project.retrieve(&query, k, 60)?;
        Ok::<_, anyhow::Error>(serde_json::json!({ "hits": hits }))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct GraphContext {
    pub project_id: String,
    /// seed "collection/id" (mis. "symbols/sym_auth")
    pub seed: String,
    #[serde(default = "default_hops")]
    pub hops: usize,
}

fn default_hops() -> usize {
    2
}

pub async fn graph_context(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<GraphContext>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let (col, id) = input
        .seed
        .split_once('/')
        .ok_or_else(|| err400(anyhow!("seed harus berformat collection/id")))?;
    let engine = state.engine.clone();
    let hops = input.hops.clamp(1, 8);
    let col = col.to_string();
    let id = id.to_string();
    let pid = input.project_id.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        let spec = hakodb::index::traverse::TraverseSpec {
            direction: hakodb::index::traverse::TraverseDir::Both,
            via_edge: Some("edges".into()),
            max_depth: hops,
            limit: 200,
            edge_field: None,
            weight_field: None,
            node_match: None,
            edge_type: None,
            edge_match: None,
            include_path: false,
            include_via: false,
        };
        // v0.21.0: proyeksi di engine ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â `emb` tidak pernah ikut di-serialize.
        const FIELDS: &[&str] = &[
            "name", "kind", "path", "start_line", "ref_chunks", "content",
            "_from", "_to", "callee", "to_path", "w",
        ];
        let fields: Vec<String> = FIELDS.iter().map(|s| s.to_string()).collect();
        let json = db.subgraph_json_projected(&col, &id, &spec, Some(&fields))?;
        Ok::<_, anyhow::Error>(serde_json::from_str::<serde_json::Value>(&json)?)
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct SymbolsLookup {
    pub project_id: String,
    pub name: String,
    #[serde(default = "default_k")]
    pub k: usize,
}

/// Resolve nama simbol ÃƒÂ¢Ã¢â‚¬Â Ã¢â‚¬â„¢ id + lokasi (untuk seed graph dari plugin).
pub async fn symbols_lookup(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<SymbolsLookup>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let engine = state.engine.clone();
    let (pid, name, k) = (input.project_id.clone(), input.name.clone(), input.k);
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        let rows = crate::indexer::lookup_symbol(db, &name, k.min(50))?;
        let hits: Vec<serde_json::Value> = rows
            .iter()
            .map(|(id, doc)| {
                serde_json::json!({
                    "id": id,
                    "name": str_field(doc, "name"),
                    "kind": str_field(doc, "kind"),
                    "path": str_field(doc, "path"),
                    "start_line": int_field(doc, "start_line"),
                })
            })
            .collect();
        Ok::<_, anyhow::Error>(serde_json::json!({ "hits": hits }))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct MemoryWrite {
    pub project_id: String,
    /// episodic | semantic | procedural
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    /// #71: per-task scope (e.g. "hakobackend#257") for compaction
    /// checkpoints. Stored top-level so memory_search can filter by it
    /// with engine pushdown; `metadata.task_id` is promoted when this
    /// field is absent (plugin writes before #71 sent it only there).
    #[serde(default)]
    pub task_id: Option<String>,
    /// #59: expiry (RFC3339) and supersession — optional, default = forever.
    #[serde(default)]
    pub valid_until: Option<String>,
    #[serde(default)]
    pub superseded_by: Option<String>,
    /// Source file refs `{path, hash}` captured at write time; a changed
    /// hash marks the memory stale on retrieval (uses #57 hashing).
    #[serde(default)]
    pub source_refs: Option<Vec<serde_json::Value>>,
    /// Wait for index/WAL to settle before responding (read-after-write).
    #[serde(default)]
    pub wait_for_index: bool,
}

pub async fn memory_write(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<MemoryWrite>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    // #61: soft guardrail — memories are distilled facts, not transcript
    // dumps; the episodic raw log belongs in the documents tier.
    if input.text.chars().count() > 8_192 {
        return Err(err400(anyhow!(
            "memory text exceeds 8192 chars; distill the fact and store raw logs in documents"
        )));
    }
    match input.agent_id.as_deref() {
        Some(agent) => auth.require_agent(agent).map_err(auth_err)?,
        None if auth.allowed_agents().is_some() => {
            return Err(err400(anyhow!("agent_id wajib untuk token berscope agent")))
        }
        None => {}
    }
    match input.session_id.as_deref() {
        Some(session) => auth.require_session(session).map_err(auth_err)?,
        None if auth.allowed_sessions().is_some() => {
            return Err(err400(anyhow!("session_id wajib untuk token berscope session")))
        }
        None => {}
    }
    let col = memory_col(&input.kind).map_err(err400)?;
    let engine = state.engine.clone();
    let embedder = state.embedder.clone();
    let pid = input.project_id.clone();
    let text = input.text.clone();
    let metadata = input.metadata.clone();
    let sub = auth.sub.clone();
    let agent_id = input.agent_id.clone();
    let session_id = input.session_id.clone();
    // #71: explicit task_id wins; fall back to metadata.task_id so records
    // written by pre-#71 clients (metadata-only) are filterable too.
    let task_id = input.task_id.clone().or_else(|| {
        metadata
            .as_ref()
            .and_then(|m| m.get("task_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    });
    let valid_until = input.valid_until.clone();
    let superseded_by = input.superseded_by.clone();
    let source_refs = input.source_refs.clone();
    let wait_for_index = input.wait_for_index;
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        let emb = embedder.embed_one(&text)?;
        let id = {
            use sha2::{Digest, Sha256};
            let h = Sha256::digest(format!("{text}|{}", std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0))
                .as_bytes());
            h.iter().take(8).map(|b| format!("{b:02x}")).collect::<String>()
        };
        let mut d = HakoDoc::default();
        d.insert("text", Value::String(text.clone()));
        d.insert("emb", Value::Binary(hakodb::index::vector::encode_f32s(&emb)));
        d.insert("user_id", Value::String(sub.clone()));
        if let Some(a) = agent_id {
            d.insert("agent_id", Value::String(a));
        }
        if let Some(sess) = session_id {
            d.insert("session_id", Value::String(sess));
        }
        if let Some(task) = task_id {
            d.insert("task_id", Value::String(task));
        }
        d.insert(
            "ts",
            Value::Int(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_micros() as i64)
                    .unwrap_or(0),
            ),
        );
        if let Some(md) = metadata {
            d.insert(
                "metadata",
                Value::String(serde_json::to_string(&md).unwrap_or_default()),
            );
        }
        // #59: validity metadata. Stored as-is; expiry/ref checks happen
        // at retrieval so the episodic log stays immutable.
        if let Some(v) = valid_until {
            d.insert("valid_until", Value::String(v));
        }
        // #74: `superseded_by` on the wire names the PREDECESSOR this record
        // supersedes. Only the predecessor is stamped (with the successor's
        // id); the new doc itself must never carry the field — the search
        // drop rule hides any doc that does, which previously hid the
        // successor along with the predecessor.
        if let Some(v) = superseded_by {
            if let Some(old) = db.get(col, &v)? {
                let mut old = old;
                old.insert("superseded_by", Value::String(id.clone()));
                db.put(col, &v, &old)?;
            }
        }
        if let Some(refs) = source_refs {
            d.insert(
                "source_refs",
                Value::String(serde_json::to_string(&refs).unwrap_or_default()),
            );
        }
        db.put(col, &id, &d)?;
        if wait_for_index
            && !db.await_quiescent(std::time::Duration::from_secs(10))
        {
            return Err(anyhow!("index settle timeout after memory write"));
        }
        Ok::<_, anyhow::Error>(serde_json::json!({ "id": id, "collection": col }))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct MemorySearch {
    pub project_id: String,
    /// opsional: episodic/semantic/procedural; tanpa ini = gabung semua
    pub kind: Option<String>,
    pub query: String,
    #[serde(default = "default_k")]
    pub k: usize,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    /// #71: restrict to one task's records (engine filter pushdown).
    /// Absent = unfiltered (records without a task_id stay searchable).
    #[serde(default)]
    pub task_id: Option<String>,
}

pub async fn memory_search(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<MemorySearch>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    // 0..3 koleksi memory sesuai kind (tanpa kind = semua)
    let cols: Vec<(String, String)> = match input.kind.as_deref() {
        Some(k) => vec![(memory_col(k).map_err(err400)?.to_string(), k.to_string())],
        None => crate::store::MEMORY_COLLECTIONS
            .iter()
            .map(|c| (c.to_string(), c[4..].to_string())) // mem_episodic -> episodic
            .collect(),
    };
    let engine = state.engine.clone();
    let embedder = state.embedder.clone();
    let (pid, query, k) = (input.project_id.clone(), input.query.clone(), input.k);
    // v0.21.0: filter owner + scope agent/session ditaruh di engine
    // (sebelum peringkat). Admin tanpa filter melihat semua.
    let mut filters: Vec<Filter> = if auth.admin {
        Vec::new()
    } else {
        vec![Filter {
            field: "user_id".into(),
            op: Operator::Eq,
            value: Value::String(auth.sub.clone()),
        }]
    };
    if let Some(agent) = input.agent_id.as_deref() {
        auth.require_agent(agent).map_err(auth_err)?;
        filters.push(Filter {
            field: "agent_id".into(),
            op: Operator::Eq,
            value: Value::String(agent.to_string()),
        });
    } else if let Some(allowed) = auth.allowed_agents() {
        filters.push(Filter {
            field: "agent_id".into(),
            op: Operator::In,
            value: Value::Array(allowed.into_iter().map(Value::String).collect()),
        });
    }
    if let Some(session) = input.session_id.as_deref() {
        auth.require_session(session).map_err(auth_err)?;
        filters.push(Filter {
            field: "session_id".into(),
            op: Operator::Eq,
            value: Value::String(session.to_string()),
        });
    } else if let Some(allowed) = auth.allowed_sessions() {
        filters.push(Filter {
            field: "session_id".into(),
            op: Operator::In,
            value: Value::Array(allowed.into_iter().map(Value::String).collect()),
        });
    }
    // #71: task_id is a filter scope, not an auth scope — it composes with
    // (never widens) the owner/agent/session filters above.
    if let Some(task) = input.task_id.as_deref() {
        filters.push(Filter {
            field: "task_id".into(),
            op: Operator::Eq,
            value: Value::String(task.to_string()),
        });
    }
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        let qv = embedder.embed_one(&query)?;
        let root_dir = std::path::PathBuf::from(
            crate::store::read_root(db)?.unwrap_or_default(),
        );
        // #59: validity flags. Expired/superseded records stay retrievable
        // by id (episodic log is immutable) but lose default search rank.
        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0);
        // RFC3339 "YYYY-MM-DDTHH:MM:SSZ" -> unix micros (civil-from-days,
        // Howard Hinnant's algorithm; no new dependency for one field).
        let parse_rfc3339 = |s: &str| -> Option<i64> {
            let digits: Vec<i64> = s
                .split(|c: char| !c.is_ascii_digit())
                .filter(|p| !p.is_empty())
                .filter_map(|p| p.parse().ok())
                .collect();
            if digits.len() < 6 { return None; }
            let (y, mo, d, h, mi, se) =
                (digits[0], digits[1], digits[2], digits[3], digits[4], digits[5]);
            let (y, mo) = if mo <= 2 { (y - 1, mo + 12) } else { (y, mo) };
            let era = if y >= 0 { y } else { y - 399 } / 400;
            let doe = y - era * 400;
            let doy = (153 * (mo - 3) + 2) / 5 + d - 1;
            let doe_days = doe * 365 + doe / 4 - doe / 100 + doy;
            let days = era * 146_097 + doe_days - 719_468;
            Some((days * 86_400 + h * 3600 + mi * 60 + se) * 1_000_000)
        };
        // k per koleksi lalu merge-score, ambil k terbaik
        let mut hits: Vec<serde_json::Value> = Vec::new();
        for (col, kind) in &cols {
            let rows = db.hybrid_search_filtered(
                col.as_str(), "text", &query, "emb", &qv, k, 60, &filters,
            )?;
            for (id, score, doc) in rows {
                let valid = match doc.get("valid_until") {
                    Some(Value::String(s)) => parse_rfc3339(s).is_none_or(|exp| exp > now_us),
                    _ => true,
                };
                // #74: direction-aware drop. A doc is superseded only when
                // its `superseded_by` target exists AND is newer — records
                // written by the pre-fix write path carry the field pointing
                // at an OLDER predecessor, so they reappear here with no
                // migration; predecessors point at their newer successor
                // and stay hidden.
                let superseded = match doc.get("superseded_by") {
                    Some(Value::String(target)) => match db.get(col.as_str(), target)? {
                        Some(tdoc) => int_field(&tdoc, "ts") > int_field(&doc, "ts"),
                        None => false,
                    },
                    _ => false,
                };
                let mut stale_ref = false;
                if let Some(Value::String(raw)) = doc.get("source_refs") {
                    if let Ok(refs) = serde_json::from_str::<Vec<serde_json::Value>>(raw) {
                        for r in refs {
                            let path = r.get("path").and_then(|v| v.as_str()).unwrap_or("");
                            let hash = r.get("hash").and_then(|v| v.as_str()).unwrap_or("");
                            if path.is_empty() || hash.is_empty() {
                                continue;
                            }
                            let abs = root_dir.join(path);
                            let cur = std::fs::read(&abs)
                                .ok()
                                .map(|b| {
                                    use sha2::{Digest, Sha256};
                                    Sha256::digest(&b).iter().map(|x| format!("{x:02x}")).collect::<String>()
                                });
                            if cur.as_deref() != Some(hash) {
                                stale_ref = true;
                                break;
                            }
                        }
                    }
                }
                // Default search drops expired/superseded records; an
                // explicit query for a stale source keeps the record but
                // flags it so an agent can reconcile tiers (never a hard
                // delete — episodic memory is an immutable log).
                if !valid || superseded {
                    continue;
                }
                let mut hit = serde_json::json!({
                    "id": id,
                    "kind": kind.as_str(),
                    "score": score,
                    "text": str_field(&doc, "text"),
                    "ts": int_field(&doc, "ts"),
                    "stale_source": stale_ref,
                });
                // #71: echo the task scope when the record carries one.
                if let Some(Value::String(task)) = doc.get("task_id") {
                    hit["task_id"] = serde_json::Value::String(task.clone());
                }
                hits.push(hit);
            }
        }
        hits.sort_by(|a, b| b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal));
        hits.truncate(k);
        Ok::<_, anyhow::Error>(serde_json::json!({ "hits": hits }))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct MemoryForget {
    pub project_id: String,
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

pub async fn memory_forget(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<MemoryForget>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    if let Some(agent) = input.agent_id.as_deref() {
        auth.require_agent(agent).map_err(auth_err)?;
    }
    if let Some(session) = input.session_id.as_deref() {
        auth.require_session(session).map_err(auth_err)?;
    }
    let col = memory_col(&input.kind).map_err(err400)?;
    let engine = state.engine.clone();
    let (pid, id) = (input.project_id.clone(), input.id.clone());
    let sub = auth.sub.clone();
    let is_admin = auth.admin;
    let req_agent = input.agent_id.clone();
    let req_session = input.session_id.clone();
    let allowed_agents = auth.allowed_agents();
    let allowed_sessions = auth.allowed_sessions();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        if let Some(doc) = db.get(col, &id)? {
            let field_eq = |doc: &HakoDoc, field: &str, expected: &str| {
                matches!(doc.get(field), Some(Value::String(v)) if v == expected)
            };
            let field_in = |doc: &HakoDoc, field: &str, list: &[String]| {
                matches!(doc.get(field), Some(Value::String(v)) if list.contains(v))
            };
            let allowed = is_admin
                || (field_eq(&doc, "user_id", &sub)
                    && req_agent.as_deref().is_none_or(|a| field_eq(&doc, "agent_id", a))
                    && allowed_agents
                        .as_ref()
                        .is_none_or(|list| field_in(&doc, "agent_id", list))
                    && req_session.as_deref().is_none_or(|s| field_eq(&doc, "session_id", s))
                    && allowed_sessions
                        .as_ref()
                        .is_none_or(|list| field_in(&doc, "session_id", list)));
            if !allowed {
                return Ok::<_, anyhow::Error>(serde_json::json!({ "forbidden": true }));
            }
        }
        db.delete(col, &id)?; // soft delete (restoreable) ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â hakodb v0.20.0
        Ok::<_, anyhow::Error>(serde_json::json!({ "forgotten": id }))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    if res.get("forbidden").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err(auth_err(StatusCode::FORBIDDEN));
    }
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct BackfillOwner {
    pub project_id: String,
    pub user_id: String,
    /// episodic | semantic | procedural; tanpa ini = semua koleksi
    pub kind: Option<String>,
}

/// Stamp `user_id` pada dokumen memory lama yang belum punya owner.
/// Hanya admin. Dokumen tanpa user_id disembunyikan dari user biasaÃƒÂ§Ã¢â‚¬ÂºÃ‚Â´ÃƒÂ¥Ã‹â€ Ã‚Â° backfill.
pub async fn admin_backfill_owner(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<BackfillOwner>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    require_admin(&auth)?;
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let cols: Vec<String> = match input.kind.as_deref() {
        Some(k) => vec![memory_col(k).map_err(err400)?.to_string()],
        None => crate::store::MEMORY_COLLECTIONS.iter().map(|c| c.to_string()).collect(),
    };
    let engine = state.engine.clone();
    let (pid, owner) = (input.project_id.clone(), input.user_id.clone());
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        let mut stamped = 0usize;
        for col in cols {
            let q = hakodb::query::query::Query::new(&col).limit(100_000);
            let rows = db.query(q)?;
            for (id, mut doc) in rows {
                if doc.get("user_id").is_none() {
                    doc.insert("user_id", Value::String(owner.clone()));
                    db.put(&col, &id, &doc)?;
                    stamped += 1;
                }
            }
        }
        if stamped > 0 && !db.await_quiescent(std::time::Duration::from_secs(10)) {
            return Err(anyhow!("index settle timeout after owner backfill"));
        }
        Ok::<_, anyhow::Error>(serde_json::json!({ "stamped": stamped }))
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct RevokeToken {
    /// token lengkap (dari header klien) ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â jti/fingerprint dihitung server
    pub token: Option<String>,
    /// atau langsung kunci revokasi (jti)
    pub jti: Option<String>,
}

/// Cabut token: rotasi = mint token baru via hakomemory-token lalu cabut yang lama.
pub async fn admin_revoke(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<RevokeToken>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    require_admin(&auth)?;
    let key = if let Some(jti) = input.jti {
        jti
    } else if let Some(token) = input.token {
        crate::auth::token_key(&state.auth, &token).map_err(auth_err)?
    } else {
        return Err(err400(anyhow!("token atau jti wajib")));
    };
    state.revoke_token(key.clone()).map_err(err500)?;
    Ok(Json(serde_json::json!({ "revoked": key })))
}

// ---- util ----

fn memory_col(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "episodic" => "mem_episodic",
        "semantic" => "mem_semantic",
        "procedural" => "mem_procedural",
        other => return Err(anyhow!("kind tidak dikenal: {other}")),
    })
}

fn str_field(doc: &HakoDoc, key: &str) -> String {
    match doc.get(key) {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn int_field(doc: &HakoDoc, key: &str) -> i64 {
    match doc.get(key) {
        Some(Value::Int(i)) => *i,
        _ => 0,
    }
}

#[allow(dead_code)]
fn _assert_pub_invariants() {
    let _ = project_id("x");
}

// ---- generic documents (#6) ----

use hakomemory_core::docs;

fn validate_source_uri(
    auth: &AuthContext,
    uri: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let path = std::path::Path::new(uri);
    if path.is_absolute() && path.exists() {
        validate_ingest_path(auth, uri)?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct DocumentUpsert {
    pub project_id: String,
    #[serde(flatten)]
    pub document: docs::DocumentInput,
}

pub async fn documents_upsert(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<DocumentUpsert>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    validate_source_uri(&auth, &input.document.source_uri)?;
    let (pid, doc) = (input.project_id.clone(), input.document);
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        docs::upsert_document(project.db(), &project.embedder_handle(), doc)})
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(serde_json::to_value(res).map_err(|e| err500(anyhow!("serialize: {e}")))?))
}

#[derive(Deserialize)]
pub struct DocumentBatch {
    pub project_id: String,
    pub documents: Vec<docs::DocumentInput>,
}

pub async fn documents_batch(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<DocumentBatch>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    for document in &input.documents {
        validate_source_uri(&auth, &document.source_uri)?;
    }
    let (pid, documents) = (input.project_id.clone(), input.documents);
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let mut records = Vec::new();
        for document in documents {
            records.push(docs::upsert_document(
                project.db(),
                &project.embedder_handle(),
                document,
            )?);
        }
        Ok::<_, anyhow::Error>(records)
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(serde_json::to_value(res).map_err(|e| err500(anyhow!("serialize: {e}")))?))
}

#[derive(Deserialize)]
pub struct DocumentGetParams {
    pub project_id: String,
    pub source_uri: String,
}

pub async fn documents_get(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Query(params): Query<DocumentGetParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &params.project_id).map_err(auth_err)?;
    validate_source_uri(&auth, &params.source_uri)?;
    let (pid, uri) = (params.project_id.clone(), params.source_uri.clone());
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        docs::get_document(project.db(), &uri)})
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    match res {
        Some(view) => Ok(Json(serde_json::to_value(view).map_err(|e| err500(anyhow!("serialize: {e}")))?)),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "document not found" })),
        )),
    }
}

#[derive(Deserialize)]
pub struct DocumentListParams {
    pub project_id: String,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default = "default_doc_limit")]
    pub limit: usize,
}

fn default_doc_limit() -> usize {
    50
}

pub async fn documents_list(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Query(params): Query<DocumentListParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &params.project_id).map_err(auth_err)?;
    let (pid, collection, limit) = (
        params.project_id.clone(),
        params.collection.clone(),
        params.limit,
    );
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        docs::list_documents(project.db(), collection.as_deref(), limit)})
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(serde_json::json!({ "documents": res })))
}

#[derive(Deserialize)]
pub struct DocumentDelete {
    pub project_id: String,
    pub source_uri: String,
}

pub async fn documents_delete(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<DocumentDelete>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    validate_source_uri(&auth, &input.source_uri)?;
    let (pid, uri) = (input.project_id.clone(), input.source_uri.clone());
    let response_uri = uri.clone();
    let engine = state.engine.clone();
    let deleted = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        docs::delete_document(project.db(), &uri)})
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    if deleted {
        Ok(Json(serde_json::json!({ "deleted": response_uri })))
    } else {
        Err(error_response(
            StatusCode::NOT_FOUND,
            "E_NOT_FOUND",
            "document not found",
        ))
    }
}

#[derive(Deserialize)]
pub struct DocumentScan {
    pub project_id: String,
    pub path: String,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default)]
    pub strategy: docs::ChunkStrategy,
    #[serde(default = "docs::default_max_lines")]
    pub max_lines: usize,
    #[serde(default)]
    pub overlap: usize,
}

pub async fn documents_scan(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<DocumentScan>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    validate_ingest_path(&auth, &input.path)?;
    let options = docs::DocumentInput {
        source_uri: String::new(),
        content: String::new(),
        collection: input.collection,
        title: None,
        metadata: None,
        strategy: input.strategy,
        max_lines: input.max_lines,
        overlap: input.overlap,
        mtime: None,
    };
    let (pid, path) = (input.project_id.clone(), input.path.clone());
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        docs::scan_directory(project.db(), &project.embedder_handle(), std::path::Path::new(&path), &options)})
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(serde_json::to_value(res).map_err(|e| err500(anyhow!("serialize: {e}")))?))
}

#[derive(Deserialize)]
pub struct MigrateInput {
    pub project_id: String,
    #[serde(default)]
    pub dry_run: bool,
}

pub async fn admin_migrate(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<MigrateInput>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let (pid, dry_run) = (input.project_id.clone(), input.dry_run);
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        docs::migrate(project.db(), dry_run)})
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(serde_json::to_value(res).map_err(|e| err500(anyhow!("serialize: {e}")))?))
}
// ---- generic filtered retrieval (#7) ----

use hakomemory_core::retrieval;

#[derive(Deserialize)]
pub struct DocumentSearch {
    pub project_id: String,
    #[serde(flatten)]
    pub query: retrieval::RetrievalQuery,
}

pub async fn documents_search(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    Json(input): Json<DocumentSearch>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let (pid, query) = (input.project_id.clone(), input.query);
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let mut query = query;
        if query.project_root.is_none() {
            // Freshness (#57): stale flags need the project root.
            query.project_root = crate::store::read_root(project.db()).ok().flatten();
        }
        retrieval::search(project.db(), &project.embedder_handle(), &query)
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(err500)?;
    Ok(Json(serde_json::to_value(res).map_err(|e| err500(anyhow!("serialize: {e}")))?))
}
// ---- generic graph analytics (#8) ----

use hakomemory_core::graph;

#[derive(Deserialize)]
pub struct GraphQuery {
    pub project_id: String,
    #[serde(flatten)]
    pub options: graph::GraphRequest,
    /// Target node for `/v1/graph/path` (`collection/id` or bare id).
    #[serde(default)]
    pub target: Option<String>,
}

pub async fn graph_analytics(
    Extension(auth): Extension<AuthContext>,
    State(state): State<Arc<AppState>>,
    uri: axum::http::Uri,
    Json(input): Json<GraphQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.authorize_project(&auth, &input.project_id).map_err(auth_err)?;
    let operation = uri.path().rsplit('/').next().unwrap_or("").to_string();
    let (pid, options, target) = (
        input.project_id.clone(),
        input.options,
        input.target.clone(),
    );
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let project = engine.project_by_id(&pid)?;
        let db = project.db();
        match operation.as_str() {
            "rank" => graph::rank(db, &options),
            "community" => graph::community(db, &options),
            "components" => graph::components(db, &options),
            "degrees" => graph::degrees(db, &options),
            "cycle" => graph::cycle(db, &options),
            "topo" => graph::topo(db, &options),
            "subgraph" => graph::subgraph(db, &options),
            "export" => graph::export(db, &options),
            "path" => {
                let target = target.ok_or_else(|| {
                    hakomemory_core::error::Error::InvalidInput("target is required".into())
                })?;
                graph::path(db, &options, &target)
            }
            other => Err(hakomemory_core::error::Error::InvalidInput(format!(
                "unknown graph operation '{other}'"
            ))),
        }
    })
    .await
    .map_err(|e| err500(anyhow!("join: {e}")))?
    .map_err(|e| err500(anyhow!("graph: {e}")))?;
    Ok(Json(serde_json::to_value(res).map_err(|e| err500(anyhow!("serialize: {e}")))?))
}