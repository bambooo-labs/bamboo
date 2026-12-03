# SPDX-License-Identifier: Elastic-2.0
"""Embed every distinct document and question text in prepared corpora with a
local ONNX embedding model (fastembed, or ONNX Runtime directly for
EmbeddingGemma 2; no API key, no network after the model download) and write the binary cache `bamboo-bench --embeddings` reads.

    python embed_local.py OUT_CACHE PREPARED_JSONL [PREPARED_JSONL ...]
        [--model BAAI/bge-base-en-v1.5] [--batch 32] [--threads N]
        [--max-bytes N] [--stats STATS_JSON]

* Texts are de-duplicated by SHA-1, as in embed_openai.py.
* Questions and documents get the model's task prefixes, the same ones
  Bamboo's embedder adds (BGE: a retrieval instruction on questions only;
  nomic: `search_query: ` / `search_document: `; EmbeddingGemma:
  `task: search result | query: ` / `title: none | text: `, for both
  versions).
* EmbeddingGemma 2 (`onnx-community/embeddinggemma-2-ONNX`) runs through
  ONNX Runtime with its text model only (`onnx/model.onnx`, 270M
  parameters; the vision and audio encoders are not downloaded), since
  fastembed does not list it. Its `sentence_embedding` output is used.
* `--max-bytes` keeps the first N bytes of each document (cut at a word):
  2048 is Bamboo's piece size, the most it embeds as one vector. The model
  also truncates at its own context.
* `--stats` writes the model's download size, the peak memory of this
  process, the time to embed everything, and the median time to embed one
  question on its own.
* Progress is saved to OUT_CACHE.partial every 2,000 texts, and a new run
  with the same output resumes from it (its `embed_seconds` then covers only
  the resumed part; `resumed` says how many texts were loaded).
* Vectors are L2-normalised, so a dot product is the cosine similarity.

Cache layout (same as embed_openai.py): b"BAMBEMB1", u32 dims, u64 count,
then count x (20-byte SHA-1, dims x f32), little-endian.
"""

import argparse
import json
import os
import pickle
import resource
import statistics
import struct
import sys
import time

import numpy as np
from fastembed import TextEmbedding

MAGIC = b"BAMBEMB1"
BGE = "Represent this sentence for searching relevant passages: "
# (question prefix, document prefix), as in Bamboo's model profiles.
PREFIXES = {
    "BAAI/bge-small-en-v1.5": (BGE, ""),
    "BAAI/bge-base-en-v1.5": (BGE, ""),
    "BAAI/bge-large-en-v1.5": (BGE, ""),
    "nomic-ai/nomic-embed-text-v1.5": ("search_query: ", "search_document: "),
    "nomic-ai/nomic-embed-text-v1.5-Q": ("search_query: ", "search_document: "),
    "google/embeddinggemma-300m": ("task: search result | query: ", "title: none | text: "),
    "onnx-community/embeddinggemma-2-ONNX": ("task: search result | query: ", "title: none | text: "),
}
GEMMA2 = "onnx-community/embeddinggemma-2-ONNX"


class Gemma2Text:
    """EmbeddingGemma 2's text model through ONNX Runtime, with the same
    `embed(texts, batch_size)` as fastembed's TextEmbedding."""

    def __init__(self, cache_dir, threads=None):
        import onnxruntime as ort
        from huggingface_hub import snapshot_download
        from tokenizers import Tokenizer

        files = ["onnx/model.onnx", "onnx/model.onnx_data", "tokenizer.json"]
        path = snapshot_download(GEMMA2, cache_dir=cache_dir, allow_patterns=files)
        self.tok = Tokenizer.from_file(os.path.join(path, "tokenizer.json"))
        self.tok.enable_truncation(2048)
        opts = ort.SessionOptions()
        if threads:
            opts.intra_op_num_threads = threads
        self.session = ort.InferenceSession(
            os.path.join(path, "onnx/model.onnx"), opts, providers=["CPUExecutionProvider"]
        )
        # Text only: the other modalities get no tokens.
        self.empty = {
            name: np.zeros((0, 512), dtype=np.float32)
            for name in ("image_features", "video_features", "audio_features")
        }

    def embed(self, texts, batch_size=32):
        for i in range(0, len(texts), batch_size):
            enc = self.tok.encode_batch(texts[i : i + batch_size])
            width = max(len(e.ids) for e in enc)
            ids = np.zeros((len(enc), width), dtype=np.int64)
            mask = np.zeros((len(enc), width), dtype=np.int64)
            for r, e in enumerate(enc):
                ids[r, : len(e.ids)] = e.ids
                mask[r, : len(e.ids)] = 1
            feed = {"input_ids": ids, "attention_mask": mask, **self.empty}
            (vecs,) = self.session.run(["sentence_embedding"], feed)
            yield from vecs


def cut(text, max_bytes):
    """The first `max_bytes` bytes of `text`, ending at a space if possible."""
    b = text.encode()
    if not max_bytes or len(b) <= max_bytes:
        return text
    head = b[:max_bytes].decode(errors="ignore")
    space = head.rfind(" ")
    return head[:space] if space > max_bytes // 2 else head


def dir_size(path):
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            p = os.path.join(root, f)
            if not os.path.islink(p):  # the Hugging Face cache links to its blobs
                total += os.path.getsize(p)
    return total


def collect(paths):
    docs, queries = {}, {}
    for p in paths:
        for line in open(p):
            q = json.loads(line)
            queries[q["query_h"]] = q["query"]
            for d in q["docs"]:
                docs[d["h"]] = d["text"]
    for h in queries:  # a text used both ways is embedded as a document
        docs.pop(h, None)
    return docs, queries


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("prepared", nargs="+")
    ap.add_argument("--model", default="BAAI/bge-base-en-v1.5")
    ap.add_argument("--batch", type=int, default=32)
    ap.add_argument("--threads", type=int)
    ap.add_argument("--max-bytes", type=int, default=0)
    ap.add_argument("--stats")
    args = ap.parse_args()

    docs, queries = collect(args.prepared)
    docs = {h: cut(t, args.max_bytes) for h, t in docs.items()}
    cache = os.path.abspath(os.environ.get("FASTEMBED_CACHE_PATH", "fastembed_cache"))
    if args.model == GEMMA2:
        model = Gemma2Text(cache, threads=args.threads)
    else:
        model = TextEmbedding(args.model, threads=args.threads, cache_dir=cache)
    qpre, dpre = PREFIXES.get(args.model, ("", ""))
    print(f"{args.model}: {len(docs)} documents, {len(queries)} questions", file=sys.stderr, flush=True)

    # One question at a time, as a server embeds a recall query.
    sample = sorted(queries.values())[:200]
    one = []
    for q in sample:
        t = time.perf_counter()
        list(model.embed([qpre + q], batch_size=1))
        one.append((time.perf_counter() - t) * 1000)

    partial = args.out + ".partial"
    out = {}
    if os.path.exists(partial):
        with open(partial, "rb") as f:
            out = pickle.load(f)
        print(f"  resumed {len(out)} texts from {partial}", file=sys.stderr, flush=True)
    resumed = len(out)
    started = time.time()
    for kind, items, pre in (("questions", queries, qpre), ("documents", docs, dpre)):
        hs = [h for h in items if h not in out]
        # Similar lengths per batch: much less padding, same vectors.
        hs.sort(key=lambda h: len(items[h]))
        t0 = time.time()
        for i, v in enumerate(model.embed([pre + items[h] for h in hs], batch_size=args.batch)):
            out[hs[i]] = v / (np.linalg.norm(v) or 1.0)
            if (i + 1) % 2000 == 0:
                with open(partial + ".tmp", "wb") as f:
                    pickle.dump(out, f)
                os.replace(partial + ".tmp", partial)
                rate = (i + 1) / (time.time() - t0)
                print(f"  {kind}: {i+1}/{len(hs)} ({rate:.0f}/s)", file=sys.stderr, flush=True)
        print(f"  {kind}: {len(hs)} in {time.time()-t0:.0f}s", file=sys.stderr, flush=True)

    dims = len(next(iter(out.values())))
    with open(args.out, "wb") as f:
        f.write(MAGIC + struct.pack("<IQ", dims, len(out)))
        for h, v in out.items():
            f.write(bytes.fromhex(h) + np.asarray(v, dtype="<f4").tobytes())
    print(f"wrote {len(out)} x {dims} vectors to {args.out}", file=sys.stderr)
    if os.path.exists(partial):
        os.remove(partial)
    if args.stats:
        stats = {
            "model": args.model,
            "dims": dims,
            "query_prefix": qpre,
            "document_prefix": dpre,
            "max_bytes": args.max_bytes,
            "texts": len(out),
            "embed_seconds": round(time.time() - started),
            "query_ms_median": round(statistics.median(one), 1),
            "download_mb": round(dir_size(cache) / 1e6),
            # ru_maxrss is in kilobytes on Linux.
            "peak_memory_mb": round(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024),
            "threads": args.threads or os.cpu_count(),
            "resumed": resumed,
        }
        with open(args.stats, "w") as f:
            json.dump(stats, f, indent=2)


if __name__ == "__main__":
    main()
