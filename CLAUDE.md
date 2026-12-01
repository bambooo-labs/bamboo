# CLAUDE.md

Guidance for Claude Code when working in this repository.

## What this is

Bamboo is graph memory for AI agents, stored in object storage (S3, R2, SeaweedFS, RustFS or a local folder). It is a Rust workspace queried with openCypher over HTTP/2 JSON and gRPC. The CLI binary is `bamboo` (`serve`, `gateway`, `writer`, `reader`, `compactor`, `conformance`, `inspect`, `doctor`, `token`, `mcp`, `proxy`, `connect`, `service`). A config file is optional: flags, then `BAMBOO_*` environment variables, then the file, then defaults (`crates/bamboo-cli/src/settings.rs`); storage is one connection string (`crates/bamboo-core/src/storage_url.rs`).

Everything is named **Bamboo / `bamboo`**: crates, types (`BambooError`, `BambooConfig`), gRPC `bamboo.v1.Bamboo`, metrics `bamboo_*`. The old name `ogm` must not come back anywhere, except in the "Upgrading from `ogm`" notes in `docs/REFERENCE.md`.

## Commands

Rust 1.89+. No `protoc` needed (protobuf is compiled with `protox`).

```bash
cargo build --workspace
cargo test --workspace                                   # all tests run offline
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo deny check                                         # licenses and banned crates
cargo llvm-cov --workspace --summary-only                # coverage, as CI runs it
cargo run -p bamboo-cli -- serve                         # no config needed; data in the platform data folder
cargo run -p bamboo-cli -- doctor                        # check config, storage, ports, exposure
cargo run -p bamboo-cli -- token create my-agent         # issue a bearer token (stored hashed in the bucket)
BAMBOO_EMBEDDING_URL=ollama cargo run -p bamboo-cli -- serve   # server-side embeddings (or `openai` + BAMBOO_EMBEDDING_API_KEY)
```

SDKs (no dependencies; CI also runs them against a live `bamboo serve` with `BAMBOO_E2E_URL`):

```bash
(cd sdk/python && PYTHONPATH=. python3 -m unittest discover -s tests)
(cd sdk/typescript && npx tsc --noEmit && npm test)   # Node 22
```

Packaging lives in `install.sh` (tested offline by `packaging/test-install.sh`), `packaging/homebrew/bamboo.rb.in`, `packaging/debian/` and `[package.metadata.deb]` in `crates/bamboo-cli/Cargo.toml`; `.github/workflows/release.yml` builds and publishes on a `v<workspace version>` tag, and pushes the formula to `bambooo-labs/homebrew-tap` (secret `HOMEBREW_TAP_TOKEN`) so `brew tap bambooo-labs/tap && brew install bamboo` works on macOS and Linux. Plain `brew install bamboo` (homebrew-core) needs an open-source license first; see Known limitations in `docs/REFERENCE.md`.

CI (`.github/workflows/ci.yml`) runs fmt, clippy and tests under coverage, and fails below **89%** line coverage. When coverage changes, update the badge in `README.md` and the per-crate table in `docs/REFERENCE.md` (Coverage).

## Workspace

Dependencies: `bamboo-core` has none; `bamboo-storage`, `bamboo-index` and `bamboo-cypher` depend only on core; `bamboo-engine` builds on all four; `bamboo-gateway` on the engine; `bamboo-cli` on the gateway. Keep core, index and cypher free of I/O. `bamboo-bench` is the LongMemEval harness and is not shipped. What each crate does is in `docs/REFERENCE.md` (Repository layout).

Integration tests per phase: `crates/bamboo-storage/tests/gate2.rs`, `crates/bamboo-engine/tests/gate{3,4,5}.rs`, `crates/bamboo-gateway/tests/gate6.rs`, `crates/bamboo-cli/tests/cli.rs`, plus `bamboo-cypher/tests/robustness.rs`, `bamboo-engine/tests/{expressions,queries,helpers,embeddings}.rs` and `bamboo-gateway/tests/{units,signin}.rs`.

## Architecture rules

1. **UUIDv7 identifies the object; the key prefix identifies the record type.** Ids are never prefixed, mutated or reused, and `id` cannot be set. The 13 key prefixes and their encodings are in `docs/REFERENCE.md` (Storage layout).
2. **One atomic SlateDB `WriteBatch` per statement**: records, adjacency, label/property indexes, BM25 postings, int8 vectors and the `TX/` idempotency record commit together. No sidecar search or vector files.
3. **History is immutable.** `memory.invalidate` sets `valid_to` and writes `(new)-[:SUPERSEDES]->(old)`; old `FT/` and `VEC/` entries stay for `as_of` queries.
4. **`file://` and `s3://` behave the same.** Switching changes only `[storage]` and `[cache.foyer]` in config.
5. **One fenced writer per partition** (lease with conditional puts); readers and gateways are stateless.
6. **Visibility (`private`, `team:<id>`, `company`) is enforced inside the planner's scans**, never left to the caller's `WHERE`.
7. SlateDB is used unmodified; import `object_store` through `slatedb::object_store`.

## Code conventions

- Every `.rs` file starts with `// SPDX-License-Identifier: Elastic-2.0`.
- Library code must not use `.unwrap()`, `todo!()` or `unimplemented!()`.
- No GPL/AGPL dependencies and no C/C++ storage engines (`deny.toml`).
- New behaviour gets tests; keep tests offline (in-memory or temp-dir storage).
- Parser changes must keep the depth limit (`MAX_DEPTH` 256) so deep input returns a `SYNTAX` error instead of overflowing the stack. `AND`/`OR`/`XOR` chains are built as balanced trees (`⌈log2 n⌉` levels); other operator chains count one level per link.

## Commits

- Commit as the repository owner, never as Claude: before the first commit, set `git config user.name` and `user.email` to the author of the owner's own commits on `main` (for example the `Initial commit`).
- Do not add `Co-Authored-By: Claude` or `Claude-Session:` lines to commit messages, or a Claude footer or session link to pull request descriptions.
- `.claude/settings.json` enforces both: it turns off Claude's commit and PR attribution, and a `SessionStart` hook (`.claude/hooks/owner-git-identity.sh`) sets the git identity to the session owner's own, matched by their session email against their earlier commits on `main`, so no name or email is stored in the repository. Other contributors are left with their own git identity.

## Docs

- `README.md` is a short landing page: metric cards, five advantages, the benchmark chart and answer-accuracy table, setup. Keep internals out of it.
- `docs/REFERENCE.md` holds internals: architecture, API, Cypher support, configuration, storage layout, algorithms, dependency notes, coverage and known limitations.
- `bench/longmemeval/README.md` holds benchmark method, full results, findings and reproduction.
- Do not mention or compare against other commercial memory products in the docs.

## Benchmarks (`bench/longmemeval/`)

- Every published number must come from a measured result file in `bench/longmemeval/results/`, scored with LongMemEval's own code (`score.py`).
- README images (`docs/assets/bench-*.svg`) are generated by `make_charts.py` from `results/charts_input.json`. Edit the JSON or the script and regenerate; never hand-edit the SVGs.
- The scoring environment needs `numpy<2` (LongMemEval's `eval_utils.py`); `embed_local.py` (fastembed) needs NumPy 2, so use a separate venv for embedding.
- API keys (OpenAI, DeepSeek) are never written to files or commits; the scripts read `OPENAI_API_KEY`, and a proxy-injected placeholder works.
