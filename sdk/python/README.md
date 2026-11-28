# bamboo-memory (Python)

Python client for [Bamboo](../../README.md), graph memory for AI agents. Standard library only; Python 3.9+.

```bash
pip install ./sdk/python
```

```python
from bamboo_memory import Bamboo

memory = Bamboo()  # BAMBOO_URL and BAMBOO_TOKEN, default http://127.0.0.1:8080

saved = memory.remember(
    "Arun increased checkout-api timeout to 30 seconds after ERR_504",
    about=["checkout-api", "Arun"],
    source="jira://OPS-482",
    visibility="company",
)

# A cited <memory> block, ready to paste into a prompt:
prompt_block = memory.context("why did checkout-api return ERR_504?")

# Or the facts behind it:
r = memory.recall("checkout-api timeouts", k=5)
for f in r.facts:
    print(f.n, f.text, f.valid_from, f.sources)

# Replace a fact; the old one stays in history:
memory.remember("checkout-api timeout is back to 10 seconds", about=["checkout-api"], supersedes=saved.id)

# Anything else in openCypher:
rows = memory.cypher("MATCH (e:Entity) RETURN e.name AS name LIMIT 5").records()
```

Errors raise `BambooError` with `code`, `message`, `retryable` and `status`. Reads, and writes with an idempotency key, are retried on retryable errors (`retries=2`). `remember` always sends an idempotency key, so a retry never stores a fact twice.

Tests: `PYTHONPATH=. python -m unittest discover -s tests` (set `BAMBOO_E2E_URL` to also test against a running `bamboo serve`).
