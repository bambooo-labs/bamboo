# SPDX-License-Identifier: Elastic-2.0
"""A local OpenAI-compatible `POST /v1/embeddings` endpoint for EmbeddingGemma
(fastembed's ONNX build, on the CPU), for `BAMBOO_EMBEDDING_URL`.

    python embed_server.py [--port 11500] [--cache emb/repo.bin ...] [--threads 2]

Bamboo adds the model's task prefixes itself (`embeddinggemma` profile), so
inputs are embedded as they arrive. A document input (`title: none | text: …`)
whose text is in one of the `--cache` files (written by
`bench/longmemeval/embed_local.py --model google/embeddinggemma-300m`, which
adds the same prefix) is answered from the cache: precomputing lets the
benchmark load a store in minutes instead of hours on a small CPU, with the
same vectors. Everything else (questions, cache misses) is embedded live.
Vectors are L2-normalised.
"""

import argparse
import hashlib
import json
import os
import struct
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import numpy as np
from fastembed import TextEmbedding

MAGIC = b"BAMBEMB1"
DOC_PREFIX = "title: none | text: "


def load_cache(path, into):
    with open(path, "rb") as f:
        if f.read(8) != MAGIC:
            raise SystemExit(f"{path}: not an embedding cache")
        dims, count = struct.unpack("<IQ", f.read(12))
        for _ in range(count):
            h = f.read(20).hex()
            into[h] = np.frombuffer(f.read(4 * dims), dtype="<f4").astype(np.float32).tolist()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=11500)
    ap.add_argument("--cache", nargs="*", default=[])
    ap.add_argument("--threads", type=int, default=2)
    args = ap.parse_args()

    cache = {}
    for p in args.cache:
        load_cache(p, cache)
    model = TextEmbedding(
        "google/embeddinggemma-300m",
        threads=args.threads,
        cache_dir=os.environ.get("FASTEMBED_CACHE_PATH", "fastembed_cache"),
    )
    lock = threading.Lock()
    stats = {"cached": 0, "live": 0}
    print(f"embed_server: {len(cache)} cached vectors, port {args.port}", file=sys.stderr, flush=True)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            body = json.dumps(stats).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            req = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))))
            inputs = req["input"] if isinstance(req["input"], list) else [req["input"]]
            out, missing = [None] * len(inputs), []
            for i, t in enumerate(inputs):
                if t.startswith(DOC_PREFIX):
                    v = cache.get(hashlib.sha1(t[len(DOC_PREFIX):].encode()).hexdigest())
                    if v is not None:
                        out[i] = v
                        continue
                missing.append(i)
            if missing:
                with lock:
                    vecs = list(model.embed([inputs[i] for i in missing], batch_size=16))
                for i, v in zip(missing, vecs):
                    out[i] = (v / (np.linalg.norm(v) or 1.0)).tolist()
            stats["cached"] += len(inputs) - len(missing)
            stats["live"] += len(missing)
            body = json.dumps(
                {
                    "object": "list",
                    "model": req.get("model", "embeddinggemma"),
                    "data": [{"object": "embedding", "index": i, "embedding": v} for i, v in enumerate(out)],
                    "usage": {"prompt_tokens": 0, "total_tokens": 0},
                }
            ).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    ThreadingHTTPServer(("127.0.0.1", args.port), Handler).serve_forever()


if __name__ == "__main__":
    main()
