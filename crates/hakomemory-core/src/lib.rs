//! hakomemory-core — library-first facade for the local knowledge engine.
//!
//! No axum, no `MEMORYBOX_*` environment variables, no server process. The
//! embedder is injected by the caller (use `SharedEmbedder::mock` for offline
//! tests), and every project is a HakoDB directory owned by one writer.
//!
//! The server crate re-exports the engine modules and builds its HTTP adapter
//! on top of this facade, so both paths share exactly the same logic.

pub mod config;
pub mod docs;
pub mod embed;
pub mod error;
pub mod graph;
pub mod indexer;
pub mod parser;
pub mod retrieval;
pub mod sources;
pub mod store;
pub mod watcher;

use crate::embed::SharedEmbedder;
use crate::error::{Error, Result};
use crate::store::{EmbeddingSpec, ProjectStore};
use hakodb::document::hako_doc::HakoDoc;
use hakodb::document::value::Value;
use hakodb::engine::Hako;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Configuration injected by a library caller. Nothing is read from env.
pub struct EngineConfig {
    pub data_dir: PathBuf,
    pub embedder: Arc<SharedEmbedder>,
    pub spec: EmbeddingSpec,
    pub max_projects: usize,
    pub idle_ttl: Duration,
}

impl EngineConfig {
    pub fn new(data_dir: impl Into<PathBuf>, embedder: Arc<SharedEmbedder>) -> Self {
        let spec = EmbeddingSpec {
            model_id: "library".into(),
            dim: embedder.dim(),
            metric: "Cosine".into(),
            provider: "local".into(),
        };
        Self {
            data_dir: data_dir.into(),
            embedder,
            spec,
            max_projects: 8,
            idle_ttl: Duration::from_secs(1800),
        }
    }

    pub fn with_spec(mut self, spec: EmbeddingSpec) -> Self {
        self.spec = spec;
        self
    }
}

/// The engine handle. Clone-free: share it with `Arc` across threads.
/// Owns the watcher registry so library paths get the same auto-watch
/// lifecycle as the HTTP server (#58).
pub struct Engine {
    store: Arc<ProjectStore>,
    embedder: Arc<SharedEmbedder>,
    watches: Arc<watcher::WatchRegistry>,
    /// False disables auto-watch for this engine (server env
    /// `MEMORYBOX_WATCH=0` maps here).
    auto_watch: bool,
}

impl Engine {
    pub fn open(config: EngineConfig) -> Result<Self> {
        std::fs::create_dir_all(&config.data_dir)
            .map_err(|e| Error::Storage(format!("cannot create data dir: {e}")))?;
        let store = Arc::new(ProjectStore::with_limits_and_spec(
            config.data_dir,
            config.max_projects,
            config.idle_ttl,
            config.spec,
        ));
        Ok(Self {
            store,
            embedder: config.embedder,
            watches: Arc::new(watcher::WatchRegistry::default()),
            auto_watch: true,
        })
    }

    /// Wrap an existing store (used by the HTTP adapter so both paths share
    /// one HakoDB pool and one exclusive lock per project).
    pub fn from_store(store: Arc<ProjectStore>, embedder: Arc<SharedEmbedder>) -> Self {
        Self {
            store,
            embedder,
            watches: Arc::new(watcher::WatchRegistry::default()),
            auto_watch: true,
        }
    }

    /// Disable auto-watch for library callers that manage watchers themselves.
    pub fn with_auto_watch(mut self, on: bool) -> Self {
        self.auto_watch = on;
        self
    }

    /// The shared watch registry (also used by the HTTP adapter).
    pub fn watches(&self) -> Arc<watcher::WatchRegistry> {
        self.watches.clone()
    }

    /// Public entry for the HTTP adapter's boot reconcile (#58).
    pub fn ensure_watch_public(&self, pid: &str, root: Option<&str>) {
        self.ensure_watch(pid, root);
    }

    /// Ensure a watcher for `pid` (idempotent via the registry). Boot
    /// reconcile + error recovery live in the watcher thread (#58).
    fn ensure_watch(&self, pid: &str, root: Option<&str>) {
        if !self.auto_watch || !self.watches.ensure(pid) {
            return;
        }
        let Some(root) = root.map(std::path::PathBuf::from).filter(|p| p.is_dir()) else {
            self.watches.remove(pid);
            return;
        };
        if let Err(e) = watcher::spawn(
            self.store.clone(),
            self.embedder.clone(),
            pid.to_string(),
            root,
            self.watches.clone(),
        ) {
            tracing::warn!(pid = %pid, "watcher spawn failed: {e}");
        }
    }

    /// Open (or attach to) a project by its canonical filesystem path.
    pub fn project(&self, canonical_path: &str) -> Result<ProjectHandle> {
        let (pid, db) = self.store.open_project(canonical_path)?;
        self.ensure_watch(&pid, Some(canonical_path));
        Ok(ProjectHandle { pid, db, embedder: self.embedder.clone() })
    }

    /// Attach to an already-registered project id (survives restarts).
    pub fn project_by_id(&self, pid: &str) -> Result<ProjectHandle> {
        let db = self.store.get(pid)?;
        let root = store::read_root(&db).ok().flatten();
        self.ensure_watch(pid, root.as_deref());
        Ok(ProjectHandle { pid: pid.to_string(), db, embedder: self.embedder.clone() })
    }

    pub fn store(&self) -> Arc<ProjectStore> {
        self.store.clone()
    }

    pub fn embedder(&self) -> Arc<SharedEmbedder> {
        self.embedder.clone()
    }
}

/// One open project. Methods are synchronous: call from a worker thread if
/// your async runtime needs to stay responsive.
pub struct ProjectHandle {
    pid: String,
    db: Arc<Hako>,
    embedder: Arc<SharedEmbedder>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetrievalHit {
    pub id: String,
    pub score: f64,
    pub path: String,
    pub content: String,
    pub start_line: i64,
    /// Source-file SHA-256 at index time (#57), when recorded.
    pub content_hash: Option<String>,
    /// Index time (unix micros) of the chunk (#57), when recorded.
    pub indexed_at: Option<i64>,
    /// True when the source file changed/vanished since indexing (#57).
    pub stale: bool,
}

impl ProjectHandle {
    pub fn pid(&self) -> &str {
        &self.pid
    }

    pub fn db(&self) -> &Hako {
        &self.db
    }

    pub fn embedder_handle(&self) -> Arc<SharedEmbedder> {
        self.embedder.clone()
    }

    /// Index a directory/file into this project, same semantics as
    /// `POST /v1/index/scan` (paths relative to the project root).
    pub fn scan(&self, path: &Path) -> Result<indexer::ScanReport> {
        let root = store::read_root(&self.db)?
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        indexer::scan(&self.db, &self.embedder, Path::new(&root), path)
            .map_err(Error::from)
    }

    /// Hybrid FTS+vector retrieval over `chunks`, with filter pushdown
    /// reserved for the richer retrieval API (issue #7).
    pub fn retrieve(&self, query: &str, k: usize, rrf_k: usize) -> Result<Vec<RetrievalHit>> {
        let vector = self.embedder.embed_one(query).map_err(|e| Error::Embed(e.to_string()))?;
        let rows = self
            .db
            .hybrid_search("chunks", "content", query, "emb", &vector, k, rrf_k)
            .map_err(|e| Error::Storage(e.to_string()))?;
        // Freshness (#57): same per-hit-file hash check as documents/search.
        let root = crate::store::read_root(&self.db)
            .ok()
            .flatten()
            .map(std::path::PathBuf::from);
        let canon_root = root.as_deref().and_then(|p| std::fs::canonicalize(p).ok());
        let mut stale_cache: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for (id, score, doc) in &rows {
            let path = str_field(doc, "path");
            let content_hash = match doc.get("content_hash") {
                Some(Value::String(h)) => Some(h.clone()),
                _ => None,
            };
            let stale = match (&canon_root, &root, &content_hash) {
                (Some(cr), Some(r), Some(h)) if !path.is_empty() && !h.is_empty() => {
                    *stale_cache
                        .entry(path.clone())
                        .or_insert_with(|| crate::retrieval::is_stale_at(cr, r, &path, h))
                }
                _ => false,
            };
            out.push(RetrievalHit {
                id: id.clone(),
                score: *score,
                path,
                content: str_field(doc, "content"),
                start_line: int_field(doc, "start_line"),
                content_hash,
                indexed_at: match doc.get("indexed_at") {
                    Some(Value::Int(n)) => Some(*n),
                    _ => None,
                },
                stale,
            });
        }
        Ok(out)
    }
}

fn str_field(doc: &HakoDoc, field: &str) -> String {
    match doc.get(field) {
        Some(Value::String(s)) => s.clone(),
        Some(value) => format!("{value:?}"),
        None => String::new(),
    }
}

fn int_field(doc: &HakoDoc, field: &str) -> i64 {
    match doc.get(field) {
        Some(Value::Int(n)) => *n,
        Some(Value::Float(n)) => *n as i64,
        _ => 0,
    }
}

