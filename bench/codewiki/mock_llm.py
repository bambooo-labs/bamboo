# SPDX-License-Identifier: Elastic-2.0
"""A local stand-in for an OpenAI-compatible chat API, so the CodeWikiBench
pipeline (`generate.py` and CodeWikiBench's own judge, tools included) runs end
to end without credits, and so a run's token use can be measured first.

    python mock_llm.py PORT USAGE_JSON

* Planner requests get a fixed 12-page plan; writer requests get a page
  echoing the start of the code they were given; overview requests a short page.
* Judge requests (CodeWikiBench's evaluation prompt) first call the
  `grep_docs` tool with the criterion's longest words, then answer score 1 if
  the search found anything and 0 otherwise.
* Every request and answer is tokenised with o200k_base; totals per role go to
  USAGE_JSON on every request. Scores from a mock run are meaningless.
"""

import json
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import tiktoken

ENC = tiktoken.get_encoding("o200k_base")
LOCK = threading.Lock()
USAGE = {}


def plan():
    pages = []
    for i in range(12):
        pages.append(
            {
                "title": f"Subsystem {i + 1}",
                "scope": f"Part {i + 1} of the codebase.",
                "queries": ["main", "config", "init", "handler"],
                "children": [
                    {"title": f"Subsystem {i + 1} detail", "scope": "Details.", "queries": ["core"], "children": []}
                ]
                if i < 2
                else [],
            }
        )
    return json.dumps({"pages": pages})


def answer(req):
    msgs = req["messages"]
    text = "\n".join(str(m.get("content") or "") for m in msgs)
    if "documentation evaluation expert" in text:
        tool_results = [m for m in msgs if m.get("role") == "tool"]
        if not tool_results:
            crit = re.search(r'Criteria: "(.*?)"', text, re.S)
            words = sorted(re.findall(r"[A-Za-z]{5,}", crit.group(1) if crit else ""), key=len, reverse=True)[:3]
            call = {
                "id": f"call_{time.time_ns()}",
                "type": "function",
                "function": {"name": "grep_docs", "arguments": json.dumps({"patterns": words or ["overview"]})},
            }
            return "judge", {"role": "assistant", "content": None, "tool_calls": [call]}
        found = "0 matches" not in str(tool_results[-1].get("content", "")).lower()
        out = json.dumps({"criteria": "mock", "score": 1 if found else 0, "reasoning": "mock", "evidence": "mock"})
        return "judge", {"role": "assistant", "content": out}
    if '{"pages"' in text:
        return "plan", {"role": "assistant", "content": plan()}
    title = re.search(r'starting with "# (.*?)"', text)
    title = title.group(1) if title else "Page"
    if "Write the overview page" in text:
        return "overview", {"role": "assistant", "content": f"# {title}\n\nOverview of the project.\n"}
    code = text.split("---")[0][-1500:]
    return "writer", {"role": "assistant", "content": f"# {title}\n\n## Summary\n\nMock page.\n\n```\n{code}\n```\n"}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        body = json.dumps({"object": "list", "data": [{"id": "mock", "object": "model"}]}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))))
        role, msg = answer(req)
        prompt_toks = sum(len(ENC.encode(json.dumps(m.get("content") or m.get("tool_calls") or ""))) for m in req["messages"])
        if req.get("tools"):
            prompt_toks += len(ENC.encode(json.dumps(req["tools"])))
        out_toks = len(ENC.encode(json.dumps(msg.get("content") or msg.get("tool_calls"))))
        with LOCK:
            u = USAGE.setdefault(role, {"calls": 0, "prompt_tokens": 0, "completion_tokens": 0})
            u["calls"] += 1
            u["prompt_tokens"] += prompt_toks
            u["completion_tokens"] += out_toks
            json.dump(USAGE, open(sys.argv[2], "w"), indent=2)
        res = {
            "id": "mock",
            "object": "chat.completion",
            "created": int(time.time()),
            "model": req.get("model", "mock"),
            "system_fingerprint": "mock",
            "choices": [{"index": 0, "message": msg, "finish_reason": "tool_calls" if msg.get("tool_calls") else "stop"}],
            "usage": {"prompt_tokens": prompt_toks, "completion_tokens": out_toks, "total_tokens": prompt_toks + out_toks},
        }
        body = json.dumps(res).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
