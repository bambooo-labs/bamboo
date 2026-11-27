# SPDX-License-Identifier: Elastic-2.0
"""Embed every distinct document and question text in prepared corpora with
the OpenAI embeddings API and write the binary cache `bamboo-bench --embeddings`
reads. Standard library only.

    python embed_openai.py OUT_CACHE PREPARED_JSONL [PREPARED_JSONL ...]
        [--model text-embedding-3-small] [--dims 768] [--dry-run] [--fake]

* Texts are de-duplicated by SHA-1 (LongMemEval_S: ~190k distinct turns,
  ~47M tokens, about $1 with text-embedding-3-small).
* Progress is appended to OUT_CACHE.part, so an interrupted run resumes.
* The API key is read from OPENAI_API_KEY; in a sandbox whose network proxy
  injects the key, the placeholder is replaced in flight.
* --fake writes deterministic hashed bag-of-words vectors without any network
  access. They only exercise the pipeline; do not report them as results.

Cache layout: b"OGMEMB1\\0", u32 dims, u64 count, then count x
(20-byte SHA-1, dims x f32), little-endian.
"""

import argparse
import hashlib
import json
import math
import os
import re
import struct
import sys
import time
import urllib.error
import urllib.request

MAGIC = b"OGMEMB1\0"
API = "https://api.openai.com/v1/embeddings"
# The model accepts 8,191 tokens per input. Without a tokenizer, cap by
# characters and halve on a context-length error.
MAX_CHARS = 24_000
BATCH_ITEMS = 256
BATCH_CHARS = 400_000


def eprint(*a):
    print(*a, file=sys.stderr, flush=True)


def collect(paths):
    texts = {}
    for p in paths:
        for line in open(p):
            q = json.loads(line)
            texts[q["query_h"]] = q["query"]
            for d in q["docs"]:
                texts[d["h"]] = d["text"]
    return texts


def read_part(path, dims):
    done = {}
    if not os.path.exists(path):
        return done
    rec = 20 + 4 * dims
    with open(path, "rb") as f:
        data = f.read()
    whole = len(data) - len(data) % rec
    for off in range(0, whole, rec):
        done[data[off:off + 20].hex()] = data[off + 20:off + rec]
    return done


def fake_vector(text, dims):
    v = [0.0] * dims
    for tok in re.findall(r"\w+", text.lower()):
        h = int.from_bytes(hashlib.blake2b(tok.encode(), digest_size=8).digest(), "little")
        v[h % dims] += 1.0 if (h >> 32) & 1 else -1.0
    n = math.sqrt(sum(x * x for x in v)) or 1.0
    return [x / n for x in v]


def call_api(inputs, model, dims, key):
    body = json.dumps({"model": model, "input": inputs, "dimensions": dims}).encode()
    req = urllib.request.Request(
        API,
        data=body,
        headers={"content-type": "application/json", "authorization": f"Bearer {key}"},
    )
    delay = 2.0
    for attempt in range(8):
        try:
            with urllib.request.urlopen(req, timeout=120) as r:
                out = json.load(r)
            return [d["embedding"] for d in sorted(out["data"], key=lambda d: d["index"])]
        except urllib.error.HTTPError as e:
            msg = e.read().decode("utf-8", "replace")
            if e.code == 400 and "maximum context length" in msg:
                raise ValueError("context length") from e
            if e.code in (429, 500, 502, 503, 504) and "insufficient_quota" not in msg:
                eprint(f"HTTP {e.code}, retrying in {delay:.0f}s")
                time.sleep(delay)
                delay = min(delay * 2, 60)
                continue
            raise SystemExit(f"OpenAI API error {e.code}: {msg}")
        except urllib.error.URLError as e:
            eprint(f"network error {e}, retrying in {delay:.0f}s")
            time.sleep(delay)
            delay = min(delay * 2, 60)
    raise SystemExit("giving up after repeated API errors")


def embed_batch(items, args, key):
    """Embed [(hash, text)], shrinking any input that exceeds the context."""
    if args.fake:
        return [fake_vector(t, args.dims) for _, t in items]
    texts = [t[:MAX_CHARS] if t.strip() else " " for _, t in items]
    try:
        return call_api(texts, args.model, args.dims, key)
    except ValueError:
        if len(items) > 1:
            mid = len(items) // 2
            return embed_batch(items[:mid], args, key) + embed_batch(items[mid:], args, key)
        h, t = items[0]
        limit = len(texts[0]) // 2
        eprint(f"{h}: too long, truncating to {limit} chars")
        return embed_batch([(h, t[:limit])], args, key)


def batches(pending):
    cur, chars = [], 0
    for h, t in pending:
        n = min(len(t), MAX_CHARS)
        if cur and (len(cur) >= BATCH_ITEMS or chars + n > BATCH_CHARS):
            yield cur
            cur, chars = [], 0
        cur.append((h, t))
        chars += n
    if cur:
        yield cur


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("prepared", nargs="+")
    ap.add_argument("--model", default="text-embedding-3-small")
    ap.add_argument("--dims", type=int, default=768)
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--fake", action="store_true")
    args = ap.parse_args()

    texts = collect(args.prepared)
    part = args.out + ".part"
    done = read_part(part, args.dims)
    pending = [(h, t) for h, t in texts.items() if h not in done]
    chars = sum(min(len(t), MAX_CHARS) for _, t in pending)
    eprint(
        f"{len(texts)} distinct texts, {len(done)} cached, {len(pending)} to embed "
        f"(~{chars / 4 / 1e6:.1f}M tokens, ~${chars / 4 / 1e6 * 0.02:.2f} at $0.02/1M)"
    )
    if args.dry_run:
        return
    key = os.environ.get("OPENAI_API_KEY") or "proxy-injected"
    t0 = time.time()
    with open(part, "ab") as out:
        n = 0
        for batch in batches(pending):
            vecs = embed_batch(batch, args, key)
            for (h, _), v in zip(batch, vecs):
                if len(v) != args.dims:
                    raise SystemExit(f"expected {args.dims} dims, got {len(v)}")
                rec = bytes.fromhex(h) + struct.pack(f"<{args.dims}f", *v)
                out.write(rec)
                done[h] = rec[20:]
            out.flush()
            n += len(batch)
            eprint(f"{n}/{len(pending)} ({time.time() - t0:.0f}s)")
    with open(args.out + ".tmp", "wb") as f:
        f.write(MAGIC + struct.pack("<IQ", args.dims, len(done)))
        for h, v in done.items():
            f.write(bytes.fromhex(h) + v)
    os.replace(args.out + ".tmp", args.out)
    eprint(f"wrote {len(done)} embeddings to {args.out}")


if __name__ == "__main__":
    main()
