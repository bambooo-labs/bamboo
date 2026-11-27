# Bamboo — graph memory for AI agents, running on object storage

[![Coverage](https://img.shields.io/badge/coverage-90.1%25-97ca00)](docs/REFERENCE.md#coverage)
[![License](https://img.shields.io/badge/license-Elastic--2.0-007ec6)](LICENSE)

Bamboo gives your agents a long-term memory: facts, entities and their links, searchable by keyword, vector and graph through openCypher. Everything is stored in object storage, so a single bucket is the whole database.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bench-cards-dark.svg">
  <img alt="Bamboo on LongMemEval: 86.5% answer accuracy on LongMemEval-S with DeepSeek, 96% of perfect-memory accuracy with the same model, 82.3% Recall@5, 70.9% Recall@5 at 1M tokens on LongMemEval-M (13.1 points ahead of BM25), and a 1.6 ms median query" src="docs/assets/bench-cards-light.svg">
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
  <img alt="Line chart of Recall@5 against conversation length. Bamboo: 99.3% at 7K tokens, 87.8% at 31K, 80.9% at 127K, 75.9% at 511K and 70.9% at 1M. LongMemEval BM25 baseline: 99.3%, 84.2%, 72.8%, 64.4% and 57.8%." src="docs/assets/bench-length-light.svg">
</picture>

The cards above and this chart are retrieval scores on [LongMemEval](https://github.com/xiaowu0162/longmemeval): is all the evidence for a question in Bamboo's top results? They were measured with LongMemEval's own scoring code, against LongMemEval's BM25 baseline. As conversation history grows from 7K to 1M tokens, Bamboo's lead over BM25 grows from 0 to 13 points.

**Answer accuracy:** an LLM answers each question from the retrieved memory, and an LLM grades the answer, using LongMemEval's own prompts.

| | Accuracy | How it was measured |
|---|---|---|
| **Bamboo** (top 10 sessions) | **86.5%** | DeepSeek-V4.1-Flash answers and grades; 200 questions sampled across all question types |
| Perfect memory (only the true evidence) | 90.0% | same model, same 200 questions |
| Zep (built on Graphiti) | 71.2% | GPT-4o answers and grades ([Zep paper](https://arxiv.org/abs/2501.13956)) |
| Mem0, 2026 algorithm | 94.4% | self-reported by Mem0; answer and grading models not stated |
| Mem0, independent run | 66.4% | MemOS leaderboard |
| Full chat history in the prompt | 60.2% | GPT-4o answers and grades ([Zep paper](https://arxiv.org/abs/2501.13956)) |

Only the first two rows share a setup. With the same model and the same questions, Bamboo reaches **96% of perfect-memory accuracy**. The other rows used older or undisclosed models, so they map the field rather than compete head to head: a newer answering model scores higher on its own. On 200 questions the margin of error is about ±4.7 points. Details are in [`bench/longmemeval`](bench/longmemeval/README.md).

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
