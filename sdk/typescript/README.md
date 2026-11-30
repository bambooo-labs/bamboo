# bamboo-memory (TypeScript)

TypeScript client for [Bamboo](../../README.md), graph memory for AI agents. No dependencies; uses the global `fetch` (Node 18+, Bun, Deno).

```bash
npm install ./sdk/typescript   # then: npm run build inside sdk/typescript
```

```ts
import { Bamboo, records } from "bamboo-memory";

const memory = new Bamboo(); // BAMBOO_URL and BAMBOO_TOKEN, default http://127.0.0.1:8080

const saved = await memory.remember("Alex increased checkout-api timeout to 30 seconds after ERR_504", {
  about: ["checkout-api", "Alex"],
  source: "jira://OPS-482",
  visibility: "company",
});

// A cited <memory> block, ready to paste into a prompt:
const block = await memory.context("why did checkout-api return ERR_504?");

// Or the facts behind it:
const { facts } = await memory.recall("checkout-api timeouts", { k: 5 });

// Replace a fact; the old one stays in history:
await memory.remember("checkout-api timeout is back to 10 seconds", { about: ["checkout-api"], supersedes: saved.id });

// Anything else in openCypher:
const rows = records(await memory.cypher("MATCH (e:Entity) RETURN e.name AS name LIMIT 5"));
```

Errors throw `BambooError` with `code`, `retryable` and `status`. Reads, and writes with an idempotency key, are retried on retryable errors (`retries: 2`); `remember` always sends a key. Bamboo sends no CORS headers, so call it from a server, not from a web page.

Tests: `npm test` (Node 22; set `BAMBOO_E2E_URL` to also test against a running `bamboo serve`). Type check: `npx tsc --noEmit`.
