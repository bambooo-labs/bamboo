# SPDX-License-Identifier: Elastic-2.0
"""Store the pieces written by `chunk.py` in a running Bamboo through
`POST /v1/remember`, the same call an agent uses to save a memory. With
`[embedding]` configured on the server, each piece is embedded at the gateway
and its vector commits with it.

    python load.py CHUNKS_JSONL [--url http://127.0.0.1:8080] [--workers 8]

Prints how many pieces were stored and how many came back `embedded: true`.
"""

import argparse
import json
import sys
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor


def post(url, body, tries=5):
    data = json.dumps(body).encode()
    for i in range(tries):
        try:
            req = urllib.request.Request(url, data=data, headers={"content-type": "application/json"})
            with urllib.request.urlopen(req, timeout=120) as r:
                return json.loads(r.read())
        except Exception as e:  # noqa: BLE001 - retried, then raised
            if i == tries - 1:
                raise
            print(f"retry {url}: {e}", file=sys.stderr, flush=True)
            time.sleep(1 + 2 * i)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("chunks")
    ap.add_argument("--url", default="http://127.0.0.1:8080")
    ap.add_argument("--workers", type=int, default=8)
    args = ap.parse_args()

    rows = [json.loads(l) for l in open(args.chunks)]
    t0 = time.time()

    def one(r):
        res = post(
            args.url + "/v1/remember",
            {"text": r["text"], "about": r["about"], "source": r["source"], "idempotency_key": r["source"]},
        )
        return bool(res.get("embedded"))

    with ThreadPoolExecutor(args.workers) as ex:
        embedded = sum(ex.map(one, rows))
    print(
        f"stored {len(rows)} pieces ({embedded} embedded) in {time.time() - t0:.0f}s",
        file=sys.stderr,
        flush=True,
    )


if __name__ == "__main__":
    main()
