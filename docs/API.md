# API

## HTTP (server adapter)

All `/v1/*` routes (except `/healthz`) require a bearer token when
`MEMORYBOX_AUTH_SECRET` is set. Errors use one envelope:

```json
{
  "error": {
    "code": "E_INPUT | E_AUTH | E_NOT_FOUND | E_STORAGE | E_RATE | E_EMBED | E_SCHEMA",
    "message": "human readable detail",
    "request_id": "hex timestamp-counter"
  }
}
```

`429` responses also carry `Retry-After: 60`.

### Projects & indexing
- `POST /v1/projects/open` — `path` or `alias` → `project_id`
- `POST /v1/index/scan`, `/v1/index/remove`, `GET /v1/index/status`
- `GET /v1/symbols/lookup`

### Memory
- `POST /v1/memory/write` — `wait_for_index: true` makes the response wait
  for index/WAL settle (read-after-write); default false for latency

### Documents
- `POST /v1/documents/upsert` / `/v1/documents/batch`
- `GET /v1/documents/get?project_id=&source_uri=`
- `GET /v1/documents/list?project_id=&collection=&limit=`
- `POST /v1/documents/delete` / `/v1/documents/scan`
- `POST /v1/documents/search` — `mode` (`vector|fts|hybrid|hybridgraph`),
  `filters`, `k`, `budget_tokens`, `citations`, `expand_parent`, `graph_via`,
  `graph_hops`. Filter ops (`eq ne gt gte lt lte match matchPrefix contains
  startsWith in`) follow engine absent-field semantics: a document lacking
  the filtered field fails every value op (including `ne`); a present
  `null` compares as a value. See `docs/MIGRATION.md`.
- `POST /v1/admin/migrate` — `dry_run`

### Realtime stream (SSE, #31)

`GET /v1/stream?project_id={pid}&collections={csv}` — `text/event-stream`,
same Bearer auth + project scope as the other `/v1/*` endpoints.
`collections` is a comma-separated subset of `documents`, `chunks`,
`mem_episodic`, `mem_semantic`, `mem_procedural`, `symbols`, `edges`
(unknown or missing → 400). Heartbeat is an SSE comment `: ping` every
15 s. There is **no snapshot burst**: list first, then subscribe, and
reconcile via list on reconnect.

Change events are single-line JSON data frames:

```json
{"kind":"add","collection":"documents","id":"...","doc":{...},"project_id":"..."}
```

`kind` is `add` (first put since subscribe), `change` (later puts), or
`remove` (`doc` is `null`). The `emb` vector field is excluded from
`doc` payloads. Backpressure is bounded: a slow consumer whose queue
fills receives one `{"kind":"resync"}` frame and the connection
closes — reconcile via list, then resubscribe. A streaming subscriber
also pins its project in memory (no LRU eviction while subscribed).

### Graph
- `POST /v1/graph/context` (legacy) and `/v1/graph/rank`, `/community`,
  `/components`, `/degrees`, `/path`, `/subgraph`, `/cycle`, `/topo`, `/export`
- All accept `collection`, `seed`, `via`, `direction`, `max_depth`, `limit`,
  `projection` (`damping`/`top` for rank). Responses contain `entities` and
  `relations` with references resolved.

Machine-readable spec: [`openapi.json`](openapi.json).

## Configuration

Optional JSON file (`hakomemory.json` in the data dir, or `MEMORYBOX_CONFIG`
path) with env overrides:

```json
{
  "provider": "local",
  "model": "intfloat/multilingual-e5-small",
  "dim": 384,
  "metric": "Cosine",
  "max_projects": 8,
  "idle_ttl_secs": 1800
}
```

Env overrides: `MEMORYBOX_MODEL`, `MEMORYBOX_EMBED_URL`,
`MEMORYBOX_EMBED_DIM`, `MEMORYBOX_EMBED_MODEL`, `MEMORYBOX_MODEL_CACHE`,
`MEMORYBOX_MAX_PROJECTS`, `MEMORYBOX_PROJECT_IDLE_SECS`.

## Rust library (non-OpenCode example)

```rust
use hakomemory_core::embed::SharedEmbedder;
use hakomemory_core::{Engine, EngineConfig};
use std::sync::Arc;

let embedder = Arc::new(SharedEmbedder::mock(384));
let engine = Engine::open(EngineConfig::new("./data", embedder))?;
let project = engine.project("/absolute/project/root")?;
let hits = project.retrieve("hybrid search", 8, 60)?;
```
