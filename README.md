# Bamboo — graph memory for AI agents, running on object storage

[![Coverage](https://img.shields.io/badge/coverage-90.2%25-97ca00)](docs/REFERENCE.md#coverage)
[![License](https://img.shields.io/badge/license-Elastic--2.0-007ec6)](LICENSE)

Bamboo gives your agents a long-term memory: facts, entities and their links, searchable by keyword, vector and graph through openCypher. Everything is stored in object storage, so a single bucket is the whole database.

## Why Bamboo

1. **Low cost.** Memory lives in object storage at object-storage prices. RAM and local disk are only a cache, so there is no database cluster or replicated disk to run.
2. **Shared across your team.** Point every agent and service at the same bucket and they share one memory. `private`, `team:<id>` and `company` visibility is enforced on every query.
3. **Any S3-compatible storage.** It runs on AWS S3, Cloudflare R2, SeaweedFS, RustFS or a local folder. Switching is a config change, not a code change.
4. **One query for hybrid recall.** `memory.recall` combines keyword (BM25), vector and graph search and returns each fact with its sources, packed into a token budget.
5. **History is never lost.** Updated facts supersede old ones instead of overwriting them, so you can query what was true at any point in time. Retried writes are applied once.

## Benchmark

On the [LongMemEval](https://github.com/xiaowu0162/longmemeval) retrieval benchmark (500 questions, about 48 chat sessions each), measured with LongMemEval's own scoring code:

| `LongMemEval_S`, one document per session | Recall@5 (all evidence found) | NDCG@5 |
|---|---|---|
| **Bamboo `memory.keyword`** | **82.3%** | **85.6%** |
| LongMemEval reference BM25 | 74.2% | 77.1% |

A 500-question run takes about 20 seconds, at 3–10 ms per query. Vector and hybrid scores are next.

Other memory systems publish *answer accuracy* instead: an LLM answers from the retrieved memory and GPT-4o grades the answer.

| `LongMemEval_S` answer accuracy, GPT-4o reader | Accuracy |
|---|---|
| Bamboo (`memory.keyword`, top 10 sessions) | run ready, waiting for API credits |
| Zep (built on Graphiti) | 71.2% |
| Full chat history in the prompt, no memory system | 60.2% |

Bamboo's answer-accuracy run uses LongMemEval's own reader and judge, unmodified. The Zep and full-history numbers are from the [Zep paper](https://arxiv.org/abs/2501.13956). Details, per-question-type results and how to reproduce everything are in [`bench/longmemeval`](bench/longmemeval/README.md).

## Setup

### 1. Build

Requires Rust 1.89 or later. `protoc` is not needed.

```bash
cargo build --release
```

### 2. Run locally

```bash
./target/release/bamboo serve --config config/local-dev.toml
```

This serves HTTP on `127.0.0.1:8080` and gRPC on `127.0.0.1:9090`, and stores data in `/tmp/ogm-local-dev`.

### 3. Store and recall a memory

```bash
curl -s localhost:8080/v1/cypher -H 'content-type: application/json' -d '{
  "query": "MERGE (e:Entity {name: $svc}) CREATE (f:Fact {text: $text, visibility: \"company\"})-[:ABOUT]->(e) RETURN id(f) AS id",
  "params": {"svc": "checkout-api", "text": "Arun increased checkout-api timeout to 30 seconds after ERR_504"}
}'
```

```bash
curl -s localhost:8080/v1/cypher -H 'content-type: application/json' -d '{
  "query": "CALL memory.recall($q) YIELD text, score, entities RETURN text, score, entities",
  "params": {"q": "why did checkout-api return ERR_504?"}
}'
```

To add vector search, include a 768-float `embedding` property on facts and pass the query embedding as the second argument to `memory.recall`.

### 4. Share it with your team (S3 / R2)

Copy [`config/cloudflare-r2.toml`](config/cloudflare-r2.toml) to `my-team.toml` and edit it:

- Set `[storage]` to your bucket and endpoint.
- Under `[[gateway.tokens]]`, give each agent or person a token.
- Set `allow_anonymous = false` and a `gateway.engine_token`.

Export credentials and check the bucket supports everything Bamboo needs:

```bash
export AWS_ACCESS_KEY_ID=...
export AWS_SECRET_ACCESS_KEY=...
bamboo conformance --config my-team.toml
```

Start the services:

```bash
bamboo writer    --config my-team.toml --partition part-01 --listen 0.0.0.0:9092
bamboo reader    --config my-team.toml --listen 0.0.0.0:9091
bamboo compactor --config my-team.toml --partition part-01
bamboo gateway   --config my-team.toml
```

Clients call the gateway with `Authorization: Bearer <token>`.

## Learn more

- [`docs/REFERENCE.md`](docs/REFERENCE.md): how it works, the HTTP and gRPC API, supported Cypher, configuration, storage layout and development.
- [`bench/longmemeval`](bench/longmemeval/README.md): benchmark method, full results and reproduction steps.
- [`SPEC.md`](SPEC.md) and [`PROGRESS.md`](PROGRESS.md): specification, build log and known limitations.

## License

[Elastic License 2.0](LICENSE)
