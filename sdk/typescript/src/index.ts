// SPDX-License-Identifier: Elastic-2.0
/**
 * TypeScript client for Bamboo, graph memory for AI agents.
 *
 * ```ts
 * import { Bamboo } from "bamboo-memory";
 * const memory = new Bamboo(); // BAMBOO_URL / BAMBOO_TOKEN, default http://127.0.0.1:8080
 * await memory.remember("Alex raised the checkout-api timeout to 30 s", { about: ["checkout-api"] });
 * const block = await memory.context("why did checkout-api time out?");
 * ```
 *
 * Uses the global `fetch` (Node 18+, Bun, Deno). No dependencies.
 */

export const VERSION = "0.6.0";
export const DEFAULT_URL = "http://127.0.0.1:8080";

/** An error returned by Bamboo, or a failure to reach it. */
export class BambooError extends Error {
  readonly code: string;
  readonly retryable: boolean;
  readonly status: number;
  constructor(code: string, message: string, retryable = false, status = 0) {
    super(`${code}: ${message}`);
    this.name = "BambooError";
    this.code = code;
    this.retryable = retryable;
    this.status = status;
  }
}

export interface Fact {
  /** Citation number in `Recall.context`. */
  n: number;
  id: string;
  text: string;
  score: number;
  valid_from: string;
  valid_to: string | null;
  confidence: number;
  entities: string[];
  sources: string[];
  via: string[];
  tokens: number;
  /** Principal that recorded the fact (absent from older servers). */
  owner?: string;
  /** The owner's display name, when the server knows the person. */
  owner_name?: string | null;
  created_at?: string;
  /** Who last changed it, and when (the owner and `created_at` when nobody has). */
  updated_by?: string;
  updated_at?: string;
  /** People who stated or confirmed it, owner first, as far as the caller may know. */
  confirmations?: number;
  contributors?: string[];
  /** Display names the server knows: principal -> name. */
  names?: Record<string, string>;
}

export interface PartitionSeq {
  partition: string;
  seq: number;
}

export interface Recall {
  /** The cited `<memory>` block, ready for a prompt. */
  context: string;
  facts: Fact[];
  tokens: number;
  partitions: PartitionSeq[];
}

export interface Remembered {
  id: string;
  partition: string;
  seq: number;
  deduplicated: boolean;
  embedded: boolean;
}

export interface CypherResult {
  columns: string[];
  rows: unknown[][];
  partitions: PartitionSeq[];
  stats: Record<string, number>;
  deduplicated: boolean;
  writes: boolean;
}

export interface RememberOptions {
  about?: string[];
  source?: string;
  /** `private` (default), `team:<id>` or `company`. */
  visibility?: string;
  confidence?: number;
  valid_from?: string;
  /** Id of an older fact this one replaces. */
  supersedes?: string;
  partition?: string;
  /** Generated when absent, so retries never store a fact twice. */
  idempotency_key?: string;
}

export interface RecallOptions {
  k?: number;
  token_budget?: number;
  hops?: number;
  as_of?: string;
  partitions?: string[];
  vector?: number[];
  min_seq?: number;
}

export interface CypherOptions {
  partition?: string;
  partitions?: string[];
  idempotency_key?: string;
  temporal?: string;
  as_of?: string;
  min_seq?: number;
}

export interface BambooOptions {
  /** Defaults to `BAMBOO_URL`, then `http://127.0.0.1:8080`. */
  url?: string;
  /** Defaults to `BAMBOO_TOKEN`. */
  token?: string;
  timeoutMs?: number;
  /** Retries for calls that are safe to repeat (default 2). */
  retries?: number;
  backoffMs?: number;
  fetch?: typeof fetch;
}

type Json = Record<string, unknown>;

function env(name: string): string | undefined {
  const p = (globalThis as { process?: { env?: Record<string, string | undefined> } }).process;
  return p?.env?.[name] || undefined;
}

function compact(o: Json): Json {
  return Object.fromEntries(Object.entries(o).filter(([, v]) => v !== undefined && v !== null));
}

function randomKey(): string {
  const c = (globalThis as { crypto?: { randomUUID?: () => string } }).crypto;
  return `sdk-${c?.randomUUID ? c.randomUUID() : `${Date.now()}-${Math.random().toString(36).slice(2)}`}`;
}

const WRITE_WORDS = /\b(CREATE|MERGE|SET|DELETE|REMOVE|DETACH|INVALIDATE|DROP)\b/i;

/** Rows as objects keyed by column name. */
export function records(r: CypherResult): Record<string, unknown>[] {
  return r.rows.map((row) => Object.fromEntries(r.columns.map((c, i) => [c, row[i]])));
}

/** A client for one Bamboo server. */
export class Bamboo {
  readonly url: string;
  private readonly token?: string;
  private readonly timeoutMs: number;
  private readonly retries: number;
  private readonly backoffMs: number;
  private readonly fetchImpl: typeof fetch;

  constructor(opts: BambooOptions = {}) {
    const base = (opts.url ?? env("BAMBOO_URL") ?? DEFAULT_URL).trim().replace(/\/+$/, "");
    if (!/^https?:\/\//.test(base)) {
      throw new TypeError(`url must start with http:// or https://, got ${JSON.stringify(base)}`);
    }
    this.url = base;
    this.token = opts.token ?? env("BAMBOO_TOKEN");
    this.timeoutMs = opts.timeoutMs ?? 30_000;
    this.retries = Math.max(0, opts.retries ?? 2);
    this.backoffMs = opts.backoffMs ?? 200;
    const f = opts.fetch ?? globalThis.fetch;
    if (!f) throw new TypeError("no global fetch: use Node 18+ or pass `fetch`");
    this.fetchImpl = f;
  }

  toJSON(): Json {
    return { url: this.url, token: this.token ? "***" : undefined };
  }

  private async request(method: string, path: string, body?: Json, retry = true, raw = false): Promise<unknown> {
    const headers: Record<string, string> = { accept: "application/json" };
    if (body) headers["content-type"] = "application/json";
    if (this.token) headers.authorization = `Bearer ${this.token}`;
    const attempts = 1 + (retry ? this.retries : 0);
    let last: BambooError | undefined;
    for (let attempt = 0; attempt < attempts; attempt++) {
      if (attempt) await new Promise((r) => setTimeout(r, this.backoffMs * 2 ** (attempt - 1)));
      let resp: Response;
      try {
        resp = await this.fetchImpl(this.url + path, {
          method,
          headers,
          body: body ? JSON.stringify(body) : undefined,
          signal: AbortSignal.timeout(this.timeoutMs),
        });
      } catch (e) {
        last = new BambooError("UNAVAILABLE", `cannot reach Bamboo at ${this.url}: ${(e as Error).message}`, true);
        continue;
      }
      const text = await resp.text();
      if (resp.ok) return raw ? text : text ? JSON.parse(text) : null;
      let err: { code?: string; message?: string; retryable?: boolean } = {};
      try {
        err = (JSON.parse(text) as { error?: typeof err }).error ?? {};
      } catch {
        // not JSON (a proxy's error page)
      }
      last = new BambooError(
        err.code ?? `HTTP_${resp.status}`,
        err.message ?? resp.statusText,
        err.retryable ?? [429, 502, 503, 504].includes(resp.status),
        resp.status,
      );
      if (!last.retryable) break;
    }
    throw last;
  }

  /** Store one fact from text; Bamboo embeds it and links `about` entities and `source`. */
  async remember(text: string, opts: RememberOptions = {}): Promise<Remembered> {
    const body = compact({ text, ...opts, idempotency_key: opts.idempotency_key ?? randomKey() });
    return (await this.request("POST", "/v1/remember", body)) as Remembered;
  }

  /** Recall what is relevant to `query`: a cited `<memory>` block plus the facts. */
  async recall(query: string, opts: RecallOptions = {}): Promise<Recall> {
    return (await this.request("POST", "/v1/recall", compact({ query, ...opts }))) as Recall;
  }

  /** Just the `<memory>` block for `query`, ready to paste into a prompt. */
  async context(query: string, opts: RecallOptions = {}): Promise<string> {
    return (await this.request("POST", "/v1/recall", compact({ query, ...opts, format: "text" }), true, true)) as string;
  }

  /** Run one openCypher statement. Writes are retried only with an idempotency key. */
  async cypher(query: string, params: Json = {}, opts: CypherOptions = {}): Promise<CypherResult> {
    const retry = opts.idempotency_key !== undefined || !WRITE_WORDS.test(query);
    const body = compact({ query, params: Object.keys(params).length ? params : undefined, ...opts });
    return (await this.request("POST", "/v1/cypher", body, retry)) as CypherResult;
  }

  async health(): Promise<{ status: string; role: string; partitions: string[] }> {
    return (await this.request("GET", "/v1/health")) as { status: string; role: string; partitions: string[] };
  }
}
