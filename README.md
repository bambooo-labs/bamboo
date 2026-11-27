# Bamboo — graph memory for AI agents, running on object storage

[![Coverage](https://img.shields.io/badge/coverage-90.1%25-97ca00)](docs/REFERENCE.md#coverage)
[![License](https://img.shields.io/badge/license-Elastic--2.0-007ec6)](LICENSE)

Bamboo gives your agents a long-term memory: facts, entities and their links, searchable by keyword, vector and graph through openCypher. Everything is stored in object storage, so a single bucket is the whole database.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bench-cards-dark.svg">
  <img alt="Bamboo on LongMemEval: 84.6% answer accuracy on LongMemEval-S with DeepSeek, 93% of perfect-memory accuracy with the same model, 82.3% Recall@5, 70.9% Recall@5 at 1M tokens on LongMemEval-M (22.7% more than BM25), and a 1.6 ms median query" src="docs/assets/bench-cards-light.svg">
</picture>

## Why Bamboo

1. **Low cost.** Memory lives in object storage at object-storage prices. RAM and local disk are only a cache, so there is no database cluster or replicated disk to run.
2. **Shared across your team.** Point every agent and service at the same bucket and they share one memory. `private`, `team:<id>` and `company` visibility is enforced on every query.
3. **Any S3-compatible storage.** It runs on AWS S3, Cloudflare R2, SeaweedFS, RustFS or a local folder. Switching is a config change, not a code change.
4. **One query for hybrid recall.** `memory.recall` combines keyword (BM25), vector and graph search and returns each fact with its sources, packed into a token budget.
5. **History is never lost.** Updated facts supersede old ones instead of overwriting them, so you can query what was true at any point in time. Retried writes are applied once.

## Benchmark

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bench-length-dark.svg">
  <img alt="Line chart of Recall@5 against conversation length on LongMemEval-M, Bamboo vs BM25. Bamboo: 99.3% at 7K tokens, 87.8% at 31K, 80.9% at 127K, 75.9% at 511K and 70.9% at 1M. BM25: 99.3%, 84.2%, 72.8%, 64.4% and 57.8%." src="docs/assets/bench-length-light.svg">
</picture>

This chart shows retrieval on [LongMemEval](https://github.com/xiaowu0162/longmemeval): is all the evidence for a question in the top 5 results? Both lines are real measurements, scored with LongMemEval's own code against its BM25 baseline. With short histories both find almost everything. As history grows to 1M tokens, BM25 drops to 57.8% while Bamboo holds 70.9%, a lead of **13.1 points** (22.7% more questions answered with full evidence).

**Against plain vector search** (LongMemEval-S, 419 questions, everyone using the same local `bge-base-en-v1.5` embeddings):

| Evidence found in the top … | 1 | 3 | 5 | 10 |
|---|---|---|---|---|
| BM25 (LongMemEval baseline) | 17.9% | 65.4% | 74.2% | 82.3% |
| Plain vector search (exact cosine) | 23.2% | 80.7% | 90.5% | 95.5% |
| **Bamboo vector** (`memory.vector`) | 23.2% | 80.7% | **90.9%** | **95.9%** |
| **Bamboo hybrid** (`memory.recall`) | **23.9%** | **81.9%** | 88.5% | 94.5% |

Bamboo's vector search matches exact vector search, even though it stores vectors as int8. Its hybrid search puts the right session first more often, but at top 5 and 10 plain vectors still lead; [details](bench/longmemeval/README.md#with-embeddings-plain-vector-search-vs-bamboo).

**Answer accuracy:** an LLM answers each question from the retrieved memory, and an LLM grades the answer, using LongMemEval's own prompts.

| | Accuracy |
|---|---|
| **Bamboo** (top 10 sessions) | **84.6%** |
| Perfect memory (only the true evidence) | 91.0% |

Bamboo and perfect memory were measured on all 500 questions with DeepSeek-V4.1-Flash: Bamboo reaches **93% of perfect-memory accuracy**, with a margin of error of about ±3.2 points. Details are in [`bench/longmemeval`](bench/longmemeval/README.md).

## Setup

### 1. Install

Requires Rust 1.89 or later. `protoc` is not needed.

```bash
cargo install --path crates/bamboo-cli
```

This installs the `bamboo` command.

### 2. Run locally

```bash
bamboo serve --config config/local-dev.toml
```

This serves HTTP on `127.0.0.1:8080` and gRPC on `127.0.0.1:9090`, and stores data in `/tmp/bamboo-local-dev`.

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
