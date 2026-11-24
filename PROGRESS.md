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
