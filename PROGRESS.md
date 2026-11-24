# Engineering Progress

Gate-by-gate log for Phase 1. Every gate is closed only when
`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`
and `cargo fmt --check` are green.

## Workspace scaffolding — ✅

* 7-crate workspace (`ogm-core`, `ogm-storage`, `ogm-index`, `ogm-cypher`,
  `ogm-engine`, `ogm-gateway`, `ogm-cli`), `resolver = "2"`, edition 2021.
* `LICENSE` is the verbatim Elastic License 2.0 text; every `.rs` file starts
  with `// SPDX-License-Identifier: Elastic-2.0`.
* `deny.toml` allows only permissive licenses (copyleft fails by omission) and
  bans C/C++ storage engines (RocksDB, DuckDB, SQLite).
* Dependency pins updated to the current SlateDB line — see SPEC.md §6.

## Gate 1 — Core types, key codecs, SIMD vector math — ✅

**`ogm-core`**
* `id.rs` — `ObjectId` (UUIDv7 only; rejects `fact_`/`entity_`/`episode_`/`edge_`
  prefixes, non-v7 and non-canonical encodings) and the separate
  `IdempotencyKey` newtype.
* `model.rs` — `Value`, `Visibility` (`private` / `team:<id>` / `company`),
  `ScopeSet`, `TemporalFilter`, `VertexRecord`, `EdgeRecord`, 17-byte
  `EdgeHopHeader`, 8-byte `FtPosting`, 4-byte doc-freq, 16-byte `FtsStats`,
  `TxOutcomeRecord`, `SchemaEntry`, `PartitionMeta`.
* `keys.rs` — encoders/decoders for all 13 prefixes, order-preserving
  `SortableValue` (`PI/`), prefix builders, `render_key` for debug dumps.
  Variable-content segments are parsed from fixed-width UUID anchors, never by
  splitting on `/`.
* `config.rs` — TOML `OgmConfig` (`[storage]`, `[cache.foyer]`, `[engine]`,
  `[gateway]`) with validation.

**`ogm-index`**
* `tokenizer.rs` — Unicode lowercase tokenizer keeping inner `_ - .`,
  Lucene English stopwords.
* `bm25.rs` — Okapi BM25 (`k1=1.2`, `b=0.75`), `DocTerms`, `diff()` producing
  posting/doc-freq/corpus-stat deltas, `Bm25Accumulator`.
* `vector.rs` — 772-byte `QuantizedVec`, AVX2 (runtime-detected), NEON
  (aarch64; cross-checked with `cargo clippy --target aarch64-unknown-linux-gnu`)
  and 32-lane portable kernels.
* `fusion.rs` — RRF (`k=60`), recency half-life, weighted final score.

**Exit criteria evidence**
* Round-trip proptest over all 13 prefixes (512 cases) plus ordering proptests
  for `V/`/`VEC/` (UUID order), `PI/` ints, floats and strings, adjacency/label/
  posting prefix grouping, and a decode-never-panics fuzz property.
* 768-dim quantized cosine vs. `f32` cosine over 1,000 vectors: Pearson
  correlation > 0.995 (both a correlated sweep and pure random pairs), max abs
  error < 0.02.
* SIMD kernels proptested equal to the scalar reference.

| Crate | Tests |
|---|---|
| ogm-core | 24 |
| ogm-index | 17 |
| **Total** | **41** |

## Gate 2 — Storage adapter, foyer cache, lease fencing — ✅

**`ogm-storage`**
* `backend.rs` — `memory://` → `InMemory`; `file:///abs` → `LocalFileSystem`
  wrapped in `LocalConditionalStore`; `s3://bucket/prefix` → `AmazonS3` with
  `S3ConditionalPut::ETagMatch`, custom endpoint (R2), region, path-style
  (SeaweedFS/RustFS), `PrefixStore` for the key prefix. All types come from
  `slatedb::object_store`.
* `LocalConditionalStore` — object_store's `LocalFileSystem` returns
  `NotImplemented` for `PutMode::Update`; the wrapper implements If-Match via an
  OS advisory lock (`<root>/.ogm-locks/cas.lock`, cross-process) + ETag compare +
  atomic replace. A test documents that the raw `LocalFileSystem` fails the
  `put-if-match` conformance check.
* `cache.rs` — `nvme_capacity == 0` → memory-only `FoyerCache`;
  otherwise `FoyerHybridCache` (L1 RAM + L2 `FsDevice`, configurable
  `WriteOnEviction` / `WriteOnInsertion`).
* `db.rs` — writer/reader/compactor/GC wrappers over unmodified SlateDB;
  `map_slate_err` surfaces `CloseReason::Fenced` as `OgmError::Fenced`.
* `lease.rs` — `_catalog/leases/{partition}.json`: create via
  `If-None-Match: *`, takeover of expired leases via `If-Match` with
  `epoch + 1`, renew/release, `LeaseKeeper` background renewal with `check()`
  before commits; `_catalog/databases.json` catalog.
* `conformance.rs` — 8 checks: put-if-absent, put-if-match, conflicting-put,
  read-after-write, prefix-list, range-get, multipart-upload (5 MiB + 1 KiB),
  two-writer-fencing; cleans up after itself.

**Exit criteria evidence**
* Conformance passes on `InMemory` and on `LocalFileSystem` (via
  `LocalConditionalStore`).
* `tests/gate2.rs::paused_writer_is_fenced_and_successor_takes_over` — writer A
  stops renewing; B is refused while A's lease is live, then takes over at
  epoch 2; A's lease check reports `Fenced` and its late SlateDB write fails
  with `CloseReason::Fenced`; B and a fresh reader see all of A's durable
  writes and never the zombie write.
* `tests/gate2.rs::wiping_foyer_l2_loses_no_data` — 2,000 × 772-byte values
  read through a hybrid cache (`WriteOnInsertion`) populate the L2 device; the
  NVMe directory is deleted and a fresh cache + reader recovers all 2,000.
* `cargo deny check` green (two *unmaintained*-only advisories — `bincode`,
  pinned by the spec, and `chrono`, transitive via SlateDB — are ignored with
  reasons in `deny.toml`).

| Crate | Tests |
|---|---|
| ogm-core | 24 |
| ogm-index | 17 |
| ogm-storage | 17 |
| **Total** | **58** |
