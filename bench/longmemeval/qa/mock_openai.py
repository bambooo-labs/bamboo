# SPDX-License-Identifier: Elastic-2.0
"""A tiny local stand-in for the OpenAI chat-completions API.

It lets the QA pipeline (LongMemEval's own reader and judge scripts) run end
to end without credits, and it measures the real cost of a run: every request
is tokenised with o200k_base (GPT-4o's tokenizer) and totals are written to
USAGE_JSON when the server stops.

    python mock_openai.py PORT USAGE_JSON

Reader requests get a fixed answer; judge requests ("Answer yes or no
only.") get "yes". The accuracy of a mock run is therefore meaningless; only
the plumbing and the token counts are.
"""

import json
import signal
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import tiktoken

ENC = tiktoken.get_encoding("o200k_base")
LOCK = threading.Lock()
USAGE = {}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        prompt = "".join(m["content"] for m in body["messages"])
        is_judge = prompt.rstrip().endswith("Answer yes or no only.")
        answer = "yes" if is_judge else "Mock answer: the relevant information is in the history."
        p, c = len(ENC.encode(prompt)), len(ENC.encode(answer))
        role = "judge" if is_judge else "reader"
        with LOCK:
            u = USAGE.setdefault(f"{role}:{body['model']}", {"requests": 0, "prompt_tokens": 0, "completion_tokens": 0, "max_prompt_tokens": 0})
            u["requests"] += 1
            u["prompt_tokens"] += p
            u["completion_tokens"] += c
            u["max_prompt_tokens"] = max(u["max_prompt_tokens"], p)
        out = json.dumps({
            "id": "mock", "object": "chat.completion", "created": 0, "model": body["model"],
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": answer}}],
            "usage": {"prompt_tokens": p, "completion_tokens": c, "total_tokens": p + c},
        }).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


def main():
    port, usage_file = int(sys.argv[1]), sys.argv[2]
    srv = ThreadingHTTPServer(("127.0.0.1", port), Handler)

    def stop(*_):
        with open(usage_file, "w") as f:
            json.dump(USAGE, f, indent=2)
        threading.Thread(target=srv.shutdown).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    print(f"mock OpenAI API on http://127.0.0.1:{port}/v1", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
