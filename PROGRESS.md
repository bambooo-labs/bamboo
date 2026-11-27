# Engineering Progress

Gate-by-gate log for Phase 1. Every gate is closed only when
`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`
and `cargo fmt --check` are green.

## Workspace scaffolding — ✅

* 7-crate workspace (`bamboo-core`, `bamboo-storage`, `bamboo-index`, `bamboo-cypher`,
  `bamboo-engine`, `bamboo-gateway`, `bamboo-cli`), `resolver = "2"`, edition 2021.
* `LICENSE` is the verbatim Elastic License 2.0 text; every `.rs` file starts
  with `// SPDX-License-Identifier: Elastic-2.0`.
* `deny.toml` allows only permissive licenses (copyleft fails by omission) and
  bans C/C++ storage engines (RocksDB, DuckDB, SQLite).
* Dependency pins updated to the current SlateDB line — see SPEC.md §6.

## Gate 1 — Core types, key codecs, SIMD vector math — ✅

**`bamboo-core`**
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
* `config.rs` — TOML `BambooConfig` (`[storage]`, `[cache.foyer]`, `[engine]`,
  `[gateway]`) with validation.

**`bamboo-index`**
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
| bamboo-core | 24 |
| bamboo-index | 17 |
| **Total** | **41** |

## Gate 2 — Storage adapter, foyer cache, lease fencing — ✅

**`bamboo-storage`**
* `backend.rs` — `memory://` → `InMemory`; `file:///abs` → `LocalFileSystem`
  wrapped in `LocalConditionalStore`; `s3://bucket/prefix` → `AmazonS3` with
  `S3ConditionalPut::ETagMatch`, custom endpoint (R2), region, path-style
  (SeaweedFS/RustFS), `PrefixStore` for the key prefix. All types come from
  `slatedb::object_store`.
* `LocalConditionalStore` — object_store's `LocalFileSystem` returns
  `NotImplemented` for `PutMode::Update`; the wrapper implements If-Match via an
  OS advisory lock (`<root>/.bamboo-locks/cas.lock`, cross-process) + ETag compare +
  atomic replace. A test documents that the raw `LocalFileSystem` fails the
  `put-if-match` conformance check.
* `cache.rs` — `nvme_capacity == 0` → memory-only `FoyerCache`;
  otherwise `FoyerHybridCache` (L1 RAM + L2 `FsDevice`, configurable
  `WriteOnEviction` / `WriteOnInsertion`).
* `db.rs` — writer/reader/compactor/GC wrappers over unmodified SlateDB;
  `map_slate_err` surfaces `CloseReason::Fenced` as `BambooError::Fenced`.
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
| bamboo-core | 24 |
| bamboo-index | 17 |
| bamboo-storage | 17 |
| **Total** | **58** |

## Gate 3 — Fenced writer, TX dedup, invalidate, reader, compactor — ✅

**`bamboo-engine`**
* `kv.rs` — `KvRead` over `Db`, `DbSnapshot`, `DbReader` (and `Arc<T>`),
  `ScanBudget` / `Budgeted` for `max_scanned_keys`, `MemKv`.
* `graph.rs` — graph reads (`get_vertex`, `hops` with 17-byte headers,
  `label_scan`, `pi_seek`, postings, stats) and `GraphTx`: an ordered overlay
  (reads see own writes) that maintains `V/ E/ AO/ AI/ LB/ PI/ FT/ FT$/ FTS/ VEC/`
  on every create/update/delete by diffing old vs. new records; system
  properties (`id`, `visibility`, `owner`, `confidence`, `valid_from`,
  `valid_to`, `created_at`) map onto record fields; `embedding` is quantized
  into `VEC/{uuid}` and stripped from `V/`; property-index create/drop with
  backfill. Default schema: `entity_name`, `episode_source_uri`, built-in
  fulltext `memory_text` and vector `memory_embedding`.
* `writer.rs` — `PartitionWriter`: acquires the lease (waiting for expiry),
  opens SlateDB (manifest-level fencing), bootstraps `CAT/meta` with the lease
  epoch. `begin(idem)` serialises statements and replays unexpired `TX/`
  outcomes (after a flush so the original is durable); `commit` checks the
  lease, writes data + indexes + `TX/` as one `WriteBatch` with an explicit
  strictly-increasing `seqnum` (so `TX/` stores its own seq), and acks only
  after `await_durable` — timeouts map to `OutcomeUnknown`.
* `reader.rs` — `PartitionReader` over `DbReader` (configurable
  `manifest_poll_interval`), `wait_for_seq(min_seq)` read-your-writes barrier
  driven by the reader's status watch channel.
* `compactor.rs` — standalone compactor + periodic GC role;
  embedded compactor in single-binary mode via `engine.embedded_compactor`.
* `procedures.rs` — `memory.invalidate(old, new, at)`: sets `old.valid_to`,
  closes old's open outgoing edges (both hop headers; lineage `SUPERSEDES` and
  provenance `FROM` excluded), creates `(new)-[:SUPERSEDES]->(old)`; keeps
  `FT/` and `VEC/` of the old fact.

**Exit criteria evidence (`tests/gate3.rs`)**
* `concurrent_writes_with_duplicate_retries` — 32 concurrent statements plus a
  duplicate retry of each (64 tasks): exactly 32 fresh commits, every
  duplicate returns the same fact id and seq, 32 `:Fact` vertices, a shared
  read-modify-write counter ends at 32 (no lost updates), `FTS/stats` doc
  count 32, 32 `TX/` records.
* `restart_and_fresh_reader_reconstruct_identical_state` — on local disk: a
  fresh `DbReader` waits on `min_seq` and dumps byte-identical keys; a
  restarted writer (epoch 2) reconstructs identical state (except `CAT/meta`
  epoch) and still deduplicates old idempotency keys.
* `invalidate_supersedes_and_preserves_history` — superseded fact hidden from
  `Current`, visible `AsOf` before invalidation; postings/VEC preserved;
  `SUPERSEDES` hop headers in both directions; `ABOUT` edge closed in `AO/` and
  `AI/`; unauthorized principal gets `NotFound`; double invalidation rejected.
* `one_statement_writes_every_index_atomically` — nothing visible before
  commit; all 10 index families present after; text updates swap postings and
  doc-freqs; `DELETE` refuses with relationships, `DETACH DELETE` removes
  every key except catalog/schema/zeroed stats.
* `crashed_writer_is_fenced_after_takeover` — after a crash the successor
  takes over at epoch + 1, the zombie's `begin` fails with `Fenced`, and the
  client's retry is deduplicated by the successor.

| Crate | Tests |
|---|---|
| bamboo-core | 24 |
| bamboo-index | 17 |
| bamboo-storage | 17 |
| bamboo-engine | 5 |
| **Total** | **63** |

## Gate 4 — Hybrid recall procedure — ✅

**`bamboo-engine/src/recall.rs`**
* `recall(kv, scope, text, vec?, dims, opts, budget)` over one pinned read
  view (`DbSnapshot` on the writer, `DbReader` on readers):
  1. BM25 (`FT$/` doc-freq, `FT/` postings capped at `max_postings_per_term`,
     `FTS/stats` avgdl) and the SIMD `int8` `VEC/` scan run concurrently
     (`tokio::join!`); each keeps its top-k **visible** candidates — scope and
     temporal filters are applied before ranking so hidden objects never
     influence results.
  2. RRF (`k = 60`) on the shared UUIDv7.
  3. 1..=2 hop expansion over `AO/`/`AI/` from the top `n_seed`, skipping edges
     whose 17-byte hop header fails `as_of`/current; propagated score decays
     ×0.5 per hop.
  4. `0.65·rrf̂ + 0.20·exp(−ln2/30·Δt_days) + 0.15·confidence` over `:Fact`
     candidates (recency relative to `as_of` when given); attaches 1-hop
     `:Entity` names and `[:FROM]->(:Episode)` `source_uri` provenance.
  5. Greedy `token_budget` packing (`⌈bytes/4⌉`, text + sources).
* `keyword()` / `vector()` single-branch procedures; `RecallOptions::from_value`
  parses the Cypher options map (`k_kw`, `k_vec`, `k`, `n_seed`, `hops ≤ 2`,
  `as_of`, `token_budget`, `max_postings_per_term`, `limit`, weights) and
  rejects unknown keys; `ScanBudget` caps keys touched.

**Exit criteria evidence (`tests/gate4.rs`)**, on a corpus mirroring the spec
sample (checkout-api / Arun / ERR_504 / SUPERSEDES) plus 30 distractors and a
private fact of another principal:
* (a) `ERR_504` with a random query vector → the ERR_504 fact ranks first with
  `bm25_rank = 1`; the other principal's private ERR_504 fact never appears.
* (b) "when does the code lock begin" (zero token overlap) + a vector near the
  target → target ranks first, `via = ["vector"]`; without the vector it is not
  found; the private fact sharing the same embedding stays hidden.
* (c) hops = 1 attaches entities `[Arun, checkout-api]` and source
  `jira://OPS-482`; hops = 2 additionally recalls "Arun owns the on-call
  rotation" via `graph` at distance 2.
* (d) superseded fact excluded from current recall; with `as_of` before the
  invalidation it ranks first (with its `slack://` provenance) and the newer
  fact is excluded.
* Token budget respected; a stateless `DbReader` returns the same ranking as
  the writer snapshot; scan budget overrun → `ResourceLimit`.

| Crate | Tests |
|---|---|
| bamboo-core | 24 |
| bamboo-index | 17 |
| bamboo-storage | 17 |
| bamboo-engine | 11 |
| **Total** | **69** |

## Gate 5 — openCypher parser, planner, executor, guardrails — ✅

**`bamboo-cypher`** (no I/O)
* `lexer.rs` — identifiers, backtick names, ints/floats, `'…'`/`"…"` strings
  with escapes, `$params`, comments, positions (line/column) on every token.
* `ast.rs` / `parser.rs` — hand-written recursive descent: `MATCH`,
  `OPTIONAL MATCH`, `WHERE`, `WITH … WHERE`, `RETURN [DISTINCT]`, `ORDER BY`,
  `SKIP`, `LIMIT`, `UNWIND`, `CREATE`, `MERGE` (`ON CREATE SET` / `ON MATCH SET`),
  `SET` (`n.k =`, `n =`, `n +=`, `n:Label`), `REMOVE`, `DELETE`,
  `DETACH DELETE`, `CALL proc(...) [YIELD … [WHERE]]`; patterns with labels,
  property maps, `-[r:A|B*min..max {..}]->`, `<-`, `--`; full expression
  precedence (`OR`/`XOR`/`AND`/`NOT`, comparisons, `IN`, `STARTS WITH`,
  `ENDS WITH`, `CONTAINS`, `IS [NOT] NULL`, arithmetic, `^`, indexing, `CASE`),
  aggregates `count/sum/avg/min/max/collect` (+ `DISTINCT`, `count(*)`); admin
  `SHOW DATABASES|INDEXES|PROCEDURES`, `CREATE [FULLTEXT|VECTOR] INDEX`,
  `DROP INDEX`. Nesting depth and query size are bounded.
* `planner.rs` — `LogicalPlan` of operators (`NodeScan` with
  `VertexById` / `PropertyIndexSeek` / `LabelScan` / `AllNodesScan` seeks,
  `Expand`, `Filter`, `Optional`, `Unwind`, `Project`, `Aggregate`, `Sort`,
  `Skip`, `Limit`, `Select`, write ops, `Call`). Every scan/expand/write/call
  operator carries a non-optional `Guard { scope, temporal }`.
  `WHERE n.id = $x` and `{id: $x}` become id seeks; indexed `label.prop`
  equality becomes a property-index seek. Guardrails: `ImmutableIdentifier`
  for `SET n.id`, `REMOVE n.id`, map writes and `CREATE`/`MERGE` patterns with
  `id`; `LiteralPolicy` (string and list literals) when `require_params`;
  `max_hops` cap on variable-length patterns; variable scoping checks.

**`bamboo-engine`**
* `executor.rs` — pipeline executor over materialised rows; mandatory guard
  checks inside `NodeScan`/`Expand` (scope + temporal, edges filtered on the
  17-byte hop header); relationship uniqueness per `MATCH`; three-valued
  logic; aggregation/grouping; writes through the statement's `GraphTx`
  (later clauses see earlier writes); authorization: create only as yourself
  and at visibilities you may publish, SET/REMOVE/DELETE only by the owner or
  an admin; `memory.recall/keyword/vector/invalidate` callable from Cypher;
  `max_rows` and `max_scanned_keys` (`Budgeted` KV) enforced.
* `engine.rs` — `Engine::execute`: parse → plan with the caller's scope and
  schema → writes on the fenced writer (idempotency key → `TX/` replay;
  `timeout_ms` around execution; one batch per statement) or reads on a
  pinned `DbSnapshot` / stateless `DbReader` (`min_seq`) → JSON rows.
  `classify()` routes read vs. write for the gateway. Admin commands
  (index management requires an admin principal, with backfill).
* Policy change: `ScopeSet::can_modify` is now owner-or-admin;
  `memory.invalidate` uses the broader `can_supersede` (member of the object's
  scope) since supersession is non-destructive.

**Exit criteria evidence**
* `bamboo-cypher` unit tests (15): lexing, positions, clause/pattern/precedence
  parsing, admin commands, guard on every scan/expand in `explain()`,
  index-seek choice, id guardrails, literal policy, hop caps, scoping errors.
* `tests/gate5.rs` (15): TCK-style scenarios (create/match/where/return,
  directions, null logic, aggregation, ordering with nulls, paging, DISTINCT,
  OPTIONAL MATCH, UNWIND/WITH, var-length incl. `*0..1` and `*2`,
  relationship uniqueness, MERGE node/relationship idempotence, SET/REMOVE of
  properties and labels, read-your-own-writes within a statement); visibility:
  a principal without scopes gets zero rows for `WHERE n.id = $id`,
  `{id: $id}` and `id(n) = $id`; team-only and traversal isolation; owner/
  publish checks; `DETACH DELETE` removes `V/ E/ AO/ AI/ LB/ PI/ FT/ FT$/ VEC/`
  in one statement while plain `DELETE` refuses; immutable ids (planner and
  runtime map params); literal policy; `max_rows`, `max_scanned_keys`,
  `max_hops`; procedures from Cypher incl. `as_of`; idempotent Cypher writes;
  admin commands and index backfill/seek/drop; stateless reader engine with
  `min_seq`; failed statements leave no partial writes.

| Crate | Tests |
|---|---|
| bamboo-core | 24 |
| bamboo-index | 17 |
| bamboo-storage | 17 |
| bamboo-cypher | 15 |
| bamboo-engine | 26 |
| **Total** | **99** |

## Gate 6 — Stateless gateway, CLI roles, fault injection — ✅

**`proto/bamboo/v1/gateway.proto`** — `bamboo.v1.Bamboo` with server-streaming
`ExecuteCypher` (columns → JSON row chunks of 256 → summary with per-partition
seqs, dedup flag, stats) and `Health`. Compiled by `protox` (pure Rust) +
`tonic-build`; no system `protoc` needed.

**`bamboo-gateway`**
* `auth.rs` — `[[gateway.tokens]]` bearer tokens → `ScopeSet` + partition
  allowlist, constant-time compare, optional anonymous local-dev principal
  (`allow_anonymous`, `anonymous_admin`). mTLS principals are deferred to
  Phase 2.
* `router.rs` — writes go to the in-process writer (`serve`) or the endpoint
  advertised in the live lease (`_catalog/leases/<p>.json`), re-discovered once
  on `Unavailable`/`Fenced`; reads use `xxh3` rendezvous hashing of
  `(partition, reader)` for cache affinity, fail over through the rendezvous
  order and finally to the writer; `partitions: ["*"]` fans out concurrently
  over authorized partitions and merges (ordered by `score` when present);
  writes must target exactly one partition. Gateway → engine calls carry the
  asserted principal plus the shared `engine_token`; error codes travel in
  `x-bamboo-code` metadata so `BambooError` classes survive the hop.
* `grpc.rs` — one tonic service for both SDK-facing (user tokens) and
  engine-facing (engine token + asserted principal) endpoints.
* `http.rs` — axum `POST /v1/cypher` (JSON body, `Idempotency-Key` header),
  `GET /v1/health`, `GET /v1/metrics` (Prometheus text); HTTP/1.1 and h2c;
  stable error JSON `{code, message, retryable}` with HTTP status mapping.

**`bamboo` CLI** — `serve` (gateway + writers + snapshot reads + embedded
compactor in one process), `gateway`, `writer` (advertises its gRPC endpoint in
the lease), `reader`, `compactor` (standalone compactor + GC loop),
`conformance [--json]`, `inspect --prefix` (decoded keys/values via a read-only
`DbReader`). Prints a machine-readable `READY ...` line; SIGINT/SIGTERM shut
down gracefully (flush, close, release the lease).

**Exit criteria evidence**
* `bamboo-gateway/tests/gate6.rs` (7):
  * `fault_kill_writer_mid_transaction` — writer A (own runtime) commits one
    request, opens a second transaction, then its process is killed; while A's
    lease is live the gateway returns a retryable error; writer B takes over at
    epoch + 1 (A is `Fenced`); the retried committed request is deduplicated
    with identical rows and the lost in-flight request is applied exactly once.
  * `fault_kill_gateway_mid_retry` — a write via gateway 1, gateway 1 is
    killed, the client retries the same key via gateway 2 → deduplicated,
    one fact.
  * `fault_wipe_foyer_cache_directory` — reader with hybrid foyer L2 serves
    a 50-hit recall, the NVMe directory is deleted, a fresh reader returns the
    identical result from object storage.
  * `two_gateway_cross_partition_fan_out` — co-located and stateless gateways
    return the same merged, score-ordered recall across `part-01` and
    `part-02`; partition allowlists restrict `*`; fan-out writes rejected.
  * `disaggregated_roles_with_reader_failover` — lease-based writer discovery,
    `min_seq` reads on the rendezvous-primary reader, transparent failover when
    it is killed, writer fallback when all readers are gone, wrong engine token
    rejected.
  * HTTP end-to-end (auth, idempotency header, errors, health, metrics) and
    gRPC chunked streaming (600 rows → 3 chunks) with error-code mapping.
* `bamboo-cli/tests/cli.rs` (3): the real `bamboo serve` binary on a `file://`
  directory becomes ready and answers a create + hybrid recall (BM25 + vector,
  with `jira://` provenance) in **< 2 s** total (startup itself ≈ 20 ms);
  restart on the same directory keeps data and idempotency; `inspect` decodes
  772-byte-style `VEC/` entries; `conformance` passes 8/8 on local disk; bad
  configs fail cleanly.

| Crate | Tests |
|---|---|
| bamboo-core | 24 |
| bamboo-index | 17 |
| bamboo-storage | 17 |
| bamboo-cypher | 15 |
| bamboo-engine | 26 |
| bamboo-gateway | 13 |
| bamboo-cli | 3 |
| **Total** | **115** |

## Test hardening — ✅

A coverage review found that `bamboo-engine` (~5,400 lines) had no unit tests,
that many advertised operators and functions (`XOR`, `IS NOT NULL`,
`CONTAINS`, `toLower`, `toString`, `toInteger`, `trim`, `round`, …) were never
exercised, and that the parser had no fuzzing. Writing those tests exposed the
bugs below, which are fixed with regression tests.

**Bugs fixed**
* **Stack-overflow crash (DoS)** — `bamboo-cypher` only limited parenthesised
  nesting. A request of ~10 KB of unary minus signs (`RETURN ------…x`), or a
  flat chain such as `RETURN 1+1+…+1`, `a AND b AND …`, `n.a.a.a…` or
  `x[0][0]…`, overflowed the stack (in the parser, or later when the tree was
  planned, evaluated or dropped) and aborted the whole process. `MAX_DEPTH`
  (now 256) bounds the depth of the resulting tree, counting operator-chain
  links, unary chains and postfix chains.
* **Inexact integer/float comparison** — `9007199254740993 =
  9007199254740992.0` was `true` (`i64 as f64` rounding); `=`, `<`, `IN`,
  `ORDER BY`, `min`/`max` now compare exactly.
* **NaN comparisons** returned `null` instead of `false`, so `NOT (x < NaN)`
  was `null`.
* **`DISTINCT` / grouping** kept `2^53` and `2^53` as a float apart, and
  `0.0` / `-0.0` apart, although they compare equal.
* **`toInteger(1e30)`** silently saturated to `i64::MAX`; it is now an
  integer-overflow error like `abs()` and unary minus.
* **`toString(1.0)`** returned `"1"`; `toString(1e300)` returned 301 digits.
* **Lexer** accepted `'\u+041'` as `A` (sign accepted by `from_str_radix`) and
  lexed `1e999` to infinity.
* **Error round-trip over gRPC** — errors forwarded engine → gateway gained a
  second `Display` prefix per hop (`invalid object id: invalid object id: …`),
  syntax errors lost their position and timeouts their duration.
  `BambooError::detail()` now travels with the code and `from_code` rebuilds the
  identical error.
* **Duplicate partitions** (`["p", "p"]`, or the same name in `partition` and
  `partitions`) fanned out twice, returning every row twice, and made a
  single-partition write fail as a "multi-partition" one.
* **HTTP 413** — an oversized body was reported as `400 INVALID_ARGUMENT`; it
  is now `413 RESOURCE_LIMIT`.
* **Config validation** now rejects duplicate partitions, `lease_ttl_ms = 0`,
  `nvme_capacity_mb > 0` without `nvme_path` (only `_gb` was checked), and
  empty or duplicate `[[gateway.tokens]]` (a duplicate token silently
  authenticated as whichever entry came first).
* **`memory.recall` weights** (`w_*`, `half_life_days`) must be finite and
  non-negative; a non-finite weight turned every score into NaN.

**New tests**
* `bamboo-cypher/tests/robustness.rs` — every degenerate chain shape on a
  tokio-worker-sized (2 MiB) stack, the exact depth limit per construct,
  realistic wide queries (200-term filters, 10,000-element `IN` lists),
  lexer edge cases, and proptest fuzzing (arbitrary Unicode and Cypher token
  soup through lexer, parser and planner: never panics, errors are always
  `SYNTAX`, parsing is deterministic).
* `bamboo-engine/tests/expressions.rs` — all 27 `AND`/`OR`/`XOR` truth-table
  combinations, null propagation through every operator, equality/ordering
  across types, NaN and infinities, integer overflow and division by zero,
  indexing, `CASE` (including lazy branches), every scalar function, value
  conversion and JSON shape; property tests check exact int/float comparison
  against a 128-bit reference, that `order_cmp` is a total order, that equal
  values share a grouping key, and that integer arithmetic matches checked
  `i64` arithmetic.
* `bamboo-engine/tests/queries.rs` — aggregates (`count`, `sum` overflow,
  `avg`, `min`/`max` over mixed types, `collect`, `DISTINCT`), grouping,
  `ORDER BY` with nulls and mixed types, `SKIP`/`LIMIT` validation, `UNWIND`
  and `WITH … WHERE` through the real engine.
* `bamboo-engine/tests/helpers.rs` — read/write classification (routing),
  `memory.recall` option parsing and limits, token estimation, recall hit
  rendering, and the system-property guards (`id`, `created_at`, visibility,
  confidence, validity bounds, embeddings).
* `bamboo-gateway/tests/units.rs` — HTTP handler against a recording mock
  service (field plumbing, header/body precedence, malformed bodies, auth
  before dispatch, error bodies for every error, metrics, routing, body cap),
  HTTP and gRPC status for every error, lossless gRPC error round-trip, wire
  helpers, metrics under concurrency, bearer parsing and token scopes.
* Unit tests for `BambooError` (unique codes, retryability, round-trip), config
  (shipped profiles, defaults, every validation branch, unknown fields),
  router partition resolution, gRPC engine-token authentication, and
  `bamboo inspect` decoding (including corrupt entries).

| Crate | Tests |
|---|---|
| bamboo-core | 46 |
| bamboo-index | 17 |
| bamboo-storage | 17 |
| bamboo-cypher | 32 |
| bamboo-engine | 120 |
| bamboo-gateway | 46 |
| bamboo-cli | 7 |
| **Total** | **285** |

## LongMemEval retrieval benchmark — ✅ (keyword); vectors pending

`crates/bamboo-bench` (`bamboo-bench`) and `bench/longmemeval/` run LongMemEval's retrieval
evaluation against bamboo, scored with LongMemEval's own `eval_utils.py` (the
scorer reproduces the reference baseline's metrics exactly). On
`LongMemEval_S`, `memory.keyword` reaches session Recall_all@5 82.3% /
NDCG@5 85.6% (reference BM25: 74.2% / 77.1%), on par with a properly
tokenised BM25. Vector and hybrid runs are wired up and tested with fake
embeddings but await OpenAI credits. Results and findings:
`bench/longmemeval/README.md`.

## Known limitations / Phase 2 candidates

* mTLS client principals (bearer tokens only today).
* Vector recall is an exact SIMD scan of `VEC/` (no `VI/` clustering, by design
  for Phase 1); scans are materialised per call, bounded by `max_scanned_keys`.
* Fulltext indexing covers the `text` property; vector indexing covers
  `embedding` (dimension fixed per deployment via `default_vec_dims`).
* Cypher subset: no `UNION`, named paths, list comprehensions or pattern
  predicates in `WHERE`; aggregates must be top-level projection items.
* `DbReader` reads follow the reader's latest manifest/WAL view rather than an
  explicit pinned checkpoint.
* Cross-partition fan-out (`partitions: ["*"]`) concatenates per-partition
  results and re-sorts only by a `score` column: `ORDER BY`, `LIMIT`/`SKIP`
  and aggregates are applied per partition, not globally.
* `temporal: "current"` admits facts whose `valid_from` is in the future, and
  `valid_to` may be set earlier than `valid_from`.
* No implicit conversions: `'a' + 1` and `1 + [2]` are type errors (use
  `toString()` / list literals); `toInteger('4.2')` returns `null`.
* `-9223372036854775808` (`i64::MIN`) cannot be written as a literal; pass it
  as a parameter.
* `memory.recall`: the recency term (`w_recency` 0.20, 30-day half-life) can
  outweigh relevance because RRF compresses relevance into ranks (LongMemEval
  knowledge-update Recall_all@5 97.2% → 56.9% with `as_of` at question time);
  `as_of` also couples the time-travel filter with the recency reference.
  Candidates: lower default weight / longer half-life, score-aware fusion, a
  separate `recency_at` option.
