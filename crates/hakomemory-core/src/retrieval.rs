//! Composable retrieval over document chunks with filter pushdown,
//! token budgeting and citations.

use crate::docs::{self, Citation};
use crate::embed::SharedEmbedder;
use anyhow::Result;
use hakodb::document::hako_doc::HakoDoc;
use hakodb::document::value::Value;
use hakodb::engine::Hako;
use hakodb::query::filter::{Filter, Operator};
use hakodb::query::query::Query;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetrievalMode {
    /// Vector ANN only (`find_near_scored_filtered`).
    Vector,
    /// Full-text only (`Match` filter, engine FTS index).
    Fts,
    /// Reciprocal-rank fusion of vector + FTS (`hybrid_search_filtered`).
    #[default]
    Hybrid,
    /// Hybrid seeds expanded through generic `relations` graph edges.
    HybridGraph,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FilterSpec {
    pub field: String,
    pub op: String,
    pub value: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetrievalQuery {
    pub query: String,
    #[serde(default)]
    pub mode: RetrievalMode,
    #[serde(default)]
    pub filters: Vec<FilterSpec>,
    #[serde(default = "default_k")]
    pub k: usize,
    #[serde(default = "default_rrf_k")]
    pub rrf_k: usize,
    #[serde(default)]
    pub budget_tokens: Option<usize>,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default = "default_citations")]
    pub citations: bool,
    /// Include the parent section chunk in expanded hits.
    #[serde(default)]
    pub expand_parent: bool,
    /// Edge collection used by `hybridgraph` expansion (default `relations`).
    #[serde(default)]
    pub graph_via: Option<String>,
    #[serde(default = "default_graph_hops")]
    pub graph_hops: usize,
    /// Project root for stale computation (#57): hit files are
    /// re-hashed against their stored `content_hash`. Absent = no
    /// stale flags (all hits report `stale=false`).
    #[serde(default)]
    pub project_root: Option<String>,
}

fn default_k() -> usize {
    8
}

fn default_rrf_k() -> usize {
    60
}

fn default_citations() -> bool {
    true
}

fn default_graph_hops() -> usize {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetrievalHit {
    pub chunk_id: String,
    pub document_id: String,
    pub score: f64,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub citation: Option<Citation>,
    /// True when the source file changed or vanished since indexing
    /// (#57; always false when no project root/hash is available).
    #[serde(default)]
    pub stale: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetrievalResponse {
    pub hits: Vec<RetrievalHit>,
    pub used_tokens: usize,
    pub budget_tokens: Option<usize>,
    pub mode: RetrievalMode,
}

fn engine_value(value: &serde_json::Value) -> Value {
    match value {
        serde_json::Value::String(text) => Value::String(text.clone()),
        serde_json::Value::Number(number) if number.is_i64() => {
            Value::Int(number.as_i64().unwrap_or_default())
        }
        serde_json::Value::Number(number) => Value::Float(number.as_f64().unwrap_or_default()),
        serde_json::Value::Bool(flag) => Value::Bool(*flag),
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Array(items) => {
            Value::Array(items.iter().map(engine_value).collect())
        }
        serde_json::Value::Object(_) => Value::String(value.to_string()),
    }
}

fn engine_filters(specs: &[FilterSpec], collection: Option<&str>) -> Vec<Filter> {
    let mut filters: Vec<Filter> = specs
        .iter()
        .filter_map(|spec| {
            let op = match spec.op.as_str() {
                "eq" => Operator::Eq,
                "ne" => Operator::Ne,
                "gt" => Operator::Gt,
                "gte" => Operator::Gte,
                "lt" => Operator::Lt,
                "lte" => Operator::Lte,
                "match" => Operator::Match,
                "matchPrefix" => Operator::MatchPrefix,
                "contains" => Operator::Contains,
                "startsWith" => Operator::StartsWith,
                "in" => Operator::In,
                _ => return None,
            };
            Some(Filter {
                field: spec.field.clone(),
                op,
                value: engine_value(&spec.value),
            })
        })
        .collect();
    if let Some(collection) = collection {
        filters.push(Filter {
            field: "collection".into(),
            op: Operator::Eq,
            value: Value::String(collection.to_string()),
        });
    }
    filters
}

fn str_field(doc: &HakoDoc, field: &str) -> String {
    match doc.get(field) {
        Some(Value::String(value)) => value.clone(),
        Some(value) => format!("{value:?}"),
        None => String::new(),
    }
}

fn int_field(doc: &HakoDoc, field: &str) -> usize {
    match doc.get(field) {
        Some(Value::Int(value)) => (*value).max(0) as usize,
        _ => 0,
    }
}

fn citation(doc: &HakoDoc) -> Citation {
    let document_id = str_field(doc, "doc_id");
    Citation {
        source_uri: {
            let uri = str_field(doc, "source_uri");
            if uri.is_empty() { str_field(doc, "path") } else { uri }
        },
        document_id,
        heading: str_field(doc, "heading_path"),
        start_line: int_field(doc, "start_line"),
        end_line: int_field(doc, "end_line"),
        content_hash: match doc.get("content_hash") {
            Some(Value::String(h)) => Some(h.clone()),
            _ => None,
        },
        indexed_at: match doc.get("indexed_at") {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        },
        git_head: match doc.get("git_head") {
            Some(Value::String(g)) => Some(g.clone()),
            _ => None,
        },
    }
}

/// Freshness check for one codebase chunk (#57): true when the file is
/// missing, escapes the project root (including via symlink or `..`),
/// or its current SHA-256 differs from the stored `content_hash`.
/// Callers pass the canonicalized root plus the root as spelled, and
/// cache per distinct path (hits repeat files).
pub(crate) fn is_stale_at(canon_root: &Path, root: &Path, rel: &str, hash: &str) -> bool {
    let path = root.join(rel);
    let Ok(canon) = std::fs::canonicalize(&path) else {
        return true;
    };
    if !canon.starts_with(canon_root) {
        return true;
    }
    match std::fs::read(&canon) {
        Ok(bytes) => {
            let cur: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
            cur != hash
        }
        Err(_) => true,
    }
}

/// Collect document ids connected to a seed through generic edge documents
/// (`_from`/`_to` references). Bounded BFS; embedded scale only.
fn related_doc_ids(
    db: &Hako,
    seed: &str,
    via: &str,
    hops: usize,
    limit: usize,
) -> Vec<String> {
    let mut frontier = std::collections::HashSet::from([seed.to_string()]);
    let mut visited = frontier.clone();
    let mut output = Vec::new();
    for _ in 0..hops.clamp(1, 4) {
        if output.len() >= limit {
            break;
        }
        let rows = db
            .query(Query::new(via).limit(limit.max(100)))
            .unwrap_or_default();
        let mut next = std::collections::HashSet::new();
        for (_, doc) in rows {
            let (from, to) = match (doc.get("_from"), doc.get("_to")) {
                (Some(Value::Reference { collection: fc, doc_id: fi }),
                 Some(Value::Reference { collection: tc, doc_id: ti })) => {
                    ((fc, fi), (tc, ti))
                }
                _ => continue,
            };
            if from.0.as_str() != docs::DOCUMENTS && to.0.as_str() != docs::DOCUMENTS {
                continue;
            }
            if from.0.as_str() == docs::DOCUMENTS && frontier.contains(from.1.as_str())
                && visited.insert(to.1.clone())
            {
                output.push(to.1.clone());
                next.insert(to.1.clone());
            }
            if to.0.as_str() == docs::DOCUMENTS && frontier.contains(to.1.as_str())
                && visited.insert(from.1.clone())
            {
                output.push(from.1.clone());
                next.insert(from.1.clone());
            }
        }
        frontier = next;
        if frontier.is_empty() {
            break;
        }
    }
    output
}

/// Retrieve chunks. Filters go into the engine admission path before any
/// side-candidate truncation, so `k` and the FTS 4096 cap do not lose matches.
pub fn search(
    db: &Hako,
    embedder: &SharedEmbedder,
    request: &RetrievalQuery,
) -> Result<RetrievalResponse> {
    let k = request.k.clamp(1, 1000);
    let pool = k.saturating_mul(4).min(4000);
    let filters = engine_filters(&request.filters, request.collection.as_deref());
    let vector = embedder.embed_one(&request.query)?;

    let mut candidates: Vec<(String, f64, HakoDoc)> = match request.mode {
        RetrievalMode::Hybrid | RetrievalMode::HybridGraph => db.hybrid_search_filtered(
            docs::CHUNKS,
            "content",
            &request.query,
            "emb",
            &vector,
            pool,
            request.rrf_k,
            &filters,
        )?,
        RetrievalMode::Vector => db.find_near_scored_filtered(
            docs::CHUNKS,
            "emb",
            &vector,
            pool,
            None,
            &filters,
        )?,
        RetrievalMode::Fts => {
            let mut query = Query::new(docs::CHUNKS)
                .where_filter("content", Operator::Match, Value::String(request.query.clone()))
                .limit(pool);
            for filter in &filters {
                query = query.where_filter(&filter.field, filter.op, filter.value.clone());
            }
            db.query(query)?
                .into_iter()
                .map(|(id, doc)| (id, 0.0, doc))
                .collect()
        }
    };

    if request.mode == RetrievalMode::HybridGraph {
        let via = request
            .graph_via
            .clone()
            .unwrap_or_else(|| "relations".to_string());
        let seeds: Vec<String> = candidates
            .iter()
            .take(5)
            .map(|(_, _, doc)| str_field(doc, "doc_id"))
            .filter(|id| !id.is_empty())
            .collect();
        let mut related = Vec::new();
        for seed in seeds {
            related.extend(related_doc_ids(db, &seed, &via, request.graph_hops, pool));
        }
        let mut seen: std::collections::HashSet<String> =
            candidates.iter().map(|(id, _, _)| id.clone()).collect();
        for document_id in related {
            let mut query = Query::new(docs::CHUNKS)
                .where_filter("doc_id", Operator::Eq, Value::String(document_id))
                .limit(pool);
            for filter in &filters {
                query = query.where_filter(&filter.field, filter.op, filter.value.clone());
            }
            for (id, doc) in db.query(query).unwrap_or_default() {
                if seen.insert(id.clone()) {
                    candidates.push((id, 0.0, doc));
                }
            }
        }
    }

    // Score conventions differ per mode (#28): Vector scores are engine
    // distances (lower = nearer, ascending), Hybrid scores are RRF sums
    // (higher = more relevant, descending). An unconditional descending
    // sort returned the farthest vector neighbours first and cut the
    // nearest at k. Fts scores are all 0.0, so order-neutral either way.
    let ascending = request.mode == RetrievalMode::Vector;
    candidates.sort_by(|a, b| {
        let ord = if ascending {
            a.1.partial_cmp(&b.1)
        } else {
            b.1.partial_cmp(&a.1)
        };
        ord.unwrap_or(std::cmp::Ordering::Equal)
    });

    let budget = request.budget_tokens;
    let mut used_tokens = 0usize;
    // Freshness (#57): canonical root once; per-path verdicts cached
    // (hits repeat files). Only hits actually packed pay the hash.
    let root_path = request.project_root.as_deref().map(Path::new);
    let canon_root = root_path.and_then(|p| std::fs::canonicalize(p).ok());
    let mut stale_cache: HashMap<String, bool> = HashMap::new();
    let mut hits = Vec::new();
    for (chunk_id, score, doc) in candidates {
        if hits.len() >= k {
            break;
        }
        let mut text = str_field(&doc, "content");
        if request.expand_parent {
            if let Some(Value::String(parent_id)) = doc.get("parent_id") {
                if let Ok(Some(parent)) = db.get(docs::CHUNKS, parent_id) {
                    let parent_text = str_field(&parent, "content");
                    if !parent_text.is_empty() && parent_text != text {
                        text = format!("{parent_text}\n{text}");
                    }
                }
            }
        }
        let tokens = text.chars().count().div_ceil(4);
        if let Some(budget) = budget {
            if used_tokens + tokens > budget {
                continue;
            }
            used_tokens += tokens;
        }
        let stale = match (&canon_root, root_path, doc.get("path"), doc.get("content_hash")) {
            (Some(cr), Some(root), Some(Value::String(rel)), Some(Value::String(h)))
                if !rel.is_empty() && !h.is_empty() =>
            {
                *stale_cache
                    .entry(rel.clone())
                    .or_insert_with(|| is_stale_at(cr, root, rel, h))
            }
            _ => false,
        };
        hits.push(RetrievalHit {
            chunk_id,
            document_id: str_field(&doc, "doc_id"),
            score,
            text,
            citation: request.citations.then(|| citation(&doc)),
            stale,
        });
    }

    Ok(RetrievalResponse {
        hits,
        used_tokens,
        budget_tokens: budget,
        mode: request.mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_conversion_covers_common_ops() {
        let specs = vec![
            FilterSpec { field: "collection".into(), op: "eq".into(), value: json_str("wiki") },
            FilterSpec { field: "price".into(), op: "gte".into(), value: serde_json::json!(10) },
            FilterSpec { field: "tags".into(), op: "in".into(), value: serde_json::json!(["ai"]) },
            FilterSpec { field: "x".into(), op: "bogus".into(), value: serde_json::json!(1) },
        ];
        let filters = engine_filters(&specs, Some("notes"));
        assert_eq!(filters.len(), 4); // 3 valid + collection pushdown; bogus dropped
        assert_eq!(filters[0].op, Operator::Eq);
        assert_eq!(filters[1].op, Operator::Gte);
        assert_eq!(filters[2].op, Operator::In);
        assert_eq!(filters[3].field, "collection");
    }

    /// Freshness edges (#57): match fresh, mismatch/missing/escape stale.
    #[test]
    fn is_stale_at_edges() {
        use sha2::Digest as _;
        let base = std::env::temp_dir().join(format!(
            "hakomemory-stale-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let canon_root = std::fs::canonicalize(&root).unwrap();
        let content = b"pub fn a() {}\n";
        std::fs::write(root.join("a.rs"), content).unwrap();
        let hash: String = Sha256::digest(content).iter().map(|b| format!("{b:02x}")).collect();
        assert!(!is_stale_at(&canon_root, &root, "a.rs", &hash), "matching hash is fresh");
        assert!(is_stale_at(&canon_root, &root, "a.rs", "deadbeef"), "mismatch is stale");
        assert!(is_stale_at(&canon_root, &root, "missing.rs", &hash), "missing file is stale");
        // Escape via .. resolves outside the root even with a matching hash.
        std::fs::write(base.join("outside.rs"), content).unwrap();
        assert!(is_stale_at(&canon_root, &root, "../outside.rs", &hash), "escape is stale");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// hakodb 0.25.6 (#503 unified-match): an absent field fails every
    /// value op, `ne` included; a present null is a value and compares
    /// normally (null != 1). Pins the generic-query contract deliberately
    /// (pre-0.25.6, `ne` on an absent field matched).
    #[test]
    fn ne_filter_excludes_absent_field_docs() {
        let dir = std::env::temp_dir().join(format!(
            "hakomemory-ne-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Hako::open(&dir, hakodb::config::HakoConfig::default()).unwrap();
        let mk = |id: &str, x: Option<Value>| {
            let mut doc = HakoDoc::default();
            if let Some(v) = x {
                doc.insert("x", v);
            }
            db.put("notes", id, &doc).unwrap();
        };
        mk("a", Some(Value::Int(1)));
        mk("b", None);
        mk("c", Some(Value::Null));
        let specs = vec![FilterSpec { field: "x".into(), op: "ne".into(), value: serde_json::json!(1) }];
        let filters = engine_filters(&specs, None);
        let mut query = Query::new("notes").limit(100);
        for f in &filters {
            query = query.where_filter(&f.field, f.op, f.value.clone());
        }
        let mut ids: Vec<String> = db.query(query).unwrap().into_iter().map(|(id, _)| id).collect();
        ids.sort();
        assert_eq!(ids, vec!["c".to_string()], "ne: absent field excluded, present-null included");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #28 regression: vector-mode hits are nearest-first (distances
    /// ascending; the identical-text doc at distance 0 leads, not last),
    /// while hybrid hits stay RRF-descending.
    #[test]
    fn vector_mode_returns_nearest_first() {
        use crate::store::{ensure_schema, EmbeddingSpec};
        let dir = std::env::temp_dir().join(format!(
            "hakomemory-vecsort-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Hako::open(&dir, hakodb::config::HakoConfig::default()).unwrap();
        let spec = EmbeddingSpec {
            model_id: "mock".into(),
            provider: "local".into(),
            dim: 384,
            metric: "Cosine".into(),
        };
        ensure_schema(&db, &spec).unwrap();
        let embedder = SharedEmbedder::mock(384);
        for (id, text) in [("a", "alpha fox"), ("b", "beta dog"), ("c", "gamma bird")] {
            let mut doc = HakoDoc::default();
            doc.insert("doc_id", Value::String(format!("doc-{id}")));
            doc.insert("content", Value::String(text.into()));
            doc.insert(
                "emb",
                Value::Binary(hakodb::index::vector::encode_f32s(&embedder.embed_one(text).unwrap())),
            );
            db.put(docs::CHUNKS, id, &doc).unwrap();
        }
        let req = RetrievalQuery {
            query: "alpha fox".into(),
            mode: RetrievalMode::Vector,
            filters: vec![],
            k: 3,
            rrf_k: 60,
            budget_tokens: None,
            collection: None,
            citations: false,
            expand_parent: false,
            graph_via: None,
            graph_hops: 1,
            project_root: None,
        };
        // The vector index is built asynchronously; under parallel test
        // load the first search can race the build and see 0 hits. Poll
        // until the three writes are visible (bounded, no sleeps on the
        // happy path). Pre-existing flake, not a #57 change.
        let mut res = search(&db, &embedder, &req).unwrap();
        for _ in 0..200 {
            if res.hits.len() == 3 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            res = search(&db, &embedder, &req).unwrap();
        }
        assert_eq!(res.hits.len(), 3);
        assert_eq!(res.hits[0].chunk_id, "a", "nearest (distance 0) must be first: {:?}", res.hits.iter().map(|h| h.chunk_id.clone()).collect::<Vec<_>>());
        let scores: Vec<f64> = res.hits.iter().map(|h| h.score).collect();
        assert!(scores.windows(2).all(|w| w[0] <= w[1]), "vector scores ascending: {scores:?}");

        let req_h = RetrievalQuery { mode: RetrievalMode::Hybrid, ..req };
        let res_h = search(&db, &embedder, &req_h).unwrap();
        let scores_h: Vec<f64> = res_h.hits.iter().map(|h| h.score).collect();
        assert!(
            scores_h.windows(2).all(|w| w[0] >= w[1]),
            "hybrid scores descending: {scores_h:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn json_str(value: &str) -> serde_json::Value {
        serde_json::Value::String(value.to_string())
    }
}
