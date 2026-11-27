# Bamboo — Phase 1 Specification

| Attribute | Specification |
|---|---|
| **Version** | `0.2` (Phase 1 — UUIDv7 Canonical Baseline) |
| **Language & License** | 100% Pure Rust (edition 2021), `Elastic-2.0` |
| **Storage Engine** | Unmodified `SlateDB` + `foyer` hybrid cache (`DbCache`) |
| **Tier 1 Storage** | Local macOS (APFS) / Linux (ext4/XFS) via `file://` — foyer L1 RAM on, L2 disk off |
| **Tier 2 Storage** | S3-compatible (`s3://` — Cloudflare R2, AWS S3, SeaweedFS, RustFS) — foyer L1 RAM + L2 NVMe |
| **Object Identifiers** | `UUIDv7`, 36-char lowercase hyphenated; no type prefixes, no central counters |
| **Query Language** | openCypher only (gRPC + HTTP/2 JSON via stateless gateway) |
| **Phase 1 Roles** | SDK/Callers → Stateless Gateway → Partition Writer, Stateless Readers, Compactor/GC |

## 1. Architectural guardrails

1. **UUIDv7 identifies the object; key prefixes identify the record type.** Every
   Fact, Entity, Episode and Edge gets an independently generated UUIDv7, never
   prefixed, mutated or reused, and the same UUID is shared across `V/{uuid}`,
   `VEC/{uuid}`, `LB/{label}/{uuid}` and `FT/{term}/{uuid}`.
2. **Single atomic SlateDB write.** Vertex/edge properties, adjacency (`AO/`,
   `AI/`), label/property indexes (`LB/`, `PI/`), BM25 postings (`FT/`, `FT$/`,
   `FTS/`), quantized vectors (`VEC/`) and the idempotency record (`TX/`) commit
   in one `WriteBatch`. No sidecar search/vector files.
3. **Immutable history via `[:SUPERSEDES]`.** `CALL memory.invalidate(old, new, at)`
   sets `valid_to` on the old fact and writes `(new)-[:SUPERSEDES]->(old)` in the
   same transaction; `FT/` and `VEC/` entries of the old fact are kept for
   historical `as_of` queries.
4. **Tier 1 / Tier 2 parity.** Switching `file://` ↔ `s3://` only changes
   `[storage]` and `[cache.foyer]`.
5. **Phase 1 scope.** No index trainer (`VI/`), ingestion connectors,
   consolidation daemons or org hierarchies. Vector search is a direct SIMD
   `int8` scan over `VEC/`.

## 2. Workspace

Crate DAG: `bamboo-core → bamboo-storage → bamboo-index → bamboo-cypher → bamboo-engine → bamboo-gateway → bamboo-cli`.

`object_store` is always imported through `slatedb::object_store` so the whole
workspace compiles against one `object_store` version.

## 3. Key schema (13 prefixes)

| Prefix | Key | Value | Purpose |
|---|---|---|---|
| `V/` | `V/{uuid}` | `bincode(VertexRecord)` | labels, temporal bounds, visibility, properties (no `embedding`) |
| `E/` | `E/{edge_uuid}` | `bincode(EdgeRecord)` | `src`, `dst`, `rel_type`, temporal bounds, properties |
| `AO/` | `AO/{src}/{type}/{dst}/{edge}` | 17-byte `EdgeHopHeader` | outgoing hop scan |
| `AI/` | `AI/{dst}/{type}/{src}/{edge}` | 17-byte `EdgeHopHeader` | incoming hop scan |
| `LB/` | `LB/{label}/{uuid}` | empty | label scan |
| `PI/` | `PI/{index}/{sortable_val}/{uuid}` | empty | property equality/range |
| `FT/` | `FT/{term}/{uuid}` | `tf: u32, field_len: u32` | BM25 posting |
| `FT$/` | `FT$/{term}` | `doc_freq: u32` | document frequency |
| `FTS/` | `FTS/stats` | `doc_count: u64, total_tokens: u64` | corpus stats (`avgdl`) |
| `VEC/` | `VEC/{uuid}` | `f32` scale + `i8[D]` (772 B at D=768) | quantized embedding |
| `TX/` | `TX/{idempotency_key}` | `bincode(TxOutcomeRecord)` | retry dedup |
| `SC/` | `SC/{kind}/{name}` | `bincode(SchemaEntry)` | index metadata |
| `CAT/` | `CAT/meta` | `bincode(PartitionMeta)` | format version, writer epoch |

* Tokens embedded in keys (`label`, `rel_type`, `index_name`, `term`) must not
  contain `/` or NUL.
* `PI/` values use an order-preserving binary encoding: sign-flipped big-endian
  `i64`, IEEE-754 total-order `f64`, escaped NUL-terminated strings.
* `EdgeHopHeader` = `valid_from_micros: i64` + `has_valid_to: u8` + `valid_to_micros: i64`.

Physical layout (identical on `file://` and `s3://`):

```text
<root_prefix>/
├── _catalog/
│   ├── databases.json
│   └── leases/<partition>.json     # If-None-Match: * / If-Match: <etag>
└── <partition>/                    # managed by unmodified SlateDB
```

## 4. Algorithms

* **Quantization**: `scale = max|v_i| / 127`, `q_i = clamp(round(v_i/scale), -127, 127)`;
  dot product accumulates in `i32` and multiplies by `scale_q · scale_d` once
  (AVX2 / NEON / 32-lane portable kernels). Embeddings are L2-normalized first so
  the dot product approximates cosine similarity.
* **BM25**: `k1 = 1.2`, `b = 0.75`,
  `idf = ln(1 + (N − n_t + 0.5)/(n_t + 0.5))`.
* **RRF**: `rrf(u) = Σ 1/(60 + rank)` (1-based ranks).
* **Final rank**: `0.65·rrf̂ + 0.20·exp(−λ·Δt_days) + 0.15·confidence`, `λ = ln2/30`.
* **Token budget**: cost `⌈bytes/4⌉`, greedy packing (default 2,000).

## 5. Gates

1. Core types, UUIDv7 key codecs, SIMD vector math, BM25, RRF.
2. Storage adapter (`file://`, `s3://`, `memory://`), foyer cache, lease fencing,
   8-check conformance suite.
3. Fenced partition writer, `TX/` dedup, atomic index batching,
   `memory.invalidate`, stateless reader (`min_seq`), compactor.
4. `memory.recall` hybrid procedure.
5. Hand-written openCypher lexer/parser/planner/executor with guardrails.
6. Stateless gateway (HTTP/2 + gRPC), CLI roles, fault-injection suite.

See `PROGRESS.md` for status and exit criteria evidence.

## 6. Implementation deviations from the original blueprint

| Blueprint | Implemented | Reason |
|---|---|---|
| `slatedb = 0.4`, `foyer = 0.14` | `slatedb = 0.18.1`, `foyer = 0.22.6` | 0.4 predates `DbReader`, `WriteHandle::await_durable` and the `FoyerHybridCache` `DbCache`; foyer must match SlateDB's own foyer version. |
| `rust-version = 1.82` | `rust-version = 1.89` | Current SlateDB/object_store need ≥ 1.85; `std::fs::File::lock` (used for local If-Match) needs 1.89. |
| `LocalFileSystem` supports `If-Match` | `LocalConditionalStore` wrapper | object_store's `LocalFileSystem` returns `NotImplemented` for `PutMode::Update`; the wrapper implements it with an OS file lock + ETag compare so lease takeover works on `file://`. |
| protoc-based codegen | `protox` (pure Rust) + `tonic-build` | No system `protoc` dependency. |
