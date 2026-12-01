# SPDX-License-Identifier: Elastic-2.0
"""Embed every distinct document and question text in prepared corpora through
an OpenAI-compatible `POST …/embeddings` endpoint (Ollama, LM Studio, vLLM,
llama.cpp, …) and write the binary cache `bamboo-bench --embeddings` reads.

It calls the endpoint exactly as Bamboo's server-side embedder does
(`[embedding]`, `BAMBOO_EMBEDDING_URL`): `model`, `input` and
`encoding_format: float`, plain text with no task prefixes. So the results
measure what Bamboo users get with that model.

    python embed_endpoint.py OUT_CACHE PREPARED_JSONL [PREPARED_JSONL ...]
        [--url http://127.0.0.1:11434/v1/embeddings] [--model nomic-embed-text] [--batch 32]

* Texts are de-duplicated by SHA-1, as in embed_openai.py.
* Progress is appended to OUT_CACHE.part, so an interrupted run resumes.
* An API key, if the endpoint needs one, is read from EMBEDDING_API_KEY.

Cache layout: b"BAMBEMB1", u32 dims, u64 count, then count x
(20-byte SHA-1, dims x f32), little-endian.
"""

import argparse
import json
import os
import struct
import sys
import time
import urllib.request

MAGIC = b"BAMBEMB1"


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


def call(url, model, batch, key):
    body = json.dumps({"model": model, "input": batch, "encoding_format": "float"}).encode()
    headers = {"content-type": "application/json"}
    if key:
        headers["authorization"] = f"Bearer {key}"
    for attempt in range(5):
        try:
            req = urllib.request.Request(url, data=body, headers=headers)
            r = json.load(urllib.request.urlopen(req, timeout=900))
            items = sorted(r["data"], key=lambda x: x.get("index", 0))
            return [i["embedding"] for i in items]
        except Exception as e:  # retry transient failures
            eprint(f"retry {attempt + 1}: {e}")
            time.sleep(5)
    raise SystemExit("the embedding endpoint keeps failing")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("prepared", nargs="+")
    ap.add_argument("--url", default="http://127.0.0.1:11434/v1/embeddings")
    ap.add_argument("--model", default="nomic-embed-text")
    ap.add_argument("--batch", type=int, default=32)
    a = ap.parse_args()
    key = os.environ.get("EMBEDDING_API_KEY")

    texts = collect(a.prepared)
    part = a.out + ".part"
    done = {}
    if os.path.exists(part):
        for line in open(part):
            if line.strip():
                h, v = json.loads(line)
                done[h] = v
    # Shortest first: similar lengths per batch means less padding.
    todo = sorted((h for h in texts if h not in done), key=lambda h: len(texts[h]))
    eprint(f"{len(texts)} texts, {len(done)} already done, {len(todo)} to embed with {a.model}")

    t0, n = time.time(), 0
    with open(part, "a") as out:
        for i in range(0, len(todo), a.batch):
            hs = todo[i:i + a.batch]
            vecs = call(a.url, a.model, [texts[h] for h in hs], key)
            if len(vecs) != len(hs):
                raise SystemExit(f"the endpoint returned {len(vecs)} vectors for {len(hs)} texts")
            for h, v in zip(hs, vecs):
                out.write(json.dumps([h, v]) + "\n")
                done[h] = v
            out.flush()
            n += len(hs)
            if (i // a.batch) % 20 == 0 or n == len(todo):
                rate = n / (time.time() - t0)
                eprint(f"{n}/{len(todo)}  {rate:.1f}/s  ~{(len(todo) - n) / rate / 60:.0f} min left")

    dims = len(next(iter(done.values())))
    with open(a.out, "wb") as f:
        f.write(MAGIC + struct.pack("<IQ", dims, len(done)))
        for h, v in done.items():
            f.write(bytes.fromhex(h) + struct.pack(f"<{dims}f", *v))
    eprint(f"wrote {len(done)} x {dims} vectors to {a.out}")


if __name__ == "__main__":
    main()
