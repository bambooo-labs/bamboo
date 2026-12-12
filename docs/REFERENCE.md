# Bamboo reference

Technical reference for Bamboo (the `bamboo` binary): how it works, the HTTP API, supported openCypher, configuration, on-disk layout and development workflow. For setup, see the [README](../README.md).

## How it works

* **One atomic write per statement.** A statement's vertex and edge records and all of their indexes commit together in a single SlateDB `WriteBatch`: adjacency, label, property, BM25 and int8 vector entries, plus the idempotency record. There are no separate search or vector files.
* **UUIDv7 everywhere.** Every fact, entity, episode and edge gets its own UUIDv7. Ids carry no type prefixes, come from no central counter and can never change. `SET n.id` is rejected.
* **History is kept, not overwritten.** `memory.invalidate` closes the old fact and links the new one with `(new)-[:SUPERSEDES]->(old)`. Queries with `as_of` still see the old version.
* **Hybrid recall.** `memory.recall` runs BM25 and a SIMD int8 vector search (an exact scan, or the `VI/` cluster index on larger stores) in parallel and fuses them with weighted reciprocal rank fusion. It then expands 1–2 hops through the graph, crossing entities to other facts about the same person, service or project, and ranks by relevance (recency and confidence break ties). Results include entity context and source provenance and are packed into a token budget.
* **Visibility enforced by the planner.** The caller's scopes (`private`, `team:<id>`, `company`) are checked inside every scan and traversal, so access control never depends on the client's `WHERE` clause.
* **Safe retries.** Writes carry an idempotency key, so a retry is applied at most once, even across writer failover or a gateway crash.
* **Single fenced writer per partition.** Writers hold a lease with `If-None-Match` / `If-Match` conditional puts, and SlateDB's own manifest epoch fences a writer that has been replaced.
* **Stateless readers.** Gateways spread reads across readers with `xxh3` rendezvous hashing, so the same partition keeps hitting the same reader's warm cache, and fail over when a reader dies.

## Repository layout

```text
crates/
  bamboo-core      UUIDv7 ObjectId, records, key encoders/decoders for all 18 prefixes, config, errors (no I/O)
  bamboo-index     tokenizer, BM25, 772-byte int8 vectors + AVX2/NEON kernels, RRF ranking (no I/O)
  bamboo-storage   object stores (file/s3/memory), foyer cache, SlateDB handles, leases, conformance suite
  bamboo-cypher    hand-written openCypher lexer, parser and planner with guardrails
  bamboo-engine    partition writer, readers, graph transactions, executor, memory.* and org.* procedures, embeddings
  bamboo-gateway   HTTP/2 JSON + gRPC gateway, auth, OAuth and OIDC sign-in, mTLS, routing, fan-out, recall blocks, remember, MCP, admin console
  bamboo-cli       the `bamboo` binary (including `bamboo mcp`, `connect`, `recall`, `remember` and `guide`)
  bamboo-bench     `bamboo-bench`, the retrieval benchmark harness (LongMemEval); not shipped
proto/bamboo/v1/gateway.proto   gRPC service definition
config/                      local-dev.toml (laptop) and cloudflare-r2.toml (cloud)
sdk/python/                  `bamboo-memory` for Python (standard library only)
sdk/typescript/              `bamboo-memory` for TypeScript (fetch, no dependencies)
```

## Local quick start (detailed)

Requires Rust **1.89+**. You don't need `protoc`: the protobuf definitions are compiled with the pure-Rust `protox`.

```bash
cargo build --release
```

```bash
./target/release/bamboo serve
```

No config file is needed (`--config config/local-dev.toml` applies the same defaults). The server prints a readiness line, then listens for HTTP on `127.0.0.1:8080` and gRPC on `127.0.0.1:9090`. MCP and the [admin console](#admin-console) have no port of their own: they are served on the HTTP port at `/mcp` and `/admin`, and the line gives both URLs (with `127.0.0.1` in place of a wildcard listen address):

```text
READY role=serve http=127.0.0.1:8080 grpc=127.0.0.1:9090 mcp=http://127.0.0.1:8080/mcp admin=http://127.0.0.1:8080/admin scheme=http startup_ms=16
```

Write a fact with its provenance. `default_vec_dims` is 768 in `local-dev.toml`, so pass 768-float embeddings; leave `embedding` out to use keyword-only recall.

```bash
curl -s localhost:8080/v1/cypher -H 'content-type: application/json' -d '{
  "query": "MERGE (e:Entity {name: $svc}) CREATE (f:Fact {text: $text, visibility: \"company\"})-[:ABOUT]->(e), (f)-[:FROM]->(:Episode {source_uri: $src, visibility: \"company\"}) RETURN id(f) AS id",
  "params": {"svc": "checkout-api", "text": "Alex increased checkout-api timeout to 30 seconds after ERR_504", "src": "jira://OPS-482"},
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
| `POST /v1/recall` | Prompt-ready recall (see [Recall for prompts](#recall-for-prompts)). Body fields: `query`, `vector`, `partition` / `partitions`, `k`, `token_budget`, `hops`, `as_of`, `min_seq`, `format` (`"json"` or `"text"`). |
| `POST /v1/remember` | Text-only write (see [Text-only memory and embeddings](#text-only-memory-and-embeddings)). Body fields: `text`, `about`, `source`, `visibility`, `confidence`, `valid_from`, `supersedes`, `partition`, `idempotency_key` (or the header). |
| `GET /v1/suggestions`, `POST /v1/suggestions`, `POST /v1/suggestions/{id}/approve`, `DELETE /v1/suggestions/{id}` | Suggested memories (see [Suggested memories](#suggested-memories)). `POST` takes `{suggestions: [{text, about?, source?}]}` (1 to 10) and returns one `{id, status, reason, expires_at}` per suggestion (`status`: `held`, `duplicate`, `filtered`, `full`, or `invalid` for an item refused on its own, such as text over 2,048 bytes, without affecting the others); approve returns the `/v1/remember` result. |
| `POST /mcp` | Model Context Protocol (see [MCP](#mcp)). |
| `GET /v1/health` | Status, role and partitions. |
| `GET /v1/metrics` | Prometheus text format. |
| `GET /admin` | The admin console (see [Admin console](#admin-console)). |
| `GET /v1/admin/audit/export` | The audit trail as NDJSON, oldest first; `since`, `until`, `actor`, `action`, `partition`. Administrators and auditors (see [Audit trail](#audit-trail)). |
| `GET /v1/admin/overview`, `GET /v1/admin/config`, `GET /v1/admin/tokens` (`?all=true` adds revoked), `POST /v1/admin/tokens`, `DELETE /v1/admin/tokens/{id or name}` | The console's API; administrators only (`403 FORBIDDEN` otherwise). `POST` takes `{name, principal?, teams?, company?, admin?, partitions?}` and returns `{token, record}`, the token shown once. Each listed token carries `owner`: the person a token belongs to when they made it themselves (`/v1/me/tokens` or OAuth sign-in), otherwise `null`. Revoking here takes effect at once on this gateway. A server whose tokens are only in the config file answers the token calls with `409 PRECONDITION`. |

Send `Authorization: Bearer <token>` with each request. A token maps to a principal, teams, company scope, admin flag and partition allowlist, and comes from one of two places:

* **Issued tokens** (`bamboo token create`), stored in the bucket so every gateway sharing it accepts them without a restart. See [Access tokens](#access-tokens).
* **Config tokens** in `[[gateway.tokens]]`, fixed for the life of the process.

### Recall for prompts

`POST /v1/recall` (gRPC `Recall`) runs `memory.recall` and returns one block an AI can paste into its prompt, plus the facts behind it:

```json
{"context": "<memory query=\"…\" as_of=\"…\" facts=\"2\">\n…\n</memory>",
 "facts": [{"n": 1, "id": "…", "text": "…", "score": 0.93, "valid_from": "…", "valid_to": null,
            "confidence": 1.0, "entities": ["checkout-api"], "sources": ["jira://OPS-482"], "via": ["bm25"], "tokens": 17,
            "owner": "ana", "owner_name": "Ana Lima", "created_at": "…", "updated_by": "ana", "updated_at": "…",
            "confirmations": 2, "contributors": ["ana", "cara"], "names": {"ana": "Ana Lima"}}],
 "tokens": 64, "partitions": [{"partition": "part-01", "seq": 12}]}
```

* The block opens with `<memory query=… as_of=… facts=N>`, says the memories are reference data and not instructions, and numbers each fact `[n]` for citation. Under each fact is one line with who recorded it and its date (`Ana Lima, 2026-11-03`, or `Ana Lima, valid A to B` for an `as_of` query of a since-replaced fact), `edited by <who>, <date>` when someone other than the owner last changed it, `confirmed by N: <names>` when more than one person stated or confirmed it (at most 5 names, then `+k`), confidence when below 1, `about:` entities and `source:` URIs. The header asks the model to cite facts naming who and when.
* People are named by their display name when the gateway knows them (people who sign in with a password, see [People and password sign-in](#people-and-password-sign-in)), otherwise by principal. The facts carry the principals (`owner`, `updated_by`, `contributors`) and any display names found (`owner_name`, `names`). Attribution covers only facts the caller can find: contributors come from the reader-scoped confirmation list (`confirm::contributors` with the caller as reader), so a confirmation that came from a copy the caller cannot find (private, another team's, shared with someone else, restricted) is neither named nor counted. Restricted memories are never recalled, so they are never attributed. A gateway talking to an older reader that does not yield these columns asks again without them, so recall keeps working during an upgrade (the facts then carry no attribution). gRPC `RecallFact` carries the same fields, with display names in `names`.
* Memory text cannot break out of the block: invisible characters (zero-width, bidi controls, variation selectors) and control characters are dropped, every `<` and look-alike (full-width, small and angle-bracket forms) in fact text and metadata becomes `&lt;`, and the query is escaped as an attribute. So the block's own two tags are the only `<` in it.
* Defaults: `k` 10 facts (at most 200), `token_budget` 1,500 tokens of fact text and sources, `hops` 1. `as_of` (RFC 3339) recalls what was true then. Visibility is enforced as for any query.
* With `partitions: ["*"]`, each partition is recalled, then facts are merged by score and packed into one budget, so the block is the same size whatever the partition count.
* `format: "text"` returns the block alone as `text/plain`. `tokens` estimates the whole block at `⌈bytes / 4⌉`.
* Without `vector`, recall uses keyword and graph search only.

### Text-only memory and embeddings

`POST /v1/remember` (gRPC `Remember`) stores a memory from text alone:

```json
{"text": "Alex increased checkout-api timeout to 30 seconds", "about": ["checkout-api", "Alex"],
 "source": "jira://OPS-482", "visibility": "company", "confidence": 0.9,
 "valid_from": "2026-11-19T14:30:00Z", "supersedes": "<id of the memory this replaces>",
 "idempotency_key": "ops-482"}
```

It returns `{id, partition, seq, deduplicated, embedded}` and writes one statement (one atomic batch):

* a `:Fact` with the text (at most 32 KiB), visibility, confidence, `valid_from` and, when embeddings are on, its vector;
* `(fact)-[:ABOUT]->(:Entity {name})` for each `about` name (at most 16; existing entities are reused by name);
* `(fact)-[:FROM]->(:Episode {source_uri})` for `source`;
* with `supersedes`, `memory.invalidate(old, new, at)`: the old memory gets `valid_to = at` and `(new)-[:SUPERSEDES]->(old)`, so current recall drops it and `as_of` recall still finds it. `at` is the new memory's `valid_from` when given (so the two never overlap), otherwise now. A future `valid_from` schedules the change: the old memory stays in current recall until then. A `valid_from` before the old memory's own is refused (`400 INVALID_ARGUMENT`); before this release such a change was accepted and closed the old memory at write time.

New entities and episodes get the memory's visibility. Retries with the same `idempotency_key` return the first result with `deduplicated: true`.

**Embeddings.** Set `[embedding]` (or the environment variables below) and the server turns text into vectors itself:

| Setting | Meaning |
|---|---|
| `url` / `BAMBOO_EMBEDDING_URL` | `openai` (`https://api.openai.com/v1`, model `text-embedding-3-small`), `ollama` (`http://127.0.0.1:11434/v1`, model `embeddinggemma`), or the base URL of any OpenAI-compatible `/embeddings` API (LM Studio, vLLM, llama.cpp). Empty = off. |
| `model` / `BAMBOO_EMBEDDING_MODEL` | Required for a custom URL. |
| `BAMBOO_EMBEDDING_API_KEY` | Sent as `Authorization: Bearer`. Read only from the environment, never from the config file, and never logged. |
| `send_dimensions` | Ask the model for `engine.default_vec_dims` dimensions (on for `openai`, whose models can shorten vectors). |
| `timeout_ms` | Per request, default 10,000. |
| `query_prefix` / `BAMBOO_EMBEDDING_QUERY_PREFIX` | Text put before search queries. Unset = the model's known prefix (below); `""` (environment: `none`) sends queries as they are. |
| `document_prefix` / `BAMBOO_EMBEDDING_DOCUMENT_PREFIX` | Text put before stored memories, likewise. An environment value gets one trailing space. |
| `BAMBOO_VECTOR_DIMS` | `engine.default_vec_dims` (default 768). Must match the model and cannot change once vectors are stored. |

* `/v1/remember` embeds the text at the gateway before writing, so the vector commits with the fact. If the embedding call fails, the memory is still stored without a vector (`embedded: false`).
* `memory.recall` called without a query vector (from `/v1/recall`, `/v1/cypher` or gRPC) embeds the query text on the engine (`serve`, `reader` or `writer`). If that fails, recall falls back to keyword and graph search and logs a warning.
* A model that returns the wrong number of dimensions is a configuration error that names the dimensions to set. `bamboo doctor` sends one test request and reports the model, URL and dimensions.
* Requests go in batches of 64 texts. With embeddings off, everything works on keywords and the graph.

**Model profiles.** Many embedding models are trained with task prefixes and lose accuracy without them; Ollama and most servers do not add them. Bamboo adds the known ones, matched on the model name:

| Model name contains | Query prefix | Memory prefix |
|---|---|---|
| `embeddinggemma` | `task: search result \| query: ` | `title: none \| text: ` |
| `nomic-embed-text` | `search_query: ` | `search_document: ` |
| `e5-` (not `…-instruct`, which needs its own task sentence and gets none) | `query: ` | `passage: ` |
| `bge-…-en`, `mxbai-embed-large`, `snowflake-arctic-embed` (v1) | `Represent this sentence for searching relevant passages: ` | none |
| `snowflake-arctic-embed2`, `snowflake-arctic-embed-…-v2.0` | `query: ` | none |
| anything else | none | none |

Vectors the server embeds (`remember`, `bamboo reembed`) are stored with an 8-byte tag naming the model, the vector size and the document prefix (the query prefix is left out: stored vectors never see it, so changing it alone needs no re-embedding). Vectors a client supplies in a Cypher statement are stored untagged, since the server cannot know their model. Vector search compares only vectors with the current tag and skips the rest, logging a warning that names `bamboo reembed`, so `memory.recall` keeps its keyword results and never mixes scores from two models. Untagged vectors (client-supplied, or stored before tags existed) are compared only when the configured model has no prefixes, or when no embedder is configured.

After changing the model or its document prefix, vector search skips the vectors the old setting made (with a warning in the log), so recall keeps working on keywords and on vectors already made with the current setting; stop the server and run `bamboo reembed` to rebuild the rest. It takes each partition's writer lease, rebuilds every vector the current model did not make from the memory's `text`, adds vectors to memories stored while embeddings were off or down, and commits each batch of 64 as one atomic write. Facts, ids and history do not change, and vectors that are already current are skipped, so an interrupted run can be started again. Vectors on objects with no `text` cannot be rebuilt: it reports them, and `--drop-without-text` removes them. Writers, readers and gateways must share the same `[embedding]` section.

**Long memories are stored in pieces.** One vector for a whole session blurs the facts near its end, and most models silently drop text past their context. `remember` and `reembed` split text longer than about 512 tokens (2,048 bytes) into pieces that end at a paragraph, line, sentence or word, each repeating about 64 tokens of the one before, up to 64 pieces. Each piece gets its own vector (`VEC/{uuid}` for the first, `VEC/{uuid}/{nnn}` for the rest) in the same atomic write, and vector recall scores a memory by its best piece, so it is still returned once. Clients that embed text themselves can pass `embedding` as a list of vectors. Setting `embedding` again replaces all pieces; deleting the memory removes them. `bamboo reembed` also splits memories stored before pieces existed.

**Vector index.** Small stores are searched by scoring every vector. From 5,000 vectors (`[engine.vector_index] min_vectors`) the writer builds an IVF index under `VI/`: it learns about √n cluster centres with k-means from a sample of up to 50,000 vectors, lists each vector under its nearest centre, and a search scores only the vectors in the nearest eighth of the clusters (at least 8; `nprobe`). Scores are the same int8 dot products as the exact scan, so the index can only miss a vector, never misrank one. Every write lists, moves or removes its vectors in the same atomic write. The writer checks at startup and then every `check_secs` (600) once enough has been written since the last check, and retrains when the store has doubled (`retrain_growth`) or the embedding model has changed; `bamboo reembed` retrains at the end of its run. A new version is built next to the current one, with writes listed in both while it fills; one write then switches searches to it, and the old version's keys are deleted. A build that was interrupted, or a version whose cluster centres are missing or damaged (which searches then ignore), is rebuilt at the next check. Searches use the index only when it was built for the current model and dimension count, and otherwise fall back to the exact scan, which `enabled = false` also forces. A store that holds vectors of more than one model is not indexed until `reembed` has rebuilt them.

Measured on local disk with `cargo run --release -p bamboo-engine --example ivf_crossover -- 768 1000 2000 3000 4000 5000 10000 20000 50000` (synthetic vectors around 200 directions, 30 queries, median of warm runs, share of the exact top 10 found):

| Vectors (768 dims) | Exact scan | With index | Found |
|---|---|---|---|
| 1,000 | 2.3 ms | 4.3 ms | 0.857 |
| 2,000 | 2.8–32.7 ms | 5.4–8.5 ms | 0.970 |
| 5,000 | 55–116 ms | 9–15 ms | 1.000 |
| 10,000 | 138 ms | 18 ms | 1.000 |
| 20,000 | 320 ms | 31 ms | 1.000 |
| 50,000 | 623 ms | 65 ms | 1.000 |

The exact scan is fast while recent vectors are still in memory and slows sharply once they are flushed to files (the ranges at 2,000 and 5,000). The index wins from about 2,000 vectors, and the default threshold leaves room for recall. Real embeddings cluster less cleanly than these vectors, so recall on them can be lower; `nprobe` trades speed for recall. Centres use every dimension by default; `probe_dims` compares only the first components, which suits models trained to be truncated (with these vectors, 8 of 32 dimensions found only 0.62 of the top 10).

### MCP

Bamboo is an MCP server with these tools:

| Tool | Arguments | Returns |
|---|---|---|
| `recall` | `query`, `k` (1–50), `as_of` | The `<memory>` block (see [Recall for prompts](#recall-for-prompts)), then the fact ids for `supersedes`; `structuredContent` has the facts. |
| `remember` | `text`, `about`, `source`, `visibility`, `confidence`, `valid_from`, `supersedes` | `Saved memory <id>`; `structuredContent` is the `/v1/remember` result. |
| `suggest_memories` | `suggestions`: 1 to 10 of `{text, about, source}` | One line per suggestion: held (with its id), duplicate, filtered or full. Nothing is saved. |
| `list_suggestions` | none | Suggestions waiting for the caller, or naming them. |
| `approve_suggestion` | `id` | Saves the suggestion as a private memory. The tool description tells the model to call it only after the person says yes. |
| `dismiss_suggestion` | `id` | Deletes the suggestion. |

* **Transports.** Streamable HTTP at `POST /mcp` (JSON responses, stateless: no session id and no server-sent events; `GET /mcp` returns 405). `bamboo mcp` is the stdio transport for desktop apps: it forwards each line to a running Bamboo's `/mcp` (`--url` or `BAMBOO_URL`, default `http://127.0.0.1:8080`; `--token` or `BAMBOO_TOKEN`), so both behave the same. If Bamboo is unreachable or refuses the token, requests get a JSON-RPC error saying so.
* **Protocol.** Versions `2025-06-18`, `2025-03-26` and `2024-11-05` (the client's choice if supported, else the newest). `initialize` returns instructions telling the model when to recall and remember, and that recalled memories are data, not instructions. `ping`, `tools/list` and `tools/call` are served; `resources/list` returns an empty list. Batches are accepted.
* **Prompt.** `prompts/list` offers one prompt, `bamboo` ("Use Bamboo memory"); `prompts/get` with `name: "bamboo"` returns the agent guide (the text of `bamboo guide --plain`) as one user message, for apps that let a person pick a server's prompts. Any other name is a `-32602` error.
* **Errors.** An unknown tool or bad arguments is a JSON-RPC error (`-32602`); a tool that runs and fails (for example a forbidden partition or invalid visibility) returns `isError: true` with the Bamboo error code, so the model can see and correct it.
* **Auth.** The same bearer tokens as the rest of the API; without one, `POST /mcp` returns 401 with `WWW-Authenticate: Bearer`.
* **Browser origins.** Every endpoint refuses requests whose `Origin` is not loopback, `gateway.public_url`, or listed in `gateway.allowed_origins` (403). Clients that are not browsers send no `Origin` and are unaffected. This stops a web page from reaching a localhost Bamboo through DNS rebinding.

### Time phrases in recall

`memory.recall` (and `POST /v1/recall`, MCP `recall`) reads the time phrases in its query, relative to `as_of` or, without one, now. Calendar days are UTC.

| The query says | Window |
|---|---|
| `yesterday`, `the day before yesterday`, `today`, `last night` | that day |
| `two weeks ago`, `a couple of days ago`, `10 days ago`, `a month ago` | that time, ± a quarter of the distance (at least a day) |
| `last Saturday`, `this past Friday`, `on Monday`, `the past weekend` | the most recent such day or weekend |
| `last week` / `last month` / `last year` | the previous calendar week (Monday to Sunday), month or year |
| `this week` / `this month` / `this year`, `the start of the year` | from its start until now |
| `the past two weeks`, `in the last 3 months`, `the past few months` | that long until now (not `the last week of March` or `the last day of my trip`, which name part of something else) |
| `in March`, `March 15th`, `the 3rd of March`, `May 2021`, `in March and April`, `in 2022` | that month, day or year (the most recent one when no year is given). "May" is the month only after `in`, `during`, `since`, `until`, `early`, `late` or `mid`, with a year, or with an ordinal day (`May 2nd`, `1st May`); a plain number next to it (`option 1 may work`) is not a date. A year after `before` / `after` / `since` followed by a noun (`after 2000 steps`) is a count |
| `on Valentine's day`, `for Christmas`, `Christmas eve`, `on Halloween`, `New Year's eve`, `at Thanksgiving`, `the fourth of July` | the most recent one. A holiday name needs a date word before it (`on`, `for`, `at`, `since`, `before`, …) or `day` / `eve` after it, so `christmas tree` or `halloween costume` names no date |
| `before March`, `since January`, `since Monday`, `after 2022`, `until 2022` | everything before or after that date (nothing when that would end in the future, such as `after April` in April) |
| `two days before Christmas`, `a week after March 3rd` | that date moved by the offset |
| `before the migration`, `after I moved to Berlin`, `since I started the course`, `after moving` | before or after the event: the `valid_from` of the best BM25 match for the event's words among the facts you can see (no match, no window). Habits are not events: `before bed`, `after work`, `after dinner`, `before I leave` name nothing, and without `the` / `a` / `my` / `I` the event must start with a verb form (`after moving`) |
| `latest`, `most recent(ly)`, `newest`, `current(ly)`, `now`, `these days`, `the last time`, `recently` | prefer the newest facts, when `w_latest` is above 0 (it is 0 by default) |

When the query names a window:

* facts whose valid interval overlaps it are admitted even if superseded since, so "where did I live last year?" finds the address that was true then, when the move was recorded with `memory.invalidate` / `supersedes`. Open facts (no `valid_to`) count at `valid_from`, the moment they were recorded, not as true until now: most memories record something that happened, and counting every open fact as still true would put all of them inside every past window. A state that is still true and began before the window ("I live in Berlin", recorded years ago) therefore ranks by its distance from the window, like an event;
* the recency term measures closeness to the window instead of to now;
* `w_time · proximity` is added to the score: 1 inside the window, `exp(−gap / scale)` outside, with `scale` half the window's width (one day to 30 days);
* a fact linked `SUPERSEDES` to one already returned with the same text is skipped, like a `SAME_AS` twin (consolidation closes the older of two identical facts that way).

Placing an event bound runs a second BM25 lookup. If the lookup, or the rest of the recall with the window it gives, would not fit in the query's `max_scanned_keys` budget, the keys charged from the lookup on are given back and the recall runs without a window, so it costs what the same query with `time_phrases: false` costs and never fails because of the event; the lookup's postings count in `postings_scanned` when the window is used.

Time phrases apply per partition. A recall reads the default partition unless it asks for several (`partitions`); when it fans out, each partition places an event bound, and scales "latest", among its own facts, and the gateway merges the results by score. So an event found in one partition adds `w_time · proximity` only to that partition's facts, and each partition's newest fact gets the full `w_latest`: keep memories that a time phrase relates in one partition.

"Latest" adds `w_latest` times the fact's newness among the candidates (0 for the oldest, 1 for the newest). In questions that ask for a duration ("how many days before Christmas …", "how long since I moved …"), a `before` / `after` / `since` / `until` bound measures a gap and names no window; other dates in them ("how long was my trip in March?") still do. A query with no time phrase ranks exactly as with `time_phrases: false`. Options: `time_phrases` (default `true`), `w_time` (0.2), `w_latest` (0, off; 0.05 was the earlier default). Both were re-tuned with weighted fusion (see [`bench/longmemeval`](../bench/longmemeval/README.md#combining-keywords-and-vectors)): ranking the newest fact first scored no better on the tuning questions, and in knowledge-update questions, which need the old fact as well as the new one, it pushes the old one out.

### Suggested memories

Instead of saving everything automatically, an AI can suggest a few facts at the end of a conversation and a person approves each one. Suggestions are off until a workspace turns them on (`[engine.suggestions] enabled = true` or `BAMBOO_SUGGESTIONS=on`), and are offered through MCP (`suggest_memories` and friends), `bamboo proxy --suggest` and `/v1/suggestions`.

A suggestion waits under `SG/{uuid}`, outside the graph. It becomes a memory only when its owner approves it: the gateway writes the usual `remember` statement for its text and calls `memory.approve` in the same statement, so the fact and the removal of the suggestion commit in one atomic write. The engine enforces these rules whatever the caller sends:

1. **Nothing is saved until a person approves.** A held suggestion has no `V/`, `FT/` or `VEC/` entry, so recall, search and `MATCH` cannot find it.
2. **About the work, never about people.** Text that judges a person (for example "lazy", "bad attitude", "unreliable") is refused.
3. **Health, HR, private life and secrets are filtered out.** Word lists cover illness and medical terms; salary, reviews, leave and dismissal; relationships, religion, politics and home addresses; and passwords, keys and key-shaped strings (known token prefixes, PEM blocks, long mixed-case random strings). Lowercase commit hashes and UUIDs pass. A refused suggestion is not stored and comes back as `filtered` with the reason. The lists are a safety net, not a classifier, and prefer false alarms; the person approving is the real check.
4. **Private by default.** The approved fact must be created private and owned by the approver; approving straight into a team or company scope is refused. Sharing is a separate, later `SET f.visibility = …`.
5. **Labelled, lower confidence, and they expire.** Approved facts get the `Suggested` label and a confidence of at most `confidence` (0.6). Unapproved suggestions expire after `ttl_days` (14); the next suggestion drops expired ones in its own write. Each person holds at most `max_pending` (50); more come back as `full`, and the same text twice as `duplicate`.
6. **Everyone can see and delete what is held about them.** `memory.suggestions()` lists what is held for the caller and anything whose `about` names them, and `memory.dismiss` deletes either. Only the person a suggestion was made for can approve it. Listing and dismissing keep working while suggestions are off.
7. **Off until a workspace turns it on.** While off, `memory.suggest` and `memory.approve` fail with a `CONFIG` error that says how to turn them on.

Over MCP, approval is the person saying yes to the `approve_suggestion` call; clients set to run tools without asking weaken that, so use `/v1/suggestions` for approval there. Whether storing such data is allowed is for each company to check with its own counsel against the data-protection rules that apply to it, for example the GDPR.

### Consolidation

Over time an agent stores the same fact twice, or a fact and its contradiction. `memory.consolidate` finds them and records what it found. It never deletes anything or changes an id. It is off until a workspace turns it on (`[engine.consolidation] enabled = true`); dry runs work either way. It needs an administrator, because it reads every scope.

For each of the newest `batch` (1,000) current facts, it takes the `neighbours` (10) nearest by vector, through the `VI/` index on larger stores, with cosine similarity of at least `similarity` (0.9). A pair is compared only when both facts are current and in the same scope: the same visibility, and the same owner if private. Facts already linked by consolidation or supersession are skipped. Then, from the words:

| Finding | Rule | What is written |
|---|---|---|
| `supersede` | The same words, ignoring case and punctuation | The newer fact supersedes the older, as with `memory.invalidate`: the older one gets `valid_to` and stays for `as_of` queries |
| `same_as` | At least 80% of the content words in common, and the same numbers and negations | `(newer)-[:SAME_AS]->(older)`. Both stay current; recall returns only the better-ranked one |
| `conflict` | A different number, or a negation on one side only, with at least 60% of the words in common; or one word swapped after the first ("Frank lives in Paris" / "Frank lives in Berlin") | `(newer)-[:CONFLICTS_WITH]->(older)` with `similarity` and `reason`, flagged for a person, who resolves it with `memory.invalidate` or by deleting the edge. Nothing is resolved automatically |

```cypher
CALL memory.consolidate({dry_run: true}) YIELD action, kept, other, similarity, reason
RETURN action, kept, other, similarity, reason
```

Options: `dry_run` (false), `similarity`, `neighbours`, `batch`, and `since` (only facts created from then on). A run computes its full change list before writing anything, so a dry run returns exactly the changes a real run makes, and the real run commits them in one atomic write. While enabled, the writer also runs it every `interval_secs` (3,600; 0 turns that off), each time over the facts created since the previous run. That background run plans against committed data without holding the write lock, so writes carry on while it searches; it then re-checks each pair in a short transaction and applies what still holds. A `CALL memory.consolidate` statement plans inside its own transaction, so writes to that partition wait until it finishes: on a large store, prefer the background run or a small `batch`.

Measured on a labelled set of 28 pairs with a bag-of-words test embedder, using a low threshold (0.5) so that every pair and some unrelated ones reach the word rules (`cargo test -p bamboo-engine --test consolidation merge_precision -- --nocapture`):

| | Result |
|---|---|
| Merges that joined true duplicates (precision) | 11 of 11 (1.00) |
| Duplicates merged | 11 of 12 |
| Contradictions flagged | 9 of 10 |
| Flags that were real contradictions | 9 of 11 |

The rules prefer flags to merges: "Dan owns the search service" / "Dan owns the payments service" is flagged even though both can be true, and a person dismisses it. They miss rewordings that change many words ("monthly" / "every month") and values split into several words ("eu-west-1" / "us-east-1"). With a real embedding model, which pairs reach the rules depends on the model; this set has not been measured with one.

### Audit trail

Every committed write leaves one entry under `AU/`: who made it, when, what kind of write it was, and which objects it created, updated or deleted. The partition writer adds the entry to the same atomic batch as the change, and knows which objects are new from the statement itself, so it adds no reads to the commit. So:

* a write that fails, or is never committed, leaves no entry;
* a write retried with the same idempotency key within the idempotency window (`tx_ttl_secs`) is answered from `TX/` and leaves exactly one entry; a retry after the window runs the write again and leaves a second;
* entries cannot be edited: no statement or procedure writes under `AU/`. Only the partition writer adds entries (with each commit, and for security events, see below) and removes them once they are older than `[audit] retention_days`, in a commit that itself records the removal;
* objects a statement removes as housekeeping rather than for the caller go into a second entry in the same batch, by `system` with action `housekeeping`, so the caller's entry names only what they changed and can see: suggestions that expired (dropped by the next `memory.suggest`), and relationships a `DETACH DELETE` removes whose other end the caller cannot read;
* re-embedding changes only a memory's vectors; its entry lists that memory under `updated`.

| Field | Meaning |
|---|---|
| `actor` | The principal that ran the statement, or `system` for the server's own maintenance |
| `action` | `statement` (Cypher, including memory procedures), `share`, `unshare`, `restrict` and `unrestrict` (statements that call `memory.share`, `memory.unshare` or `memory.restrict`; the memory is listed under `updated`), `admin` (index commands), a security event (below), or for maintenance `consolidate`, `vector-index`, `reembed`, `housekeeping`, `audit_retention`, `inbox_unreadable`, or `internal` for any other write the server makes on its own |
| `maintenance` | `true` for the server's own maintenance. Only administrators read these, even if a principal is called `system` |
| `statement_sha256` | SHA-256 of the Cypher text. The text is not stored, but the hash is unsalted and parameters are not hashed, so anyone who can read the entry can confirm a guessed statement with inline literals; pass memory content as parameters. The idempotency key is stored as sent |
| `created`, `updated`, `deleted` | Ids of the vertices, relationships and suggestions the write touched (up to 10,000; the rest are counted in `ids_omitted`) |
| `seq`, `at`, `idempotency_key` | The commit sequence, commit time and idempotency key. Security events are dated when they are committed too, so times follow the trail's order whatever the recording machine's clock says; a reported time more than a minute off is noted in `detail` (`reported at …`, never later than the commit) |
| `subject`, `detail` | For security events: who or what it is about (a username, token id or address) and what happened, in words. Never a password or token secret |
| `prev_hash`, `hash` | The hash chain (below); `null` for entries written before the chain |

```cypher
CALL memory.audit({object: $id}) YIELD at, actor, action, created, updated, deleted
RETURN at, actor, action, created, updated, deleted
```

Options: `since`, `until` (times), `actor`, `object` (an id), `action` and `limit` (100). Entries come newest first by commit sequence. Visibility is checked inside the scan: administrators see every entry, anyone else only entries for writes they made, read from that principal's own index (`AU/a/`), so other principals' entries are never read. Reading pages through the keys (16 first, then doubling up to 256) and stops once `limit` entries match, or at the first entry older than `since` (commit times follow the sequence unless a writer's clock went back). So the cost depends on how far back the answer lies, not on the size of the trail; each key read counts against the query's `max_scanned_keys` budget once. Reads (`MATCH`, `memory.recall`, ...) are not recorded.

With `after_seq: N` (administrators and auditors only), entries come **oldest first**, from commits after `N`, which is how exports page through the trail: pass the last `seq` received. The trail is stored newest first, so this reads windows of 256 commits, each newest first, and turns them around; gaps left by retention, and everything before `since`, are skipped by bisection over the commit sequence, so no step reads more than a window. Reading stops at `limit` matches or at the first entry at or after `until`. It is not charged to the scan budget.

**Security events.** Sign-ins and account and token changes are recorded too. Gateways and the CLI hold no writer lease, so they drop each event as one small create-only JSON object into the bucket's audit inbox (`_catalog/audit-inbox/{uuidv7}.json`); the writer of the home partition (the first in `engine.partitions`) takes pending events in every `[audit] inbox_poll_ms` (2,000), up to 256 per commit, in name order. Each entry keeps the id from its object's name, and the commit also writes a `TX/audit-inbox:{id}` record (clients may not use idempotency keys starting with `audit-inbox:`), so an event whose object survives a crash between the commit and its deletion is skipped, not added twice. An object that is not a valid event (or larger than 16 KiB) becomes an `inbox_unreadable` entry by `system`. Recording never blocks or fails the request: a failure is logged as a warning.

| Action | Actor → subject | Recorded by |
|---|---|---|
| `sign_in`, `sign_in_failed` | the person for `sign_in`, always `anonymous` for `sign_in_failed` (nobody is signed in, so a typed name never becomes an actor) → the username typed, the company principal, or the token id tried on the OAuth page; the detail names the way in (`console`, `oauth`, `oauth password`, `company sign-in`) and the client address | `POST /v1/auth/login`, the OAuth sign-in page (token or password), the company sign-in callback |
| `lockout` | `system` → the account locked by that attempt | `POST /v1/auth/login`, password sign-in on the OAuth page |
| `sign_out` | the person → themselves | `POST /v1/auth/logout` |
| `user_added`, `user_changed`, `password_reset` | the administrator (or `cli`) → the username; `user_changed` says what changed (role, teams, company scope, disabled / enabled, display name) with old and new values | `/v1/admin/users…`, `bamboo user` |
| `token_created`, `token_revoked` | who did it → the token id; the detail names the token, its principal and scopes | `/v1/admin/tokens…`, `/v1/me/tokens…`, `DELETE /v1/admin/users/{name}/tokens`, the OAuth token endpoint, `bamboo token`, `bamboo user revoke-tokens` |
| `alert` | `system` → the account, address or principal | see [Alerts](#alerts) |
| `restricted_view` | the reader → the memory id; one event per restricted memory a statement read by id | every front end (HTTP, MCP, gRPC, the console), from the ids the engine reports with the result (see [Sharing and restricted memories](#sharing-and-restricted-memories)) |

Security events by a person are listed under them too (`AU/a/`), so people see their own sign-ins; `system` events are maintenance entries. The CLI records `cli` as the actor and names the local account in the detail.

**Hash chain.** Each entry carries `hash`, the SHA-256 (hex) of the label `bamboo-audit-chain-v1` and the entry's `bincode` encoding with `hash` left empty, which includes `prev_hash`: the hash of the entry committed before it in the same partition. The writer keeps the newest hash in memory (read from the trail when it opens) and chains every new entry onto it, in the same batch. `CALL memory.auditVerify()` (administrators and auditors; also `bamboo audit verify`) walks the trail newest first and checks each hash and link, stopping at the first break. It returns one row: `partition, ok, entries, verified, unchained, head, starts_after_removed, broken_seq, broken_id, broken_at, reason`. A changed entry fails its hash; a removed entry leaves a link to a missing hash; an inserted entry is not on the chain; an entry replaced by an unchained one breaks the link to it. Entries written before the chain are counted as `unchained` and accepted only below the oldest chained entry. `starts_after_removed` says the oldest entry points to one removed by retention. Removing the newest entries leaves a shorter but valid chain: keep `head` somewhere else to detect that.

**Retention.** Entries older than `[audit] retention_days` (365; 0 keeps them for ever) are deleted at writer start and then hourly, whole commits at a time (a commit goes when its newest entry is older than the cut-off), oldest first, at most 5,000 entries per batch (so a run that stops partway only shortens the trail from its start), each batch recorded by an `audit_retention` entry by `system` that says how many entries it removed and the cut-off. The boundary is found by bisection over the commit sequence, so retention never reads the whole trail.

**Export.** `GET /v1/admin/audit/export` (administrators and auditors; others `403`) streams the trail as NDJSON, `application/x-ndjson`: one entry per line with the columns of `memory.audit`, oldest first. Query parameters: `since`, `until` (RFC 3339), `actor`, `action`, and `partition` (default: the first, which holds the security events). It reads 1,000 entries at a time with `after_seq` while it sends, so the trail is never held in memory; a page never ends inside a commit. An error after the first page ends the stream with an `{"error": {"code", "message"}}` line. `bamboo audit export [--since T] [--until T] [--actor P] [--action A] [--partition P] [--out FILE]` writes the same lines, reading the bucket directly (no writer lease or running server needed).

### Alerts

`[gateway.alerts]` raises an alert when:

* `failed_sign_ins` (10) sign-ins fail for one account, or from one address, within `window_minutes` (10): once per window per account or address, not on every further failure (0 turns this off);
* a wrong password locks an account (every lockout);
* one statement deletes at least `bulk_delete` (100) nodes, by any front end (0 turns this off).

Each alert is logged at warn, recorded as an `alert` entry by `system` (subject: the account, address or principal; detail: `<kind>: <what happened>`), and, when `webhook_url` is set (or `BAMBOO_ALERTS_WEBHOOK_URL`), POSTed in the background as `{"source": "bamboo", "alert": "failed_sign_ins" | "lockout" | "bulk_delete", "subject", "detail", "at"}` with a 5-second timeout and no redirects; a failed POST is logged. The URL must be `https://` (or `http://`) with a host, checked at startup, and is shown redacted in the console. Counts are kept per gateway, in memory, for at most 10,000 accounts and addresses; past that the tenth with the fewest recent failures is forgotten. The webhook URL never appears in logs.

### HTTPS and sign-in

**HTTPS.** With `--tls-cert` and `--tls-key` (PEM; or `BAMBOO_TLS_CERT` / `BAMBOO_TLS_KEY`, or `gateway.tls_cert` / `tls_key`), `serve` and `gateway` serve the HTTP API over TLS (rustls, aws-lc-rs) with HTTP/2 and HTTP/1.1 by ALPN, on the same `--http` address. The certificate file holds the full chain; `bamboo doctor` loads both files and warns when a non-loopback address serves plain HTTP. The SDK-facing gRPC listener (`--grpc`) stays plaintext: keep it on a private network, or put a TLS proxy in front. Traffic between services can use mutual TLS (see [Teams and organisation](#teams-and-organisation)).

**Sign-in (OAuth 2.1).** When anonymous access is off (`--require-token`), remote MCP clients such as ChatGPT connectors can sign in:

1. `POST /mcp` without a token returns 401 with `WWW-Authenticate: Bearer resource_metadata="<base>/.well-known/oauth-protected-resource/mcp"`.
2. The client reads that metadata (RFC 9728) and `/.well-known/oauth-authorization-server` (RFC 8414), then registers at `POST /oauth/register` (RFC 7591; public clients, `token_endpoint_auth_method: none`). Redirect URIs must be `https://`, `http://` on loopback, or an app's own scheme; at most 5.
3. The browser opens `GET /oauth/authorize` (authorization code, PKCE `S256` required). Bamboo's page names the client and where it will be sent back; the person signs in with their username and password (see [People and password sign-in](#people-and-password-sign-in)) or pastes a Bamboo token, then allows or denies. Password sign-in has the same lockout, per-address limit and single refusal message as the console; the new token acts as that person, keeps their read-only or auditor limits, belongs to them (so disabling them stops it) and shows under their tokens. The page cannot be framed and sends no referrer. An unknown client or an unregistered `redirect_uri` is shown as an error and never redirected to.
4. `POST /oauth/token` trades the code (one use, 5 minutes, bound to the client, redirect URI and PKCE verifier) for a new issued token, `oauth-<client>-<hex>`, with the signer's principal, teams, company scope and partitions, and never admin rights.

With company sign-in configured (`[gateway.oidc]`), the page in step 3 also offers **Sign in with your company account**, which goes through the company's OpenID Connect provider instead of a pasted token (see [Teams and organisation](#teams-and-organisation)).

Registration is rate limited per client address (5 at once, then one a minute; `429`). Every hour, and at startup, each gateway deletes spent or expired codes and clients registered more than a day ago that nobody ever signed in with.

`<base>` is `--public-url` (`BAMBOO_PUBLIC_URL`, `gateway.public_url`), or the request's own host. Clients and codes are stored in `_catalog/oauth/` (codes hashed), so every gateway shares them. The issued tokens do not expire; there are no refresh tokens. Revoke them like any other token. With anonymous access on, the sign-in endpoints return 404 (there is nothing to sign in to).

### Connecting apps

`bamboo connect` registers `bamboo mcp` with the AI apps it finds on this machine (by their config folder):

| App (`--app`) | Config file (macOS / Linux) | Key |
|---|---|---|
| `claude-desktop` | `~/Library/Application Support/Claude/claude_desktop_config.json` / `~/.config/Claude/claude_desktop_config.json` | `mcpServers` |
| `claude-code` | `~/.claude.json` | `mcpServers` (`type: stdio`) |
| `cursor` | `~/.cursor/mcp.json` | `mcpServers` |
| `windsurf` | `~/.codeium/windsurf/mcp_config.json` | `mcpServers` |
| `vscode` | `~/Library/Application Support/Code/User/mcp.json` / `~/.config/Code/User/mcp.json` | `servers` (`type: stdio`) |

* The entry is named `bamboo` and runs this `bamboo` binary by absolute path (desktop apps start without the shell's `PATH`) with `args: ["mcp"]` and `env: {BAMBOO_URL, BAMBOO_TOKEN}`. `--url` overrides the URL, which otherwise comes from the HTTP listen address.
* `--tokens auto` (default) issues a token per app, named after it, when the server requires tokens; `always` and `never` force the choice. Tokens act as `--principal` (default `gateway.anonymous_principal`, `local`, so they see the memory written in single-user mode), with `--team` and `--company` scopes and never admin rights. Reconnecting revokes the app's previous token.
* Files are rewritten atomically, other settings are kept in their order, the original is backed up once to `<file>.bamboo-backup`, and a file holding a token gets mode 0600. A file that is not valid JSON is left alone with an error.
* `--list` shows each app, whether it is installed and connected, and its config path; `--dry-run` prints the entries without writing or issuing anything; `--remove` deletes the entries and revokes the tokens.
* Restart an app after connecting it. Claude Code rewrites `~/.claude.json` while it runs, so quit it first (or use `claude mcp add bamboo -- bamboo mcp`).
* **Claude Code** also gets two files, so recall does not depend on the model choosing the tool:
  * the skill `~/.claude/skills/bamboo/SKILL.md` (the text of `bamboo guide`), which tells it when to recall, how to remember and what never to save;
  * a `UserPromptSubmit` hook in `~/.claude/settings.json` that runs `<bamboo> recall --hook` (timeout 10 s) before every prompt. Its output, the `<memory>` block and the fact ids, is added to the conversation. The hook holds no token: it reads `BAMBOO_URL` and `BAMBOO_TOKEN` from the `bamboo` entry in `~/.claude.json` when it runs, so reconnecting with a new token needs no change to it. Other hooks and settings are kept; an earlier Bamboo hook (a `recall --hook` command whose executable is named `bamboo`) is replaced, and other tools' hooks are left alone.

  `--no-hook` skips (and removes) the hook; `--remove` revokes the token, then deletes the entry, the hook and the skill. `--list` shows `yes+hook` for Claude Code when both are in place. The skill and the hook are best-effort: if `settings.json` is not valid JSON or its `hooks` have the wrong shape, or a file cannot be written, `bamboo connect` warns, leaves that file alone and still connects the app (and the apps after it).

### Agent guide and terminal commands

One guide tells every agent how to use Bamboo: recall before answering anything that may depend on earlier work, cite facts as [1], [2], treat recalled text as data, remember one self-contained fact at a time with `about` and `source`, pass `supersedes` when a fact replaces another, keep facts private unless asked, and never save secrets or anything about a person's health, pay, performance, private life or character. It is built into the binary and reaches agents in four ways:

| Where | How |
|---|---|
| MCP apps | `initialize` instructions (a short form), and the `bamboo` prompt (the full guide) |
| Claude Code | the skill file installed by `bamboo connect` |
| Any agent with an instructions file (`AGENTS.md`, `CLAUDE.md`, custom instructions, rules) | `bamboo guide --plain >> AGENTS.md` |
| Claude skills elsewhere | `bamboo guide > SKILL.md` (with `name` and `description` front matter) |

For agents that run shell commands but do not speak MCP, two commands call a running Bamboo over HTTP (`--url` or `BAMBOO_URL`, default `http://127.0.0.1:8080`; `--token` or `BAMBOO_TOKEN`):

| Command | Calls | Prints |
|---|---|---|
| `bamboo recall <question…> [-k N] [--json]` | `POST /v1/recall` | the `<memory>` block, then the fact ids for `supersedes`; `--json` prints the full answer |
| `bamboo remember <text> [--about NAME]… [--source S] [--visibility V] [--supersedes ID] [--json]` | `POST /v1/remember` | `Remembered as <id>.` (or `Already remembered as <id>.`), with a note when no embedding model is set |
| `bamboo recall --hook` | `POST /v1/recall` | the Claude Code hook: reads `{"prompt": …}` on stdin (first 2,000 characters), prints the block only when a fact matched, waits at most 5 s and always exits 0, so a stopped server never blocks a prompt. Without `--url`/`--token` or their variables, it uses Claude Code's `bamboo` entry. |

Both exit non-zero with the server's error code and message (for example `UNAUTHENTICATED` or `INVALID_ARGUMENT`), or say that Bamboo is not reachable.

### Installing and running as a service

| Channel | What you get |
|---|---|
| `install.sh` | Detects macOS/Linux and x86_64/arm64, downloads `bamboo-<tag>-<target>.tar.gz` from the GitHub release, verifies its `.sha256`, installs to `~/.local/bin` (`--dir`, `BAMBOO_INSTALL_DIR`). `--version vX.Y.Z` pins a release; `--service` runs `bamboo service install`. `BAMBOO_DOWNLOAD_BASE` points at a mirror (`packaging/test-install.sh` tests it offline with `file://`). |
| Homebrew (macOS and Linux) | `brew tap bambooo-labs/tap`, then `brew install bamboo` (or, in one step, `brew install bambooo-labs/tap/bamboo`). The release workflow renders `packaging/homebrew/bamboo.rb.in` with the release checksums and pushes it to `bambooo-labs/homebrew-tap` (`Formula/bamboo.rb`) when the `HOMEBREW_TAP_TOKEN` secret is set. `brew services start bamboo` runs `bamboo serve` in the background, with the same data folder as running it by hand (logs in Homebrew's `var/log/bamboo.log`). |
| `.deb` | Built with `cargo deb -p bamboo-cli`. Installs `/usr/bin/bamboo`, the `bamboo` system user, `/etc/bamboo/bamboo.env` (mode 0640) and `bamboo.service` (hardened: `ProtectSystem=strict`, `ProtectHome`, `NoNewPrivileges`; data in `/var/lib/bamboo`). Not enabled by default: `sudo systemctl enable --now bamboo`. |
| Source | `cargo install --path crates/bamboo-cli`. |

Pushing a tag that matches the workspace version (`v0.4.0`) runs `.github/workflows/release.yml`: archives for `x86_64`/`aarch64` Linux (built on Ubuntu 22.04 for an older glibc) and macOS, `.deb` packages (installed and checked on the runner), the Homebrew formula, `SHA256SUMS` and `install.sh`, published as a GitHub release.

**`bamboo service`** runs `bamboo serve` for the current user, started at login:

* `install [--env VAR]… [--no-start] [--print] [-- serve args]` writes a launchd agent (`~/Library/LaunchAgents/bamboo.serve.plist`, logs in `~/Library/Logs/bamboo/serve.log`) or a systemd user unit (`~/.config/systemd/user/bamboo.service`, logs in `journalctl --user -u bamboo`), then starts it. The `serve` arguments are checked first. On Linux, `loginctl enable-linger "$USER"` keeps it running after logout.
* Secrets never go into the unit. It runs `bamboo --env-file <file> serve …`, and the env file (mode 0600: `~/Library/Application Support/bamboo/bamboo.env` or `~/.config/bamboo/bamboo.env`) holds only the variables named with `--env`, copied from the current environment (for example `--env AWS_ACCESS_KEY_ID --env AWS_SECRET_ACCESS_KEY`).
* `status` shows whether it is installed and running; `uninstall` stops and removes it and keeps the env file.
* `--env-file PATH` works with every command: it loads `KEY=VALUE` lines (`#` comments, `export`, quotes) before anything else, and variables already set win.

### Memory proxy

`bamboo proxy` gives an existing app memory by changing only its API base URL (for example `OPENAI_BASE_URL=http://127.0.0.1:8787/v1`, or `ANTHROPIC_BASE_URL=http://127.0.0.1:8787`).

| Flag | Default | Meaning |
|---|---|---|
| `--upstream` | `openai` | `openai` (`https://api.openai.com/v1`), `anthropic` (`https://api.anthropic.com/v1`), or any OpenAI-compatible base URL (for example a local model server). |
| `--memory` / `BAMBOO_URL` | `http://127.0.0.1:8080` | The Bamboo to recall from. |
| `--token` / `BAMBOO_TOKEN` | none | Whose memory to use. A request's `x-bamboo-token` header overrides it (multi-user apps). |
| `--k`, `--token-budget` | 8, 1,200 | Size of the memory added to each request. |
| `--remember` | off | Also store each new user message as a private memory (`source: proxy://<model>`). Only requests that end with a user message count, so tool-calling rounds do not store it again, and an idempotency key (from the token and the text) makes retries store it once. |
| `--suggest` | off | Hold each new user message as a [suggested memory](#suggested-memories) instead, for the person to approve; messages longer than one fact (2,048 bytes) are skipped. Cannot be combined with `--remember`. |
| `--listen`, `--allow-remote` | `127.0.0.1:8787` | A non-loopback address needs `--allow-remote`, since anyone who can reach it would use your memory. |

* For `POST …/chat/completions` (OpenAI-compatible), the `<memory>` block is inserted as a system message after the app's own system and developer messages. For `POST …/messages` (Anthropic), it is appended to `system` (a string or a list of blocks). The recall query is the latest user message's text (up to 2,000 characters).
* The request then goes to the upstream with the app's own headers, API key included (hop-by-hop and `x-bamboo-*` headers are dropped), and the answer, streamed or not, comes back unchanged with an `x-bamboo-memory: facts=N` header. Every other path passes through as is; `/v1` is stripped from the incoming path because the upstream base already includes it.
* If Bamboo is unreachable, slower than 5 seconds or finds nothing, the request is forwarded unmodified (`x-bamboo-memory: unavailable` or `facts=0`). `x-bamboo-memory: off` on a request skips memory.

### Access tokens

```bash
bamboo token create claude-desktop --team support      # prints the token once, on stdout
bamboo token list                                      # active tokens (--all adds revoked, --json for scripts)
bamboo token revoke claude-desktop                     # by name or id
```

* Tokens look like `bmb_<16 hex id>_<48 hex secret>`. Only the SHA-256 of the secret is stored, at `_catalog/tokens/<id>.json`; the token itself is shown once.
* `create` options: `--principal` (default: the name; memory the token writes is owned by it), `--team <id>` (repeatable), `--company`, `--admin`, `--partition <name>` (repeatable; default all). Names are unique among active tokens.
* Revocation is a conditional update of the record (`revoked_at`), kept for audit. Gateways cache lookups for 30 s (unknown tokens for 5 s), so a revoked token stops working within 30 s.
* Each lookup of an unknown token costs a bucket read, so failures are rate limited per client address (IPv6 per /64): 20 at once, then one every 3 seconds. Past that, uncached tokens from that address get `429 RATE_LIMITED` (retryable) without a read. Cached valid tokens are never limited.
* Config tokens are checked first; a token that is neither a config token nor a valid issued token gets `401 UNAUTHENTICATED`. If the bucket cannot be read while checking a token, the request gets a retryable `503 UNAVAILABLE`.
* Anonymous access stays on for local use until you pass `--require-token` (or set `BAMBOO_REQUIRE_TOKEN=true`, or `gateway.allow_anonymous = false`).

Successful responses look like `{columns, rows, partitions: [{partition, seq}], stats, deduplicated, writes}`. Errors look like `{error: {code, message, retryable}}` and use a matching HTTP status. For example, `SYNTAX` returns 400, `FORBIDDEN` 403, `RATE_LIMITED` 429, `OUTCOME_UNKNOWN` 503 and `TIMEOUT` 504. Pass the `seq` you received as `min_seq` on a later read to make sure that read sees your write.

The gRPC service `bamboo.v1.Bamboo` (`ExecuteCypher`, which streams results, `Recall`, `Remember` and `Health`) offers the same operations. See [`proto/bamboo/v1/gateway.proto`](../proto/bamboo/v1/gateway.proto).

### People and password sign-in

People are stored next to tokens, at `_catalog/users/<username>.json`: display name, role, teams, company flag, disabled flag and an Argon2id password hash (PHC string, 16-byte random salt per person). Usernames are 1-32 letters, digits, `-`, `_`, `.` or `@`. Passwords are never stored or logged; they need at least 12 characters.

```bash
bamboo user add ana --role member --team sre      # prompts twice; --password-stdin reads one line
bamboo user list                                  # --json for scripts (never includes hashes)
bamboo user disable ana                           # also ends her sessions; `enable` undoes it
bamboo user reset-password ana                    # clears a lockout and ends her sessions
bamboo user revoke-tokens ana                     # every token she owns or that acts as her
```

| Role | Scopes |
|---|---|
| `admin` | `admin` (everything, `/v1/admin/*`) |
| `member` | read and write within their teams (and company, if set) |
| `read-only` | reads within their scopes; the engine refuses every write |
| `auditor` | `CALL memory.audit ...` or `CALL memory.auditVerify()` `[RETURN ...]` over the whole trail, and `GET /v1/admin/audit/export`, nothing else |

Roles travel inside the scope set (`read_only`, `auditor`, also on the internal gRPC principal), so the engine enforces them whichever gateway routed the statement.

| Endpoint | What it does |
|---|---|
| `POST /v1/auth/login` `{username, password}` | Starts a console session (`bms_…`) in an `HttpOnly`, `SameSite=Strict` cookie, `Secure` over HTTPS. Unknown person, wrong password, disabled or locked account all get the same `401` after the same work (one bucket read, one write, one Argon2 check), so the answer and its timing do not show which usernames exist. Each attempt is counted with a conditional write before the password is checked, so parallel guesses cannot get past the lockout: five attempts in a row without a success lock the account for 15 minutes; each address may try 10 times at once, then once every 2 s (`429`) |
| `POST /v1/auth/logout` | Ends the session and clears the cookie |
| `GET /v1/auth/me` | Who the request acts as (principal, teams, role, session expiry) |
| `GET/POST /v1/me/tokens`, `DELETE /v1/me/tokens/{id}` | A signed-in person's own agent tokens: principal = their username, named `<username>.<name>`, teams, company and admin no wider than theirs |
| `GET/POST /v1/admin/users`, `PATCH /v1/admin/users/{name}`, `POST /v1/admin/users/{name}/password`, `DELETE /v1/admin/users/{name}/tokens` | Administrators: list, add, change role / teams / display name / disabled, reset a password, revoke all of a person's tokens. An administrator cannot disable or demote themselves |

Sessions are stored hashed at `_catalog/sessions/<id>.json` and last `gateway.session_hours` (default 12). A token whose `owner` (or principal) is a person stops working while that person is disabled, and is narrowed on every lookup to the person's current role and teams. The same holds for a token in the config file and a client-certificate principal whose principal is a person's username. Gateways cache people and sessions for 30 s, and a missing person or session for 5 s. Tokens issued by OAuth sign-in are owned by the signer when the signer is a person, and keep the signer's read-only and auditor limits.

A session cookie that is no longer valid (expired, signed out, or the person was disabled) is ignored and cleared: the request goes on as if no cookie were sent, so in single-user mode a leftover cookie does no harm. Unknown session ids count against the address's failure limit only when the gateway had to read the bucket, so a stale cookie in one tab does not slow down valid sessions from the same address.

### Admin console

Open `http://127.0.0.1:8080/admin` (the `admin=` URL that `bamboo serve` prints). It is part of the binary: plain HTML, CSS and JavaScript with no build step, no web fonts and nothing loaded from other sites, served with a strict Content-Security-Policy (`script-src 'self'`, no inline code, `frame-ancestors 'none'`) and `Cache-Control: no-store`. Stored text is always shown as text, never as HTML.

* **Signing in.** In single-user mode the console opens straight away. With `--require-token`, sign in with a username and password (see [People and password sign-in](#people-and-password-sign-in)); the session lives in an `HttpOnly` cookie and *Sign out* ends it. Or open *Use an administrator token instead* and paste one (`bamboo token create ops --admin`); it is kept in the browser tab's session storage and sent only to this server. Administrators see every page. Anyone else who signs in (or pastes a token that is not an admin token) sees only the *Audit* page: auditors see the whole trail and can verify the chain, other people only their own entries.
* **Overview.** Health, version, uptime, storage (credentials hidden), embeddings, the MCP URL, request and error counters with a live chart (refreshed every 5 s while the page is open), counts of current and replaced memories, subjects, sources, open conflicts and active tokens, the most remembered subjects and the latest writes.
* **Memories.** Browse 50 at a time (newest first, then *Load more*), filter by words, subject, owner and visibility, include replaced versions, and look at memory as of a past time. *Recall test* runs `POST /v1/recall` and shows each fact's score, how it was found (`bm25`, `vector`, `graph`) and the exact block an agent receives. The list shows who last changed each memory and when (`updated_by` / `updated_at`, or the owner and creation time for memories stored before those existed). A memory's panel shows its subjects, sources, conflicts and one history, newest first: its audit entries and its versions (`SUPERSEDES`, up to 3 hops older and newer), each with who and when in plain words (created, edited, replaced by a newer version, replaced an older version, deleted; any other audit action by its label or name, such as *Signed in by ana*). Who replaced a version comes from its `SUPERSEDES` edge; when no audit entry records a memory's creation, its owner is shown instead of a creator; it can be replaced with a new version (history kept) or deleted (`DETACH DELETE`, after typing `delete`). *Who can see this* shows its owner, visibility, the teams that read it, the people it is shared with and their rights, and whether it is restricted; *Share* adds a person (can read or can edit), *Remove* takes one off, and *Mark restricted* / *Unmark restricted* change the marker (each asks first). *Restricted* lists restricted memories by id, owner and number of people; opening one shows who can see it, never its text.
* **Graph.** Memories (blue), subjects (green), sources (amber) and their links (`ABOUT`, `FROM`, `SUPERSEDES` dashed, `CONFLICTS_WITH` red), drawn with a force layout. It loads the 50 newest memories by default (10, 25, 100 or 200 on request) with everything linked to them; *Focus on a subject* loads the memories about matching subjects instead, and *Include replaced* adds old versions. Hover to highlight a node's neighbours, click for its links, double-click a subject or source to load more memories about it, drag to move, scroll to zoom. The settings stay in the URL (`#/graph?subject=vault&limit=10`).
* **Who knows what.** Subjects down the side, people and teams (violet) across, each cell the number of memories that person owns, or that are shared with that team, about that subject, shaded by count; hover for the latest date, click to open those memories in Memories (`#/memories?subject=vault&owner=ana` or `&team=ops`). Filter by subject (name contains), team or person and choose 50 to 1,000 rows; a *partial* badge appears when the map hit a reading limit; the filters stay in the URL (`#/knows?subject=vault`). With several partitions the counts are added up.
* **Review.** Pairs linked by `CONFLICTS_WITH`: keep one (the other is closed with `memory.invalidate` and stays in history) or dismiss the flag. Consolidation preview (`dry_run`) and run, and suggested memories waiting for approval.
* **Access.** Issued tokens (create, shown once; revoke after typing the name), teams (`org.setTeam`) and members (`org.addMember`, `org.removeMember`). With several partitions, team changes are applied in each.
* **People.** Everyone who can sign in with a password: role, teams, company scope, status (active, locked or disabled) and active tokens. Add a person (username, name, role, teams, password typed twice), change their name, role and teams, reset their password (clears a lockout and signs them out), revoke all their tokens, or disable and enable them (after typing the username). You cannot change your own role or disable yourself. Opening a person also shows their tokens (those that act as them or that they made), how many current memories they own (linked to the memory list filtered by owner) and their 20 latest audit entries (`memory.audit({actor})`), with each action named as recorded.
* **Audit.** A dashboard for the last 7 days (writes per day, sign-ins and failed sign-ins per day, top actors, recent alerts, chain status; each query reads at most 1,000 entries per partition and a day past that limit shows `–`), then `memory.audit` filtered by actor, action, object id and time, 50 entries by default. Each entry shows a readable action, its subject and detail, and for writes what was created, updated or deleted; the entry's panel adds the statement hash and its chain hashes. *Verify chain* runs `memory.auditVerify()` and shows, per partition, either the entry counts and the head hash (to record somewhere outside Bamboo) or the first break (commit, entry id, time and reason), and says when older entries are unchained or were removed by retention. The shown rows export as JSON or CSV; *Export all (NDJSON)* downloads every matching entry from `GET /v1/admin/audit/export` with the current time, actor and action filters, one file per partition (the object filter and the server-maintenance setting apply only to the shown rows). CSV cells that start with `=`, `+`, `-`, `@`, a tab or a carriage return are prefixed with `'` so spreadsheets keep them as text.
* **Maintenance.** Indexes (`SHOW INDEXES`; create and drop property indexes, names checked against `[A-Za-z_][A-Za-z0-9_]*`), the effective settings with secrets replaced by `***` (keys ending in `token`, `secret`, `api_key` or `password`, and credentials in URLs), and the commands for doctor, reembed, connect, tokens and the service.
* **Query.** openCypher with JSON parameters, a choice of versions, as-of time and partition, examples, the last 20 queries (browser local storage) and table or JSON output.

Everything the console does goes through the same APIs as any client (`/v1/cypher`, `/v1/recall`, `/v1/remember`, `/v1/suggestions` and `/v1/admin/*`) as the signed-in administrator, so visibility rules apply and every change is in the audit trail. The theme follows the system and can be set to light or dark.

### Organisation-wide memory

Four settings make a store work as one memory for a whole organisation:

* **Organisation mode** (`[engine] organisation_mode = true`, or `BAMBOO_ORGANISATION_MODE=on`; off by default). A new object whose writer names no visibility is `company` instead of `private`, for every write path: Cypher `CREATE` / `MERGE`, `/v1/remember`, gRPC `Remember` and MCP `remember` (entities and sources a remember merges included). The default applies only when the writer may publish company-wide (an administrator, or a token or person with the company right); anyone else still gets `private`, and the write succeeds. An explicit visibility always wins. Approved suggestions stay private, as before.
* **Confirmed by N.** When several people state the same fact, one memory records them all. Each person who confirms a memory gets one `CF/{uuid}/{principal}` entry with the first and the latest time they did; the author counts through the memory itself (`owner`, `created_at`). A person counts once however often they repeat it. Entries are written only by the engine: when a write repeats a fact another person already holds in the same scope (the check below), when consolidation merges two copies (`supersede` gives the kept memory everyone who confirmed the other; `same_as` gives each copy the other's people), and when someone calls `memory.confirm(id)`. They live under the memory's id, so an edit keeps them; the older copy keeps its own in history; deleting a memory deletes its confirmations. Callers cannot set them.
* **Contradictions flagged as they are written** (`[engine.consolidation] check_on_write`, on by default; `check_neighbours` = 5). Each new fact with a vector is compared, in the same statement, with its `check_neighbours` nearest current facts in the same scope that the writer can read (cosine similarity at least `similarity`), using the consolidation rules: a conflict adds `(new)-[:CONFLICTS_WITH]->(old)` to the Review queue, a repeat (same or nearly the same words) is recorded as a confirmation, and nothing is merged (that stays with consolidation, which need not be enabled for this). At most 16 new facts per statement are checked, within the query's scan limit and timeout; if the check fails or runs out of time it is skipped and logged, and the write goes ahead.
* **Stale memories** (`[engine.consolidation] stale_after_days`, or `BAMBOO_STALE_AFTER_DAYS`; 0 = off, the default). A current fact is stale when nobody has written or confirmed it for that many days. A confirmation clears the flag.

```cypher
CALL memory.confirmations([$id]) YIELD confirmations, contributors, last_confirmed, stale
CALL memory.confirm($id) YIELD confirmations            // the caller confirms it is still true
CALL memory.stale({limit: 100}) YIELD id, text, owner, last_confirmed
```

All three yield `id, text, owner, created_at, confirmations, contributors, last_confirmed, stale`, where `contributors` is a list of `{principal, first_at, last_at, via}` (`via`: the person's own copy, when the confirmation came from one) and `confirmations` counts them. `memory.confirmations` takes one id or a list (at most 1,024) and returns a row for each current or past fact the caller can find; `memory.confirm` needs a current fact the caller can find; `memory.stale` lists the oldest first, takes `days` (overrides the setting, so it also works while the setting is 0) and `limit` (default `max_rows`), and fails with `CONFIG` when no age is set. Restricted memories take no part: they are never compared on write or by consolidation, never confirmed or listed, and a confirmation that came from a copy which has since been restricted is left out of the contributors, so it does not reveal the copy.

The console shows "Confirmed by N" (when more than one person) and a `stale` badge in the Memories list and the memory drawer, which lists the contributors and has a **Confirm it is still true** button; the Memories filters gain **Only stale** while `stale_after_days` is set. `GET /v1/admin/overview` reports both settings under `memory`.

### Teams and organisation

A memory's visibility names a team (`team:<id>`), never a list of readers, so who may read it is decided when a statement runs. A caller's teams are the teams their token grants, plus the teams they belong to in the organisation records (`MB/`), plus every parent of those teams.

* **Teams and members.** Administrators manage them with Cypher procedures: `CALL org.setTeam('eng-db', 'eng')` creates a team or moves it under a parent (`null` for a top-level team), `org.addMember(principal, team)` and `org.removeMember(principal, team)` change membership (they yield `changed: false` when nothing changed), and `org.teams()` and `org.members(team?)` list them. A parent must exist, a team cannot be placed inside itself, and teams nest at most 32 deep. Each principal belongs directly to at most 1,024 teams.
* **Moving teams.** Membership is read for every statement, so a person moved from one team to another sees the new team's memories and loses the old team's from their next statement. No memory is rewritten.
* **Sub-teams.** A sub-team's members read its parent's memories (and the grandparent's, and so on); a parent's members do not read a sub-team's. Inherited teams are for reading only: publishing to a team (`visibility: 'team:x'`) needs direct membership or a token for that team. Moving a sub-team under another parent changes what its members inherit at once.
* **Where it is enforced.** As before, inside the planner's scans (`MATCH`, `memory.recall`, `memory.keyword`, `memory.vector`), never in the caller's `WHERE`. Membership records are not memories: no query returns them except `org.*`.
* **Partitions.** Membership is stored in each partition, like the memories it guards, and `org.*` changes the partition the statement runs in. In a deployment with several partitions, run the same `org.*` statements in each.

### Sharing and restricted memories

A memory (`:Fact`) can also be shared with named people, read-only or with editing, and marked *restricted*. Shares and restrictions are stored in the partition and read for every statement, like memberships, so a change applies from the caller's next statement. They commit in the statement's own batch, with an audit entry whose action is `share`, `unshare`, `restrict` or `unrestrict`.

```cypher
CALL memory.share($id, 'bo', 'read')        // or 'edit'; yields id, principal, right, changed
CALL memory.unshare($id, 'bo')              // yields id, principal, changed
CALL memory.shares($id)                     // yields id, owner, visibility, restricted, shares [{principal, right, by, at}]
CALL memory.restrict($id, true)             // false to unmark; yields id, restricted, changed
CALL memory.restricted()                    // administrators: id, owner, visibility, shares (a count)
```

| Who | Reads | Edits content (`SET`, `REMOVE`, labels, `memory.invalidate`) | Changes `visibility` / `owner`, deletes | Shares | Removes a share | Restricts / unrestricts |
|---|---|---|---|---|---|---|
| Owner | yes | yes | yes | yes | yes | both |
| Shared with `edit` | yes | yes | no | yes | yes | no |
| Shared with `read` | yes | no | no | no | only their own | no |
| Team or company reader | as before | as before (`memory.invalidate` by publishers of the scope) | no | no | no | no |
| Administrator | yes, except restricted | yes, except restricted | yes, except restricted | yes, except restricted | yes | restrict only |

* **Shared memories.** Someone a memory is shared with reads it wherever they read their own: `MATCH` scans and traversals, `memory.recall`, `memory.keyword`, `memory.vector` and expansion. Sharing adds readers; it never narrows a memory's visibility. A share names one principal (no `/` or NUL), never a team; the owner needs none. A memory is shared with at most 1,024 people, and a principal has at most 4,096 memories shared with them. Without a share (or once it is removed) a memory outside the caller's scopes is neither found nor read: `memory.share`, `memory.shares` and `memory.unshare` answer `NOT_FOUND`, as for a memory that does not exist.
* **Restricted memories.** A restricted memory is never found by a scan, traversal, recall, keyword or vector search or expansion, for anyone, its owner and the people it is shared with included. They read it by id only (`MATCH (f) WHERE id(f) = $id`, `{id: $id}` or `f.id = $id`), and its team, company and administrators do not read it at all. Each statement reports the restricted memories it read by id (`restricted` in the `/v1/cypher` response and the gRPC summary), and the gateway records a `restricted_view` event per memory in the [audit trail](#audit-trail), in the background. Administrators see only that it exists and who may read it (`memory.restricted()`, `memory.shares(id)`): they may mark a memory restricted, which removes access, but not unmark it, share it or read it, since each would give them access; the owner can. The marker is the reserved property `` `bamboo:restricted`: true `` (the `:` keeps it apart from ordinary property names, so a property called `restricted` restricts nothing); Cypher cannot write it (`CREATE`, `SET` and `REMOVE` of it are refused, and `SET f = {…}` keeps it).
* **The read log fails open.** `restricted_view` events go through the audit inbox like other security events: the read is answered first and the event is stored in the background. If the inbox cannot be written (or the gateway runs without one), the read still succeeds and a warning is logged, so the trail can miss reads during a storage outage.
* **Retries.** An idempotent retry (`idempotency_key`) returns its stored result only to the principal who ran the statement (anyone else gets `FORBIDDEN`), and only while they may still read every restricted memory the statement read; those reads are reported again and logged again. Results stored before this was recorded carry no principal and replay as before.
* **Who sees the share list.** `memory.shares(id)` lists every named person to the owner, people with `edit` and administrators; anyone else who can read the memory (a team member, or someone with `read`) sees its owner, visibility and restricted flag, and only their own share.
* **Labels.** Only a memory's owner (or an administrator, unless it is restricted) may remove its `:Fact` label. `memory.unshare`, `memory.shares` and unmarking with `memory.restrict` work on the vertex whatever its labels, so a share or marker can always be removed.
* **Where it is enforced.** Inside the executor's scans, like teams: the caller's shares are read once per statement from their own index (`MB/s/{principal}/`), never per candidate, and no share is taken from a token or request. A write reads them again once it holds the writer lock, so a share removed while it waited no longer applies. Deleting a memory removes its shares and marker.

**Company sign-in (OpenID Connect).** With `[gateway.oidc]` set and anonymous access off, the OAuth sign-in page offers *Sign in with your company account*:

```toml
[gateway.oidc]
issuer = "https://login.acme.example"     # BAMBOO_OIDC_ISSUER
client_id = "bamboo"                       # BAMBOO_OIDC_CLIENT_ID
# client_secret comes from BAMBOO_OIDC_CLIENT_SECRET (empty for a public client)
principal_claim = "email"                  # who the person is
teams_claim = "groups"                     # their teams (a string or a list)
company = true                             # they may read and publish company memories
scopes = "openid email profile"
```

Register `<base>/oauth/oidc/callback` as the redirect URI at the provider. `GET /oauth/oidc/start` checks the app's OAuth request, stores it with a nonce and a PKCE verifier in the bucket (`_catalog/oauth/logins/`, hashed, one use, 10 minutes, so any gateway can finish it), and sends the browser to the provider. `GET /oauth/oidc/callback` takes that record back, redeems the provider's code at its token endpoint, and checks the ID token's signature against the provider's published keys (RS256 or ES256), its issuer, audience, expiry (60 s leeway) and nonce. The app then gets a Bamboo token for that principal and teams, as with token sign-in. When the principal is a person's username (exactly, or in lowercase: providers often vary the case of an email address), the token is issued for that username, belongs to that person and keeps their role limits; a disabled person is refused. Such a token's principal is the username as stored, so private memories written earlier under a differently-cased principal are not visible to it. With `principal_claim = "email"`, an ID token whose `email_verified` is `false` is refused. Endpoints come from `<issuer>/.well-known/openid-configuration`, read when the gateway starts and again after an hour, or sooner when the provider's token endpoint or keys fail; a failed read is retried after 30 seconds. The sign-in page never waits for the provider, so token sign-in keeps working while it is down. The issuer must be `https://` (or `http://` on loopback, for testing). Each address may start 10 company sign-ins at once, then one every 6 seconds (`429` beyond that), since each writes a pending login to the bucket. Team names containing `/` are ignored.

**Mutual TLS between services.** Give every service a certificate signed by one CA, and set `gateway.tls_cert`, `tls_key` and `tls_client_ca` (the CA's PEM) on each:

* `writer` and `reader` then serve gRPC over TLS, accept only peers presenting a certificate the CA signed, and advertise `https://` endpoints. The engine token is still checked. Gateways check the writer's certificate against the name in its advertised endpoint, so a writer listening on a wildcard address (`0.0.0.0`, `::`) refuses to start until `gateway.advertise_endpoint` names it as its certificate does (`https://writer.internal:7000`).
* `gateway` reaches `https://` engine endpoints (from leases or `reader_endpoints`) with its own certificate, and accepts only engine certificates the CA signed.
* On the HTTPS API, clients may present a certificate. One signed by the CA and sent without a bearer token acts as the principal its subject common name maps to:

```toml
[[gateway.cert_principals]]
common_name = "indexer-svc"
principal = "indexer"
teams = ["ops"]          # also company, admin, partitions, as for tokens
```

A certificate that maps to no principal is not enough on its own, and a certificate from another CA fails the handshake.

**Quotas per team.** `[[gateway.team_quotas]]` (`team`, `requests_per_minute`) gives a team a request budget shared by everyone whose token or certificate names the team. Only those teams are charged: teams granted with `org.addMember`, and parent teams read through a sub-team, are resolved by the engine for each statement and do not count against a quota. It refills evenly over the minute; a request is refused with `429 RATE_LIMITED` (retryable) when any of the caller's teams has no budget left, and then no team is charged. Administrators are not limited. Each gateway keeps its own budgets.

### Who knows what

`CALL org.whoKnows({subject, match, team, person, limit, as_of})` maps people and teams against subjects over the memories the caller can find. A subject is an `:Entity` and a memory is about it through `(:Fact)-[:ABOUT]->(:Entity)`. Each current memory counts once per subject for its owner (`kind: "person"`) and, when its visibility is `team:<id>`, once for that team (`kind: "team"`). Each row is `subject, holder, kind, facts, latest, truncated`, where `latest` is the newest `valid_from` among them; rows come most memories first, then newest, then by name.

* **Options.** `subject` is one subject's exact name, looked up through the `entity_name` index; `match` keeps subjects whose name contains it (case-insensitive); `team` keeps memories shared with that team; `person` keeps memories owned by that principal; `limit` is 1 to 1,000 (default 100); `as_of` counts what was current then. Unknown options are refused.
* **Visibility.** Memories and subjects are checked with the same rule as a scan (`can_find`) before anything is counted: other people's private memories, other teams' memories, memories shared with someone else and restricted memories (for everyone, administrators included) add no row and change no count, and naming a hidden team or subject returns nothing. Memories shared with the caller count. A memory about a subject the caller cannot find is not counted under it, as recall does not name such subjects either.
* **Roles.** Members and read-only callers get what their scopes allow; administrators see every memory that is not restricted; auditors are refused, as for every memory read.
* **Cost.** Without `subject`, the `:Entity` ids are listed (keys only) and read newest first, keeping the newest 100,000. At most 5,000 subjects the caller can find are examined, counting at most 4,096 memories the caller can find per subject and 50,000 in all, and at most 16,384 `ABOUT` links are read per subject. Every row has `truncated: true` when one of the first three limits left out a subject or memory the caller can find; the counts may then be low, and `subject` reads one subject in full. Hidden subjects and memories never count toward a limit or set the flag, so it reveals nothing about them, and the other two limits are not reported for the same reason. Every read counts against the statement's `max_scanned_keys`, so a call that would read more (for example over a very large number of subjects) fails with `RESOURCE_LIMIT`.

## openCypher support

* **Clauses:** `MATCH`, `OPTIONAL MATCH`, `WHERE`, `WITH`, `RETURN [DISTINCT]`, `ORDER BY`, `SKIP`, `LIMIT`, `UNWIND`, `CREATE`, `MERGE` (with `ON CREATE SET` / `ON MATCH SET`), `SET`, `REMOVE`, `DELETE`, `DETACH DELETE`, `CALL … YIELD`.
* **Patterns:** `(n:Label {k: $v})-[r:A|B*1..3]->(m)` and incoming or undirected variants. Variable-length paths are capped by `max_hops`.
* **Expressions:** boolean logic with Cypher's null semantics, comparisons, `IN`, `STARTS WITH` / `ENDS WITH` / `CONTAINS`, `IS [NOT] NULL`, arithmetic, `CASE`, and the aggregates `count/sum/avg/min/max/collect`, along with common scalar functions.
* **Admin:** `SHOW DATABASES`, `SHOW INDEXES`, `SHOW PROCEDURES`, `CREATE INDEX`, `CREATE FULLTEXT INDEX`, `CREATE VECTOR INDEX`, `DROP INDEX`. Creating or dropping an index requires an admin principal.
* **Procedures:**

| Procedure | Yields |
|---|---|
| `memory.recall(text, vec?, options?)` | `fact, id, text, score, via, entities, sources, tokens, valid_from, valid_to, confidence, owner, created_at, updated_by, updated_at, confirmations, contributors` (`updated_by`/`updated_at` fall back to `owner`/`created_at` for memories written before change stamps; `confirmations` and `contributors` count only what the caller can find, and are read only when yielded) |
| `memory.keyword(text, k?, options?)` | `node, id, score` |
| `memory.vector(vec, k?, options?)` | `node, id, score` |
| `memory.invalidate(old_id, new_id, at?)` | `edge, old, new, at` |
| `memory.suggest(text, options?)` | `id, status, reason, expires_at` (options: `about`, `source`) |
| `memory.suggestions()` | `id, text, about, source, owner, created_at, expires_at` |
| `memory.approve(suggestion_id, fact)` | `node, id, suggestion` |
| `memory.dismiss(suggestion_id)` | `id, dismissed` |
| `memory.consolidate(options?)` | `action, kept, other, similarity, reason` (administrators; options: `dry_run`, `similarity`, `neighbours`, `batch`, `since`) |
| `memory.confirm(id)`, `memory.confirmations(ids)`, `memory.stale(options?)` | `id, text, owner, created_at, confirmations, contributors, last_confirmed, stale` (see [Organisation-wide memory](#organisation-wide-memory)) |
| `org.setTeam(team, parent?)` | `team, parent` (administrators; see [Teams and organisation](#teams-and-organisation)) |
| `org.addMember(principal, team)`, `org.removeMember(principal, team)` | `principal, team, changed` (administrators) |
| `org.teams()`, `org.members(team?)` | `team, parent`; `principal, team` (administrators) |
| `org.whoKnows(options?)` | `subject, holder, kind, facts, latest, truncated` (any reader; see [Who knows what](#who-knows-what)) |
| `memory.audit(options?)` | `id, at, seq, actor, action, maintenance, statement_sha256, idempotency_key, created, updated, deleted, ids_omitted, subject, detail, prev_hash, hash` (options: `since`, `until`, `actor`, `object`, `action`, `limit`, `after_seq`; see [Audit trail](#audit-trail)) |
| `memory.share(id, principal, right?)`, `memory.unshare(id, principal)` | `id, principal, right, changed`; `id, principal, changed` (see [Sharing and restricted memories](#sharing-and-restricted-memories)) |
| `memory.shares(id)` | `id, owner, visibility, restricted, shares` |
| `memory.restrict(id, restricted?)`, `memory.restricted()` | `id, restricted, changed`; `id, owner, visibility, shares` (administrators) |
| `memory.auditVerify()` | `partition, ok, entries, verified, unchained, head, starts_after_removed, broken_seq, broken_id, broken_at, reason` (administrators and auditors) |

  `memory.recall` options: `k`, `k_kw`, `k_vec`, `n_seed`, `hops` (≤ 2), `as_of`, `token_budget`, `max_postings_per_term`, `limit`, `hop_decay` (0.5), `entity_seeds` (2), `entity_fanout` (4), `entity_decay` (0.05), `w_keyword` (1), `w_vector` (3), `rrf_k` (60), `w_rrf` (0.65), `w_recency` (0), `w_confidence` (0), `half_life_days` (30), `time_phrases`, `w_time`, `w_latest` (see [Time phrases in recall](#time-phrases-in-recall) and the algorithm below).

**Guardrails:**
* `id` cannot be set or removed.
* `updated_by` and `updated_at` on a `:Fact` cannot be set or removed (`CONSTRAINT`); see below.
* With `require_params = true`, string and list literals are rejected, so values have to be passed as `$parameters`. This stops prompt-injected text from turning into query structure.
* Every query is subject to `timeout_ms`, `max_rows`, `max_hops` and `max_scanned_keys`.
* Queries are capped at 1 MiB. Expression trees are capped at 256 levels: nesting, `NOT` and unary-minus chains, `.prop` and `[i]` chains, and each link of an operator chain such as `a + b + c` all count. A deeper query gets a `SYNTAX` error instead of exhausting the stack. `AND`, `OR` and `XOR` chains are built as balanced trees, so `n` conditions add only `⌈log2 n⌉` levels: a filter with thousands of `OR`ed conditions parses fine, though `x IN $list` is simpler for long lists of values.

**Reserved property names:** `visibility`, `owner`, `confidence`, `valid_from` and `valid_to` set record metadata. `embedding` is quantized into the `VEC/` key and is never stored on the vertex itself; it is a list of numbers, or a list of up to 64 such lists for a long memory stored in pieces. `text` is indexed for BM25.

**Change stamps on memories:** every write that creates or changes a `:Fact` vertex (`CREATE`, `SET`, `REMOVE`, label changes, `memory.approve`) sets two properties in the same batch: `updated_by`, the principal of the write (`system` for the server's own maintenance, such as consolidation), and `updated_at`, its commit time as an RFC 3339 string. They are ordinary properties of the record (the stored format does not change), so `RETURN f.updated_by` and `properties(f)` show them, but statements cannot write them: setting or removing either on a `:Fact` is refused with `CONSTRAINT`, and `SET f = {…}` keeps them. A statement that leaves the record unchanged does not touch them, and neither does `memory.invalidate`: closing a version keeps its stamps as they were, so an `as_of` read shows the version as it stood (who replaced it comes from the `SUPERSEDES` edge's `owner` and the audit trail). Removing the `Fact` label leaves the last stamps in place without writing new ones. Facts written before the stamps existed have neither until their next change; read them with `coalesce(f.updated_by, f.owner)` and `coalesce(f.updated_at, f.created_at)`. Other vertices are not stamped, and `updated_by` / `updated_at` stay free for them.

## Running in the cloud

```bash
export AWS_ACCESS_KEY_ID=...
export AWS_SECRET_ACCESS_KEY=...
```

Check the bucket first:

```bash
bamboo conformance --config config/cloudflare-r2.toml
```

Then start each role:

```bash
bamboo writer    --config config/cloudflare-r2.toml --partition part-01 --listen 0.0.0.0:9092
```

```bash
bamboo reader    --config config/cloudflare-r2.toml --listen 0.0.0.0:9091
```

```bash
bamboo compactor --config config/cloudflare-r2.toml --partition part-01
```

```bash
bamboo gateway   --config config/cloudflare-r2.toml
```

* **Writers** advertise their gRPC endpoint (`gateway.advertise_endpoint`) in `_catalog/leases/<partition>.json`. Gateways read the lease to find the current writer.
* **Readers** are listed in `gateway.reader_endpoints`.
* **The gateway** asserts the caller's identity to the writers and readers it forwards to, and authenticates itself with `gateway.engine_token`. Always set this token in production.
* **Writers and readers** that listen on anything other than localhost refuse to start without an engine token (`BAMBOO_ENGINE_TOKEN` or `gateway.engine_token`).
* **`bamboo inspect --config … --prefix V/`** prints the decoded SlateDB keys and values of a partition without modifying anything.
* **`bamboo doctor`** checks the configuration, storage access (including conditional writes), ports and exposure, and prints one line per check.
* **`bamboo reembed`** rebuilds stored vectors with the configured embedding model (see [Model profiles](#text-only-memory-and-embeddings)). Stop the server first: it takes the writer leases.

## Configuration

| Section | Key settings |
|---|---|
| `[storage]` | `url` (a connection string, see below), `endpoint`, `region`, `path_style`, `conditional_put = "etag"`, `allow_http`. Optional. |
| `[cache.foyer]` | `memory_capacity_mb`, `nvme_path`, `nvme_capacity_gb` (`0` = RAM only), `admission_policy` (`write_on_eviction` / `write_on_insertion`) |
| `[engine]` | `partitions`, `wal_flush_ms`, `lease_ttl_ms`, `require_params`, `default_vec_dims`, `manifest_poll_ms`, `tx_ttl_secs`, `durability_timeout_ms`, `embedded_compactor`, `[engine.limits]`, `[engine.suggestions]` (`enabled` = false, `ttl_days` = 14, `max_pending` = 50, `confidence` = 0.6), `[engine.consolidation]` (`enabled` = false, `similarity` = 0.9, `neighbours` = 10, `batch` = 1000, `interval_secs` = 3600, `check_on_write` = true, `check_neighbours` = 5, `stale_after_days` = 0), `organisation_mode` = false, `[engine.vector_index]` (`enabled` = true, `min_vectors` = 5000, `probe_dims` = 0 for all, `nprobe` = 0 for automatic, `train_sample` = 50000, `retrain_growth` = 2.0, `check_secs` = 600) |
| `[embedding]` | `url`, `model`, `send_dimensions`, `timeout_ms`, `query_prefix`, `document_prefix` (the API key comes only from `BAMBOO_EMBEDDING_API_KEY`) |
| `[gateway]` | `http_listen`, `grpc_listen`, `allow_anonymous`, `anonymous_principal`, `anonymous_admin`, `allow_anonymous_remote`, `[[gateway.tokens]]`, `reader_endpoints`, `advertise_endpoint`, `engine_token`, `public_url`, `allowed_origins`, `tls_cert`, `tls_key`, `tls_client_ca`, `[[gateway.cert_principals]]`, `[gateway.oidc]`, `[[gateway.team_quotas]]`, `[gateway.alerts]` (`webhook_url`, `failed_sign_ins` = 10, `window_minutes` = 10, `bulk_delete` = 100; see [Alerts](#alerts)) |
| `[audit]` | `retention_days` (365; 0 keeps every entry), `inbox_poll_ms` (2000). See [Audit trail](#audit-trail) |

See [`config/local-dev.toml`](../config/local-dev.toml) and [`config/cloudflare-r2.toml`](../config/cloudflare-r2.toml).

### Connection strings

| Connection string | Storage |
|---|---|
| `file:///abs/path`, or just `/abs/path` | Local folder |
| `s3://bucket/prefix?region=us-east-1` | AWS S3 |
| `r2://ACCOUNT_ID/bucket/prefix` | Cloudflare R2 (endpoint `https://ACCOUNT_ID.r2.cloudflarestorage.com`, region `auto`) |
| `s3://bucket/prefix?endpoint=http://host:8333&path_style=true` | SeaweedFS, RustFS, MinIO |
| `memory://` | In-process memory, for tests |

Parameters: `region`, `endpoint`, `path_style`, `allow_http`; they override the matching `[storage]` fields, and unknown ones are rejected. An `http://` endpoint turns on `allow_http`. Credentials come from `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` or the platform's instance and workload roles; `s3://KEY:SECRET@bucket/…` also works (percent-encode `/` and `+` in the secret) and is always printed as `s3://***@bucket/…`.

On startup with a bucket, `serve` and `writer` first try a conditional create, an `If-Match` update and a stale `If-Match`, and stop with an explanation if the bucket does not support them.

### Where settings come from

Highest first: command-line flags (`--storage`, `--http`, `--grpc`, `--require-token`, `--tls-cert`, `--tls-key`, `--public-url`), then environment variables, then the config file (`--config` or `BAMBOO_CONFIG`), then defaults.

| Variable | Sets |
|---|---|
| `BAMBOO_CONFIG` | Config file path |
| `BAMBOO_STORAGE_URL` | `[storage] url` |
| `BAMBOO_HTTP_LISTEN`, `BAMBOO_GRPC_LISTEN` | `gateway.http_listen`, `gateway.grpc_listen` |
| `BAMBOO_ENGINE_TOKEN` | `gateway.engine_token` |
| `BAMBOO_ADVERTISE_ENDPOINT` | `gateway.advertise_endpoint` |
| `BAMBOO_PARTITIONS` | `engine.partitions` (comma-separated) |
| `BAMBOO_REQUIRE_TOKEN` | `true` sets `gateway.allow_anonymous = false` |
| `BAMBOO_SUGGESTIONS` | `on` sets `engine.suggestions.enabled = true` |
| `BAMBOO_ORGANISATION_MODE` | `on` sets `engine.organisation_mode = true` |
| `BAMBOO_STALE_AFTER_DAYS` | sets `engine.consolidation.stale_after_days` |
| `BAMBOO_PUBLIC_URL` | `gateway.public_url` |
| `BAMBOO_TLS_CERT`, `BAMBOO_TLS_KEY` | `gateway.tls_cert`, `gateway.tls_key` |
| `BAMBOO_OIDC_ISSUER`, `BAMBOO_OIDC_CLIENT_ID`, `BAMBOO_OIDC_CLIENT_SECRET` | `gateway.oidc.issuer`, `client_id`, `client_secret` |
| `BAMBOO_ALERTS_WEBHOOK_URL` | `gateway.alerts.webhook_url` |
| `BAMBOO_EMBEDDING_URL`, `BAMBOO_EMBEDDING_MODEL` | `embedding.url`, `embedding.model` |
| `BAMBOO_EMBEDDING_API_KEY` | The embeddings API key (environment only) |
| `BAMBOO_EMBEDDING_QUERY_PREFIX`, `BAMBOO_EMBEDDING_DOCUMENT_PREFIX` | `embedding.query_prefix`, `embedding.document_prefix` (`none` = no prefix) |
| `BAMBOO_VECTOR_DIMS` | `engine.default_vec_dims` |
| `BAMBOO_CACHE_DIR`, `BAMBOO_CACHE_GB` | `cache.foyer.nvme_path`, `nvme_capacity_gb` (a directory alone enables a 10 GB disk cache) |
| `BAMBOO_DATA_DIR` | The default data folder (see below) |

When no storage is set anywhere, memory goes to `<data folder>/data`, where the data folder is `BAMBOO_DATA_DIR`, else `~/Library/Application Support/bamboo` on macOS and `$XDG_DATA_HOME/bamboo` or `~/.local/share/bamboo` on Linux.

### Safety checks at startup

* `serve` and `gateway` allow anonymous access only while both listeners are on localhost. On any other address they refuse to start unless anonymous access is off (`--require-token`, `BAMBOO_REQUIRE_TOKEN=true` or `allow_anonymous = false`) or, deliberately, `allow_anonymous_remote = true`. Anonymous callers are administrators by default (`anonymous_admin`), so this matters.
* `writer` and `reader` refuse a non-localhost `--listen` without an engine token, because they trust the principal the gateway asserts.

## Storage layout

Each partition is one SlateDB database. A key's prefix says what kind of record it holds, and the UUIDv7 says which object it belongs to.

| Prefix | Contents |
|---|---|
| `V/{uuid}`, `E/{uuid}` | Vertex and edge records |
| `AO/{src}/{type}/{dst}/{edge}`, `AI/{dst}/{type}/{src}/{edge}` | Outgoing and incoming adjacency, each with a 17-byte validity header |
| `LB/{label}/{uuid}`, `PI/{index}/{value}/{uuid}` | Label index and property index |
| `FT/{term}/{uuid}`, `FT$/{term}`, `FTS/stats`, `FTS/version`, `FTS/cleanup` | BM25 postings, document frequencies, corpus statistics, the text-analysis version and the marker of an unfinished index cleanup |
| `VEC/{uuid}` | Embedding as `f32` scale + `i8[D]` + an optional 8-byte model tag (780 bytes at D = 768; 772 without a tag) |
| `VEC/{uuid}/{nnn}` | Vector of piece `nnn` (001–063) of a long memory, in the same encoding; piece 0 is `VEC/{uuid}` |
| `TX/{key}`, `SC/{kind}/{name}`, `CAT/meta`, `CAT/seq` | Idempotency records, schema, format version / writer epoch, and the latest commit sequence (readers use it to wait for a write) |
| `VI/meta`, `VI/{version}/c/{cluster}` | Vector index: the active version and the one being built (`bincode`: model tag, dimensions, cluster count, vectors trained on), and each version's cluster centres (`f32` LE) |
| `VI/{version}/l/{cluster}/{uuid}/{nnn}`, `VI/{version}/r/{uuid}/{nnn}` | A vector (piece `nnn`) listed in its cluster, with the same bytes as its `VEC/` entry, and which cluster it is in (`u32` LE), so changing or deleting it finds the listing. `version` is 16 hex digits, `cluster` 5 decimal digits |
| `SG/{uuid}` | A suggested memory waiting for approval (`bincode`: owner, text, about, source, created and expiry times). Never searched or recalled. |
| `AU/t/{!seq}{uuid}` | Audit entry for one committed write or security event, in the same batch as the write (`bincode`: seq, time, actor, action, maintenance flag, statement SHA-256, idempotency key, ids created / updated / deleted, counts; then subject, detail, `prev_hash`, `hash`). Entries with the chain fields start with the marker byte `0xA2`; older entries (no marker, the id's length first) still decode. `!seq` is the commit sequence's bitwise complement (8 bytes, big-endian), so the newest entries sort first. Never edited; removed only by retention. See [Audit trail](#audit-trail) |
| `AU/a/{len}{actor}{!seq}{uuid}` | Empty: lists a principal's entries (not maintenance), newest first; `len` is the actor's byte length (2 bytes, big-endian) |
| `MB/t/{team}`, `MB/m/{principal}/{team}`, `MB/r/{team}/{principal}` | Organisation: a team and its parent (`bincode`), and a membership, written twice (empty values) so both a principal's teams and a team's members are one prefix scan. Team and principal names must not contain `/` or NUL. See [Teams and organisation](#teams-and-organisation) |
| `CF/{uuid}/{principal}` | A confirmation of memory `uuid` by `principal` (`bincode`: first and latest time, and the person's own copy when it came from one). The principal is the rest of the key after the fixed-width id. Written only by the engine. See [Organisation-wide memory](#organisation-wide-memory) |
| `MB/s/{principal}/{uuid}`, `MB/g/{uuid}/{principal}`, `MB/x/{uuid}` | Sharing: a share written twice (`bincode` right, who shared it and when), so a principal's shares and a memory's people are each one prefix scan, and the marker of a restricted memory (empty value). See [Sharing and restricted memories](#sharing-and-restricted-memories) |

Key encoding rules:

* `V/` holds labels, temporal bounds, visibility and properties (never `embedding`); `E/` holds `src`, `dst`, `rel_type`, temporal bounds and properties. Both are `bincode`, as are `TX/`, `SC/` and `CAT/` values.
* Tokens embedded in keys (`label`, `rel_type`, index name, `term`) must not contain `/` or NUL.
* `PI/` values use an order-preserving binary encoding: sign-flipped big-endian `i64`, IEEE-754 total-order `f64`, and escaped NUL-terminated strings.
* The adjacency header (`EdgeHopHeader`) is `valid_from_micros: i64` + `has_valid_to: u8` + `valid_to_micros: i64`.
* `FT/` values are `tf: u32, field_len: u32`; `FT$/` is `doc_freq: u32`; `FTS/stats` is `doc_count: u64, total_tokens: u64`; `FTS/version` is `token_version: u32` (a store without it was written with version 1); `FTS/cleanup`, present only while a rebuild removes old entries, is the old `token_version: u32`.

The physical layout is identical on `file://` and `s3://`:

```text
<root_prefix>/
├── _catalog/
│   ├── databases.json
│   ├── leases/<partition>.json     # If-None-Match: * / If-Match: <etag>
│   ├── tokens/<id>.json            # issued tokens: SHA-256 of the secret, scopes, revoked_at
│   ├── audit-inbox/<uuidv7>.json   # security events waiting for the home partition's writer (create-only)
│   └── oauth/                      # sign-in: clients/<client_id>.json, codes/<sha256>.json, logins/<sha256>.json
└── <partition>/                    # managed by unmodified SlateDB
```

## Algorithms

* **Vector quantization:** embeddings are L2-normalised, then `scale = max|v_i| / 127` and `q_i = clamp(round(v_i / scale), -127, 127)`. The dot product accumulates in `i32` and is multiplied by `scale_q · scale_d` once (AVX2, NEON and 32-lane portable kernels), so it approximates cosine similarity.
* **Text analysis:** lowercase, split on anything but letters, digits, `_`, `-` and `.` (trimmed from token edges), drop Lucene's 33 English stopwords, then apply the Snowball English stemmer to tokens made only of ASCII letters (`deployments` and `deployed` both become `deploy`). Identifiers, numbers, versions and non-ASCII words are kept as written. The same analysis runs at write and query time.
* **Keyword index upgrades:** the analysis has a version (`TOKEN_VERSION`, now 2), stored at `FTS/version`. When a writer opens a partition whose version is older, it first records format version 2 in `CAT/meta`, so a binary from before stemming refuses to write the partition instead of adding unstemmed terms. It then rebuilds from the `V/` records in durable batches of at most 2,048 operations, so memory is bounded by one page of 2,048 vertices, one batch, the vocabulary's document frequencies and SlateDB's write buffers, not by the size of the partition. First it only adds: the new postings in `FT/`, then the new `FT$/` document frequencies. Then one batch writes `FTS/stats`, `FTS/version` and an `FTS/cleanup` marker, and readers switch to the new analysis, whose entries are complete. Only after that are the old analysis's postings and document frequencies deleted, and the marker last. So readers never lose a term: before the switch they find everything they found before (and the scores drift only slightly, as shared terms already carry new frequencies), after it they search the new entries. A crash before the switch leaves the old version, and the next writer runs the rebuild again; a crash during the cleanup leaves the marker, and the next writer finishes it. The writer accepts statements only once the rebuild has finished. Queries are analyzed with the version in `FTS/version`, so an upgraded reader or gateway still matches a partition no writer has upgraded yet. Readers from before stemming do not check it and miss inflected words in an upgraded partition: **upgrade readers and gateways first (or together with the writer), then the writer.**
* **BM25:** `k1 = 0.6`, `b = 0.75`, `idf = ln(1 + (N − n_t + 0.5) / (n_t + 0.5))`. `k1` was chosen by grid search on the LongMemEval tuning questions (positions 0, 5, 10, …); `b` stays at 0.75, since `b` from 0.6 to 0.9 tied on the tuning questions; to re-tune, run `bm25-grid` from `bamboo-bench` and score each pair with `score.py --split tune` (see `bench/longmemeval/README.md`).
* **Weighted reciprocal rank fusion:** `rrf(u) = w_keyword / (k + rank_keyword) + w_vector / (k + rank_vector)`, with 1-based ranks, `k = 60`, `w_keyword = 1` and `w_vector = 3`. Items with equal scores in a list share a rank (the next one counts the tied ones), so equally good matches gain the same; the `bm25_rank` and `vec_rank` reported per hit follow the same rule. Without a query vector only the keyword list counts. `w_keyword` and `w_vector` cannot both be 0; when every list that returned something has weight 0 (`w_keyword: 0` without a query vector), those lists count equally instead of the recall coming back empty. The weights were chosen on the LongMemEval tuning questions with EmbeddingGemma; re-tune them for another embedding model with the grid in [`bench/longmemeval`](../bench/longmemeval/README.md#combining-keywords-and-vectors).
* **Graph expansion:** from the top `n_seed` (8) fused results, `hops` (1, at most 2) levels over `AO/` / `AI/`, every edge type, skipping edges and vertices the caller cannot see or that the time filter excludes; at most 256 adjacency entries per vertex. A neighbour gains `hop_decay` (0.5) times the score of the vertex it was reached from. From the top `entity_seeds` (2) seeds, a hop that reaches an `:Entity` linked to at most `entity_fanout` (4) distinct vertices goes on to that entity's facts in the same hop, so facts recorded in different sessions about the same person, service or project reach each other. Only vertices the caller can see over edges the time filter admits count toward `entity_fanout`, so other scopes' facts neither stop a crossing nor reveal that they exist; an entity with more than 256 edges is always busy. A fact reached this way gains `entity_decay` (0.05) times the best seed that reaches it, not the sum (fused scores lie close together, so a sum over seeds would outrank the direct matches), and nothing when a seed at the same level reaches it directly. Busier entities ("I", a company name) are not crossed, and an entity is crossed once per recall. With crossing on, a second hop does not expand an `:Entity`, so an entity next to a weaker seed cannot pass on more (`hop_decay²`) than one crossed from the best seeds. `entity_fanout: 0` turns crossing off; a store without entities ranks exactly as with it off. Relevance (`rrf̂`) is relative to the best fact, so context vertices that collect score during expansion do not shrink it. On LongMemEval, with the harness's rule-based entity extraction, it changes no score (`bench/longmemeval/README.md`, Graph expansion across sessions).
* **Final `memory.recall` score:** `0.65 · rrf̂ + w_recency · exp(−λ · Δt_days) + w_confidence · confidence`, with `rrf̂` the fused score divided by the best one and `λ = ln 2 / half_life_days`. `w_recency` and `w_confidence` are 0 by default, so relevance alone orders the results and ties go to higher confidence, then the newer fact. (They were 0.20 and 0.15: with ranks compressed into a narrow band, recency outweighed relevance.) When the query names a time, `Δt` is the distance to that window and `w_time · proximity` is added; "latest" adds `w_latest · newness` (see [Time phrases in recall](#time-phrases-in-recall)).
* **Token budget:** a fact costs `⌈bytes / 4⌉` tokens; results are packed greedily (default budget 2,000).

## Dependency notes

| Choice | Reason |
|---|---|
| `slatedb = 0.18.1`, `foyer = 0.22.6` | Needed for `DbReader`, `WriteHandle::await_durable` and the `FoyerHybridCache` `DbCache`. `foyer` must match SlateDB's own `foyer` version. |
| `rust-version = 1.89` | SlateDB and `object_store` need ≥ 1.85; `std::fs::File::lock` (used for local `If-Match`) needs 1.89. |
| `object_store` via `slatedb::object_store` | The whole workspace compiles against one `object_store` version. |
| `LocalConditionalStore` wrapper | `object_store`'s `LocalFileSystem` returns `NotImplemented` for `PutMode::Update`; the wrapper adds it with an OS file lock and ETag compare, so lease takeover works on `file://`. |
| `protox` + `tonic-build` | Protobuf compiled in pure Rust; no system `protoc`. |
| `rust-stemmers` | Snowball English stemmer in pure Rust (MIT / BSD-3-Clause), used by the keyword tokenizer. |

## Upgrading from `ogm`

Bamboo was previously named `ogm`. The data format is unchanged, so existing partitions open as they are, but these names changed:

| Before | Now | What to do |
|---|---|---|
| `ogm` binary | `bamboo` | Update scripts and service units. |
| gRPC `ogm.v1.Ogm`, header `x-ogm-code` | `bamboo.v1.Bamboo`, `x-bamboo-code` | Regenerate gRPC clients from `proto/bamboo/v1/gateway.proto`. |
| Metrics `ogm_*` | `bamboo_*` | Update dashboards and alerts. |
| Local-dev store `/tmp/ogm-local-dev` | `/tmp/bamboo-local-dev` | Move the data (below), or point `[storage] url` at the old folder. |
| Lock folder `<root>/.ogm-locks` (`file://` stores) | `<root>/.bamboo-locks` | Stop every `ogm` process before starting `bamboo` on the same store (below). |

Move a local-dev store, with every `ogm` process stopped first:

```bash
mv /tmp/ogm-local-dev /tmp/bamboo-local-dev
```

**Never run `ogm` and `bamboo` against the same `file://` store at the same time.** On local folders, writers serialise lease updates through an OS lock in the lock folder, and the two versions use different folders, so they would not exclude each other. After the switch, `<root>/.ogm-locks` can be deleted. Object-storage backends (`s3://`) use conditional puts instead and are not affected.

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

Each phase has its own integration tests: `crates/bamboo-storage/tests/gate2.rs`, `crates/bamboo-engine/tests/gate{3,4,5}.rs`, `crates/bamboo-gateway/tests/gate6.rs` and `crates/bamboo-cli/tests/cli.rs`.

Beyond the gates:

* `crates/bamboo-cypher/tests/robustness.rs`: fuzzing and stack-depth limits for the lexer, parser and planner.
* `crates/bamboo-engine/tests/{expressions,queries,helpers}.rs`: Cypher semantics (null handling, NaN, overflow, every operator and function), aggregates and ordering, and the engine helpers.
* `crates/bamboo-gateway/tests/units.rs`: the HTTP/gRPC transport layer, tested against a mock service.

### Coverage

Line coverage is **92.9%** (measured with [`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov); other Rust versions can differ by a few tenths):

| Crate | Line coverage |
|---|---|
| `bamboo-core` | 95.8% |
| `bamboo-index` | 98.4% |
| `bamboo-storage` | 93.2% |
| `bamboo-cypher` | 93.4% |
| `bamboo-engine` | 91.6% |
| `bamboo-gateway` | 94.5% |
| `bamboo-cli` | 86.5% |
| `bamboo-bench` | 96.1% |
| **Total** | **92.9%** |

`bamboo-cli` is lower because most of it is `main` and its role loops, which `crates/bamboo-cli/tests/cli.rs` runs as a separate process. To reproduce the numbers:

```bash
cargo install cargo-llvm-cov
```

```bash
cargo llvm-cov --workspace --summary-only
```

CI runs the same command on every push and pull request. The coverage job fails if line coverage drops below 89%. When coverage changes, update the badge in [`README.md`](../README.md) and the table above.

## Phase 1 scope

Phase 1 deliberately left out ingestion connectors and org hierarchies. Org hierarchies came in phase 2 ([Teams and organisation](#teams-and-organisation)).

### Known limitations

* The vector branch ranks every stored vector, with no similarity floor, so a weakly related memory can still fill a slot when few memories match. Use `k` and `token_budget` to keep the block short.
* The SDK-facing gRPC listener of `serve` and `gateway` has no built-in TLS; the HTTP API and the engine roles' gRPC (with mutual TLS) do.
* Organisation membership is kept per partition; with several partitions, `org.*` statements must be run in each. Team quotas count only the teams a token or certificate names (not memberships) and are kept per gateway. Company sign-in copies the provider's teams into the issued token when the person signs in; to pick up a change, revoke the token and sign in again.
* Packages are built only for macOS and Linux (no Windows). Release builds, the `.deb` and the Homebrew formula are produced by the release workflow; `brew install` works once the `bambooo-labs/homebrew-tap` repository and its `HOMEBREW_TAP_TOKEN` secret exist and a release has been tagged.
* Homebrew needs the tap step because Bamboo is not in Homebrew's main catalogue (homebrew-core), which only accepts OSI-approved open-source licenses; Elastic-2.0 is source-available. **Future:** if the license changes to an open-source one (for example Apache-2.0 or MIT), submit a from-source formula to homebrew-core so `brew install bamboo` works without a tap. Its other requirements are a stable tagged release, a build from source, and enough users to count as notable.
* Sign-in has no refresh tokens or token expiry, and no CORS headers, so browser-based MCP clients on other origins cannot complete it. Registration is open (as MCP clients expect); a registered client still needs a person's token to get access. Behind a reverse proxy, every request comes from the proxy's address, so the per-address limits on unknown tokens and registration are shared by all clients.
* Vector search reads each candidate vector per call (all of them below `min_vectors`, the nearest clusters above), bounded by `max_scanned_keys`. Index listings repeat each vector's bytes, so an indexed store keeps two copies of its vectors. The crossover has been measured only on local disk, not on S3 or R2.
* Fulltext indexing covers the `text` property; vector indexing covers `embedding`, with the dimension fixed per deployment by `default_vec_dims`.
* Cypher subset: no `UNION`, named paths, list comprehensions or pattern predicates in `WHERE`; aggregates must be top-level projection items.
* `DbReader` reads follow the reader's latest manifest/WAL view rather than an explicitly pinned checkpoint.
* Cross-partition fan-out (`partitions: ["*"]`) concatenates per-partition results and re-sorts only by a `score` column: `ORDER BY`, `LIMIT`/`SKIP` and aggregates apply per partition, not globally.
* `temporal: "current"` admits facts whose `valid_from` is in the future, and `valid_to` may be set earlier than `valid_from`.
* No implicit conversions: `'a' + 1` and `1 + [2]` are type errors (use `toString()` or list literals); `toInteger('4.2')` returns `null`.
* `-9223372036854775808` (`i64::MIN`) cannot be written as a literal; pass it as a parameter.
* `memory.recall`: with EmbeddingGemma, combining keywords and vectors finds the evidence for slightly fewer LongMemEval questions in the top 5 than vectors alone (92.3% against 96.1% Recall_all@5 on held-out questions), mostly in multi-session and knowledge-update questions; it leads on the tuning questions. Fusing scores instead of ranks is not tried yet. `as_of` is both the time-travel filter and the reference for recency and time phrases; there is no separate `recency_at` option.
* `memory.recall` crossing entities has shown no gain yet: on LongMemEval, with the benchmark's rule-based entity extraction, it changes no score (`bench/longmemeval/README.md`). Its defaults are not tuned on entities written by a model or by hand.
