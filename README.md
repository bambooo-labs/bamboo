# Graph Memory (`ogm`)

[![Coverage](https://img.shields.io/badge/coverage-90.2%25-97ca00)](#coverage)

Graph Memory is a property-graph database and hybrid memory store for AI agents. You query it with openCypher only. It is written entirely in Rust and stores everything in object storage through an unmodified [SlateDB](https://slatedb.io), with [foyer](https://github.com/foyer-rs/foyer) as the cache.

The same binary runs in two places:

* **On a laptop** (macOS or Linux, `file://`): `ogm serve` runs everything in one process and is ready in milliseconds.
* **In the cloud** (S3-compatible storage such as AWS S3, Cloudflare R2, SeaweedFS or RustFS, `s3://`): the gateway, writer, readers and compactor run as separate roles.

To switch between them you edit only the `[storage]` and `[cache.foyer]` sections of the TOML config. No code changes.

> **Status:** Phase 1 is complete (gates 1–6, 285 tests). See [`PROGRESS.md`](PROGRESS.md) for the evidence for each gate and [`SPEC.md`](SPEC.md) for the specification.

---

## Features

* **One atomic write per statement.** A statement's vertex and edge records and all of their indexes commit together in a single SlateDB `WriteBatch`: adjacency, label, property, BM25 and int8 vector entries, plus the idempotency record. There are no separate search or vector files.
* **UUIDv7 everywhere.** Every fact, entity, episode and edge gets its own UUIDv7. Ids carry no type prefixes, come from no central counter and can never change. `SET n.id` is rejected.
* **History is kept, not overwritten.** `memory.invalidate` closes the old fact and links the new one with `(new)-[:SUPERSEDES]->(old)`. Queries with `as_of` still see the old version.
* **Hybrid recall.** `memory.recall` runs BM25 and a SIMD int8 vector scan in parallel and fuses them with reciprocal rank fusion. It then expands 1–2 hops through the graph and ranks by score, recency and confidence. Results include entity context and source provenance and are packed into a token budget.
* **Visibility enforced by the planner.** The caller's scopes (`private`, `team:<id>`, `company`) are checked inside every scan and traversal, so access control never depends on the client's `WHERE` clause.
* **Safe retries.** Writes carry an idempotency key, so a retry is applied at most once, even across writer failover or a gateway crash.
* **Single fenced writer per partition.** Writers hold a lease with `If-None-Match` / `If-Match` conditional puts, and SlateDB's own manifest epoch fences a writer that has been replaced.
* **Stateless readers.** Gateways spread reads across readers with `xxh3` rendezvous hashing, so the same partition keeps hitting the same reader's warm cache, and fail over when a reader dies.

## Repository layout

```text
crates/
  ogm-core      UUIDv7 ObjectId, records, key encoders/decoders for all 13 prefixes, config, errors (no I/O)
  ogm-index     tokenizer, BM25, 772-byte int8 vectors + AVX2/NEON kernels, RRF ranking (no I/O)
  ogm-storage   object stores (file/s3/memory), foyer cache, SlateDB handles, leases, conformance suite
  ogm-cypher    hand-written openCypher lexer, parser and planner with guardrails
  ogm-engine    partition writer, readers, graph transactions, executor, memory.* procedures
  ogm-gateway   HTTP/2 JSON + gRPC gateway, auth, routing, fan-out
  ogm-cli       the `ogm` binary
  ogm-bench     retrieval benchmark harness (LongMemEval); not shipped
proto/ogm/v1/gateway.proto   gRPC service definition
config/                      local-dev.toml (laptop) and cloudflare-r2.toml (cloud)
```

## Quick start (local)

Requires Rust **1.89+**. You don't need `protoc`: the protobuf definitions are compiled with the pure-Rust `protox`.

```bash
cargo build --release
```

```bash
./target/release/ogm serve --config config/local-dev.toml
```

The server prints a readiness line, then listens for HTTP on `127.0.0.1:8080` and gRPC on `127.0.0.1:9090`:

```text
READY role=serve http=127.0.0.1:8080 grpc=127.0.0.1:9090 startup_ms=16
```

Write a fact with its provenance. `default_vec_dims` is 768 in `local-dev.toml`, so pass 768-float embeddings; leave `embedding` out to use keyword-only recall.

```bash
curl -s localhost:8080/v1/cypher -H 'content-type: application/json' -d '{
  "query": "MERGE (e:Entity {name: $svc}) CREATE (f:Fact {text: $text, visibility: \"company\"})-[:ABOUT]->(e), (f)-[:FROM]->(:Episode {source_uri: $src, visibility: \"company\"}) RETURN id(f) AS id",
  "params": {"svc": "checkout-api", "text": "Arun increased checkout-api timeout to 30 seconds after ERR_504", "src": "jira://OPS-482"},
  "idempotency_key": "ops-482-update"
}'
```

Recall it:

```bash
curl -s localhost:8080/v1/cypher -H 'content-type: application/json' -d '{
  "query": "CALL memory.recall($q, null, {hops: 1, token_budget: 2000}) YIELD text, score, entities, sources, via RETURN text, score, entities, sources, via",
  "params": {"q": "why did checkout-api return ERR_504?"}
}'
```

Supersede an older fact while keeping its history:

```cypher
CALL memory.invalidate($old_id, $new_id, '2026-11-19T14:30:00Z') YIELD edge RETURN edge
```

## HTTP API

| Endpoint | Description |
|---|---|
| `POST /v1/cypher` | Runs one statement. Body fields: `query`, `params`, `partition` / `partitions` (`["*"]` = every partition you may access), `idempotency_key` (or an `Idempotency-Key` header), `temporal` (`"all"`, `"current"` or an RFC 3339 time), `as_of`, `min_seq`. |
| `GET /v1/health` | Status, role and partitions. |
| `GET /v1/metrics` | Prometheus text format. |

Send `Authorization: Bearer <token>` with each request. Tokens are configured in `[[gateway.tokens]]` and map to a principal, teams, company scope, admin flag and partition allowlist.

Successful responses look like `{columns, rows, partitions: [{partition, seq}], stats, deduplicated, writes}`. Errors look like `{error: {code, message, retryable}}` and use a matching HTTP status. For example, `SYNTAX` returns 400, `FORBIDDEN` 403, `OUTCOME_UNKNOWN` 503 and `TIMEOUT` 504. Pass the `seq` you received as `min_seq` on a later read to make sure that read sees your write.

The gRPC service `ogm.v1.Ogm` (`ExecuteCypher`, which streams results, and `Health`) offers the same operations. See [`proto/ogm/v1/gateway.proto`](proto/ogm/v1/gateway.proto).

## openCypher support

* **Clauses:** `MATCH`, `OPTIONAL MATCH`, `WHERE`, `WITH`, `RETURN [DISTINCT]`, `ORDER BY`, `SKIP`, `LIMIT`, `UNWIND`, `CREATE`, `MERGE` (with `ON CREATE SET` / `ON MATCH SET`), `SET`, `REMOVE`, `DELETE`, `DETACH DELETE`, `CALL … YIELD`.
* **Patterns:** `(n:Label {k: $v})-[r:A|B*1..3]->(m)` and incoming or undirected variants. Variable-length paths are capped by `max_hops`.
* **Expressions:** boolean logic with Cypher's null semantics, comparisons, `IN`, `STARTS WITH` / `ENDS WITH` / `CONTAINS`, `IS [NOT] NULL`, arithmetic, `CASE`, and the aggregates `count/sum/avg/min/max/collect`, along with common scalar functions.
* **Admin:** `SHOW DATABASES`, `SHOW INDEXES`, `SHOW PROCEDURES`, `CREATE INDEX`, `CREATE FULLTEXT INDEX`, `CREATE VECTOR INDEX`, `DROP INDEX`. Creating or dropping an index requires an admin principal.
* **Procedures:**

| Procedure | Yields |
|---|---|
| `memory.recall(text, vec?, options?)` | `fact, id, text, score, via, entities, sources, tokens, valid_from, valid_to, confidence` |
| `memory.keyword(text, k?, options?)` | `node, id, score` |
| `memory.vector(vec, k?, options?)` | `node, id, score` |
| `memory.invalidate(old_id, new_id, at?)` | `edge, old, new, at` |

  `memory.recall` options: `k`, `k_kw`, `k_vec`, `n_seed`, `hops` (≤ 2), `as_of`, `token_budget`, `max_postings_per_term`, `limit`, `w_rrf`, `w_recency`, `w_confidence`, `half_life_days`.

**Guardrails:**
* `id` cannot be set or removed.
* With `require_params = true`, string and list literals are rejected, so values have to be passed as `$parameters`. This stops prompt-injected text from turning into query structure.
* Every query is subject to `timeout_ms`, `max_rows`, `max_hops` and `max_scanned_keys`.
* Queries are capped at 1 MiB. Expression trees are capped at 256 levels: nesting, `NOT` and unary-minus chains, `.prop` and `[i]` chains, and each link of an operator chain such as `a AND b AND c` all count. A deeper query gets a `SYNTAX` error instead of exhausting the stack.

**Reserved property names:** `visibility`, `owner`, `confidence`, `valid_from` and `valid_to` set record metadata. `embedding` is quantized into the `VEC/` key and is never stored on the vertex itself. `text` is indexed for BM25.

## Running in the cloud

```bash
export AWS_ACCESS_KEY_ID=...
export AWS_SECRET_ACCESS_KEY=...
```

Check the bucket first:

```bash
ogm conformance --config config/cloudflare-r2.toml
```

Then start each role:

```bash
ogm writer    --config config/cloudflare-r2.toml --partition part-01 --listen 0.0.0.0:9092
```

```bash
ogm reader    --config config/cloudflare-r2.toml --listen 0.0.0.0:9091
```

```bash
ogm compactor --config config/cloudflare-r2.toml --partition part-01
```

```bash
ogm gateway   --config config/cloudflare-r2.toml
```

* **Writers** advertise their gRPC endpoint (`gateway.advertise_endpoint`) in `_catalog/leases/<partition>.json`. Gateways read the lease to find the current writer.
* **Readers** are listed in `gateway.reader_endpoints`.
* **The gateway** asserts the caller's identity to the writers and readers it forwards to, and authenticates itself with `gateway.engine_token`. Always set this token in production.
* **`ogm inspect --config … --prefix V/`** prints the decoded SlateDB keys and values of a partition without modifying anything.

## Configuration

| Section | Key settings |
|---|---|
| `[storage]` | `url` (`file:///abs/path`, `s3://bucket/prefix`, `memory://`), `endpoint`, `region`, `path_style`, `conditional_put = "etag"`, `allow_http` |
| `[cache.foyer]` | `memory_capacity_mb`, `nvme_path`, `nvme_capacity_gb` (`0` = RAM only), `admission_policy` (`write_on_eviction` / `write_on_insertion`) |
| `[engine]` | `partitions`, `wal_flush_ms`, `lease_ttl_ms`, `require_params`, `default_vec_dims`, `manifest_poll_ms`, `tx_ttl_secs`, `durability_timeout_ms`, `embedded_compactor`, `[engine.limits]` |
| `[gateway]` | `http_listen`, `grpc_listen`, `allow_anonymous`, `anonymous_principal`, `anonymous_admin`, `[[gateway.tokens]]`, `reader_endpoints`, `advertise_endpoint`, `engine_token` |

See [`config/local-dev.toml`](config/local-dev.toml) and [`config/cloudflare-r2.toml`](config/cloudflare-r2.toml).

> `allow_anonymous` and `anonymous_admin` both default to `true` for single-user local development. Set `allow_anonymous = false` anywhere the server can be reached by others.

## Storage layout

Each partition is one SlateDB database. A key's prefix says what kind of record it holds, and the UUIDv7 says which object it belongs to.

| Prefix | Contents |
|---|---|
| `V/{uuid}`, `E/{uuid}` | Vertex and edge records |
| `AO/{src}/{type}/{dst}/{edge}`, `AI/{dst}/{type}/{src}/{edge}` | Outgoing and incoming adjacency, each with a 17-byte validity header |
| `LB/{label}/{uuid}`, `PI/{index}/{value}/{uuid}` | Label index and property index |
| `FT/{term}/{uuid}`, `FT$/{term}`, `FTS/stats` | BM25 postings, document frequencies and corpus statistics |
| `VEC/{uuid}` | Embedding as `f32` scale + `i8[D]` (772 bytes at D = 768) |
| `TX/{key}`, `SC/{kind}/{name}`, `CAT/meta` | Idempotency records, schema, and format version / writer epoch |

The full table is in [`SPEC.md`](SPEC.md) §3.

## Development

Every test runs offline against in-memory or temp-directory storage. Before each commit, run:

```bash
cargo test --workspace
```

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

```bash
cargo fmt --check
```

```bash
cargo deny check
```

`cargo deny check` enforces the license policy (no GPL or AGPL) and bans C/C++ storage engines. Every `.rs` file starts with `// SPDX-License-Identifier: Elastic-2.0`, and library code may not use `.unwrap()`, `todo!()` or `unimplemented!()`.

Each phase has its own integration tests: `crates/ogm-storage/tests/gate2.rs`, `crates/ogm-engine/tests/gate{3,4,5}.rs`, `crates/ogm-gateway/tests/gate6.rs` and `crates/ogm-cli/tests/cli.rs`.

Beyond the gates:

* `crates/ogm-cypher/tests/robustness.rs`: fuzzing and stack-depth limits for the lexer, parser and planner.
* `crates/ogm-engine/tests/{expressions,queries,helpers}.rs`: Cypher semantics (null handling, NaN, overflow, every operator and function), aggregates and ordering, and the engine helpers.
* `crates/ogm-gateway/tests/units.rs`: the HTTP/gRPC transport layer, tested against a mock service.

### Coverage

Line coverage is **90.2%** (measured with [`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov)):

| Crate | Line coverage |
|---|---|
| `ogm-core` | 95.8% |
| `ogm-index` | 97.6% |
| `ogm-storage` | 88.3% |
| `ogm-cypher` | 92.3% |
| `ogm-engine` | 88.7% |
| `ogm-gateway` | 94.8% |
| `ogm-cli` | 53.5% |
| `ogm-bench` | 95.0% |
| **Total** | **90.2%** |

`ogm-cli` is lower because most of it is `main` and its role loops, which `crates/ogm-cli/tests/cli.rs` runs as a separate process. To reproduce the numbers:

```bash
cargo install cargo-llvm-cov
```

```bash
cargo llvm-cov --workspace --summary-only
```

CI runs the same command on every push and pull request. The coverage job fails if line coverage drops below 89%. When coverage changes, update the badge at the top of this file and the table above.

## Benchmarks

On the [LongMemEval](https://github.com/xiaowu0162/longmemeval) retrieval benchmark (`LongMemEval_S`, one document per session), `memory.keyword` gets **Recall_all@5 0.823 and NDCG@5 0.856**. LongMemEval's reference BM25 gets 0.742 and 0.771. Each 500-question run takes about 20 seconds. Vector and hybrid retrieval have not been measured yet. Methodology, per-question-type results, findings and reproduction steps are in [`bench/longmemeval/README.md`](bench/longmemeval/README.md).

## Phase 1 scope

Phase 1 deliberately leaves out index training (`VI/` clusters), ingestion connectors, consolidation daemons and org hierarchies. Vector search scans `VEC/` directly. Known limitations, such as mTLS and some Cypher constructs, are listed at the end of [`PROGRESS.md`](PROGRESS.md).

## License

[Elastic License 2.0](LICENSE).
