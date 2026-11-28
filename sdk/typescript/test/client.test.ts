// SPDX-License-Identifier: Elastic-2.0
// Offline tests: a local HTTP server stands in for Bamboo. With
// BAMBOO_E2E_URL set, the end-to-end test also runs against `bamboo serve`.
import { test } from "node:test";
import assert from "node:assert/strict";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { Bamboo, BambooError, records } from "../src/index.ts";

type Seen = { method: string; path: string; headers: IncomingMessage["headers"]; json: any };

async function mock(replies: Array<[number, unknown]>) {
  const seen: Seen[] = [];
  const server = createServer(async (req: IncomingMessage, res: ServerResponse) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    seen.push({ method: req.method ?? "", path: req.url ?? "", headers: req.headers, json: body ? JSON.parse(body) : null });
    const [status, payload] = replies.shift() ?? [200, {}];
    res.writeHead(status, { "content-type": "application/json" });
    res.end(typeof payload === "string" ? payload : JSON.stringify(payload));
  });
  await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  return { seen, url, close: () => new Promise((r) => server.close(r)) };
}

test("remember sends text, options and a generated key; retries reuse it", async () => {
  const m = await mock([
    [503, { error: { code: "UNAVAILABLE", message: "down", retryable: true } }],
    [200, { id: "01a2", partition: "part-01", seq: 3, deduplicated: false, embedded: true }],
  ]);
  const b = new Bamboo({ url: m.url + "/", token: "bmb_t", backoffMs: 0 });
  const r = await b.remember("Alex raised the timeout", { about: ["checkout-api"], confidence: 0.9 });
  assert.equal(r.id, "01a2");
  assert.equal(m.seen.length, 2);
  assert.equal(m.seen[0].path, "/v1/remember");
  assert.equal(m.seen[0].headers.authorization, "Bearer bmb_t");
  assert.deepEqual(m.seen[0].json.about, ["checkout-api"]);
  assert.match(m.seen[0].json.idempotency_key, /^sdk-/);
  assert.equal(m.seen[0].json.idempotency_key, m.seen[1].json.idempotency_key);
  assert.equal("source" in m.seen[0].json, false);
  assert.equal(JSON.stringify(b).includes("bmb_t"), false);
  await m.close();
});

test("recall, context, cypher and health", async () => {
  const m = await mock([
    [200, { context: "<memory>", facts: [{ n: 1, id: "a", text: "t" }], tokens: 9, partitions: [] }],
    [200, '<memory query="q">\n</memory>'],
    [200, { columns: ["a", "b"], rows: [[1, 2]], partitions: [{ partition: "p", seq: 4 }], stats: {}, deduplicated: false, writes: false }],
    [200, { status: "ok", role: "serve", partitions: ["part-01"] }],
  ]);
  const b = new Bamboo({ url: m.url });
  const r = await b.recall("why?", { k: 3, partitions: ["*"] });
  assert.equal(r.facts[0].id, "a");
  assert.deepEqual(m.seen[0].json, { query: "why?", k: 3, partitions: ["*"] });
  assert.ok((await b.context("q")).startsWith("<memory"));
  assert.equal(m.seen[1].json.format, "text");
  assert.equal(m.seen[1].headers.authorization, undefined);
  const c = await b.cypher("MATCH (n) RETURN 1 AS a, 2 AS b", { x: 1 });
  assert.deepEqual(records(c), [{ a: 1, b: 2 }]);
  assert.equal((await b.health()).status, "ok");
  await m.close();
});

test("errors, and writes without a key are not retried", async () => {
  const m = await mock([
    [400, { error: { code: "SYNTAX", message: "line 1", retryable: false } }],
    [503, { error: { code: "OUTCOME_UNKNOWN", message: "?", retryable: true } }],
    [502, "<html>bad gateway</html>"],
    [502, "<html>bad gateway</html>"],
    [502, "<html>bad gateway</html>"],
  ]);
  const b = new Bamboo({ url: m.url, backoffMs: 0 });
  await assert.rejects(b.cypher("MATCH (n RETURN n"), (e: BambooError) => e.code === "SYNTAX" && e.status === 400 && !e.retryable);
  await assert.rejects(b.cypher("CREATE (n:Fact {text: 'x'})"), (e: BambooError) => e.code === "OUTCOME_UNKNOWN");
  assert.equal(m.seen.length, 2, "the write was tried once");
  await assert.rejects(b.health(), (e: BambooError) => e.code === "HTTP_502" && e.retryable);
  assert.equal(m.seen.length, 5);
  await m.close();

  const down = new Bamboo({ url: "http://127.0.0.1:9", retries: 0 });
  await assert.rejects(down.health(), (e: BambooError) => e.code === "UNAVAILABLE" && /cannot reach/.test(e.message));
  assert.throws(() => new Bamboo({ url: "ftp://x" }), TypeError);
});

test("end to end against bamboo serve", { skip: !process.env.BAMBOO_E2E_URL && "set BAMBOO_E2E_URL" }, async () => {
  const b = new Bamboo({ url: process.env.BAMBOO_E2E_URL, token: process.env.BAMBOO_E2E_TOKEN });
  assert.equal((await b.health()).status, "ok");
  const saved = await b.remember("The typescript sdk stores plain text", { about: ["ts-sdk"] });
  const r = await b.recall("typescript sdk plain text", { k: 3 });
  assert.equal(r.facts[0].id, saved.id);
  assert.match(await b.context("typescript sdk"), /\[1\] The typescript sdk stores plain text/);
  const rows = await b.cypher("MATCH (e:Entity {name: $n}) RETURN e.name AS name", { n: "ts-sdk" }, { min_seq: saved.seq });
  assert.deepEqual(records(rows), [{ name: "ts-sdk" }]);
});
