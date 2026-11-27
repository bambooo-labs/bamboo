# SPDX-License-Identifier: Elastic-2.0
"""Turn a LongMemEval data file into the generic JSONL that `bamboo-bench`
loads: one line per question with its timestamped documents (user turns or
concatenated user sessions, built exactly like LongMemEval's flat index).

    python prepare.py DATA_JSON {turn,session} OUT_JSONL

Each document carries `h`, the SHA-1 of its text, so embeddings can be cached
once per distinct text (`embed_openai.py`) and looked up by `bamboo-bench`.
"""

import hashlib
import json
import sys

import lme_common as lc


def sha1(s):
    return hashlib.sha1(s.encode("utf-8")).hexdigest()


def main():
    data_file, granularity, out_file = sys.argv[1:4]
    data = json.load(open(data_file))
    with open(out_file, "w") as out:
        for entry in data:
            texts, ids, stamps = lc.build_corpus(entry, granularity)
            out.write(
                json.dumps(
                    {
                        "question_id": entry["question_id"],
                        "question_type": entry["question_type"],
                        "scored": lc.is_scored(entry),
                        "query": entry["question"],
                        "query_h": sha1(entry["question"]),
                        "query_time": lc.lme_date_to_rfc3339(entry["question_date"]),
                        "docs": [
                            {"id": i, "text": t, "ts": ts, "h": sha1(t)}
                            for i, t, ts in zip(ids, texts, stamps)
                        ],
                    }
                )
                + "\n"
            )
    lc.eprint(f"wrote {len(data)} questions to {out_file}")


if __name__ == "__main__":
    main()
