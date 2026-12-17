# Migration & versioning

## Schema version

`meta/schema_version` stores the data contract version (currently `3`).
Version 2 added generic documents; version 3 added parent-child chunk ids
(`parent_id`) with no re-embedding.
`POST /v1/admin/migrate` with `dry_run: true` reports the version and fields
to backfill; with `dry_run: false` it writes defaults without re-embedding.

## v1 → v2 (documents)

Projects created before generic documents have no `documents`/`files`
collections. On first `documents/upsert` or `scan` the engine writes
`schema_version = 2`, creates the collections and backfills missing
`source_uri`/`metadata` fields on existing documents. Existing agent memory
(`mem_*`) and code graph (`symbols`/`edges`) collections stay untouched.

## Embedding changes

`EmbeddingSpec` persists four attributes: `model_id`, `provider`, `dim`,
`metric`. Opening a project with a different value in **any** of them is
rejected with an explicit re-embed/migration error; vectors are never silently
mixed. To change models:

1. Back up the project directory (`Hako::backup`).
2. Create a new vector field (or reindex into a fresh project directory).
3. Re-embed documents/memory with the new model.
4. Switch clients to the new project.

## Engine query semantics

Adopting the current engine contract does not require a project-data
migration: existing WAL/index/blob directories open unchanged, and the
`ensure_indexes` declarations stay identical. Query results can nevertheless
change, so verify filters when upgrading:

- A document that *lacks* a filtered field fails every value-comparing
  operator, including `ne` and `not-in`. A present `null` is a value.
- Ordering across types uses type weight (`null < bool < number < string <
  array < object`). Therefore `gt: null` matches every present non-null
  value, `gte: null` every present value, `lt: null` nothing, and `lte: null`
  only present nulls. Null `between` bounds follow the same weights.
- `array-contains-all` requires every operand value to be present in the
  document array; an empty operand list never matches. `array-all` takes
  `{"op": "<element-op>", "value": <rhs>}` and requires every element to
  satisfy that predicate; non-array and empty document arrays never match.

The absent-field regression is pinned by
`ne_filter_excludes_absent_field_docs` in `retrieval.rs`. These are behavior
contracts, not a per-release migration checklist.

## Portability

Portable bundle export/import (manifest + embedding spec, with or without
vectors) is not implemented yet; it is tracked in issue #13. Until then, copy
the whole project directory while no writer is active, and keep the same
embedding spec on the destination.
