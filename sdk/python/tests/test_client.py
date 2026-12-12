# SPDX-License-Identifier: Elastic-2.0
"""Offline tests: a local HTTP server stands in for Bamboo.

With BAMBOO_E2E_URL set, `EndToEnd` also runs against a real `bamboo serve`.
"""

import json
import os
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from bamboo_memory import Bamboo, BambooError


class Mock:
    """Records requests and answers from a queue of (status, body) replies."""

    def __init__(self):
        self.requests = []
        self.replies = []
        mock = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def _serve(self):
                n = int(self.headers.get("content-length") or 0)
                body = self.rfile.read(n) if n else b""
                mock.requests.append(
                    {
                        "method": self.command,
                        "path": self.path,
                        "headers": {k.lower(): v for k, v in self.headers.items()},
                        "json": json.loads(body) if body else None,
                    }
                )
                status, payload = mock.replies.pop(0) if mock.replies else (200, {})
                data = payload.encode() if isinstance(payload, str) else json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST = _serve

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


FACT = {
    "n": 1,
    "id": "01a2",
    "text": "Alex raised the timeout",
    "score": 0.9,
    "valid_from": "2026-11-28T10:00:00Z",
    "valid_to": None,
    "confidence": 1.0,
    "entities": ["checkout-api"],
    "sources": [],
    "via": ["bm25"],
    "tokens": 6,
}


class ClientTest(unittest.TestCase):
    def setUp(self):
        self.mock = Mock()
        self.client = Bamboo(self.mock.url + "/", token="bmb_t", backoff=0)

    def tearDown(self):
        self.mock.close()

    def test_remember_sends_text_and_a_key(self):
        self.mock.replies = [(200, {"id": "01a2", "partition": "part-01", "seq": 3, "deduplicated": False, "embedded": True})]
        r = self.client.remember("Alex raised the timeout", about=["checkout-api"], confidence=0.9)
        self.assertEqual((r.id, r.seq, r.embedded), ("01a2", 3, True))
        req = self.mock.requests[0]
        self.assertEqual((req["method"], req["path"]), ("POST", "/v1/remember"))
        self.assertEqual(req["headers"]["authorization"], "Bearer bmb_t")
        body = req["json"]
        self.assertEqual(body["about"], ["checkout-api"])
        self.assertTrue(body["idempotency_key"].startswith("sdk-"))
        self.assertNotIn("source", body, "unset options are not sent")

    def test_retries_reuse_the_idempotency_key(self):
        unavailable = {"error": {"code": "UNAVAILABLE", "message": "down", "retryable": True}}
        self.mock.replies = [(503, unavailable), (200, {"id": "x", "partition": "p", "seq": 1, "deduplicated": True, "embedded": False})]
        r = self.client.remember("t")
        self.assertTrue(r.deduplicated)
        keys = {q["json"]["idempotency_key"] for q in self.mock.requests}
        self.assertEqual(len(self.mock.requests), 2)
        self.assertEqual(len(keys), 1)

    def test_recall_and_context(self):
        self.mock.replies = [
            (200, {"context": "<memory ...>", "facts": [FACT], "tokens": 40, "partitions": [{"partition": "part-01", "seq": 3}]}),
            (200, "<memory query=\"q\">\n</memory>"),
        ]
        r = self.client.recall("why?", k=3, partitions=["*"])
        self.assertEqual(str(r), "<memory ...>")
        self.assertEqual(r.facts[0].entities, ["checkout-api"])
        # A fact from an older server has no attribution fields.
        self.assertEqual((r.facts[0].owner, r.facts[0].confirmations), ("", 0))
        named = dict(FACT, owner="ana", owner_name="Ana Lima", confirmations=2,
                     contributors=["ana", "cara"], names={"ana": "Ana Lima"})
        self.mock.replies = [(200, {"context": "", "facts": [named], "tokens": 1, "partitions": []})]
        f = self.client.recall("why?").facts[0]
        self.assertEqual((f.owner_name, f.contributors, f.names["ana"]), ("Ana Lima", ["ana", "cara"], "Ana Lima"))
        self.mock.replies = [
            (200, {"context": "<memory ...>", "facts": [FACT], "tokens": 40, "partitions": [{"partition": "part-01", "seq": 3}]}),
            (200, "<memory query=\"q\">\n</memory>"),
        ]
        self.mock.requests.clear()
        r = self.client.recall("why?", k=3, partitions=["*"])
        self.assertEqual(self.mock.requests[0]["json"], {"query": "why?", "k": 3, "partitions": ["*"]})
        text = self.client.context("q", k=2)
        self.assertTrue(text.startswith("<memory"))
        self.assertEqual(self.mock.requests[1]["json"]["format"], "text")

    def test_cypher_records_and_seq(self):
        self.mock.replies = [(200, {"columns": ["a", "b"], "rows": [[1, 2]], "partitions": [{"partition": "p", "seq": 9}], "writes": False})]
        r = self.client.cypher("MATCH (n) RETURN 1 AS a, 2 AS b", {"x": 1})
        self.assertEqual(r.records(), [{"a": 1, "b": 2}])
        self.assertEqual(r.seq, 9)

    def test_errors_and_when_not_to_retry(self):
        bad = {"error": {"code": "SYNTAX", "message": "line 1", "retryable": False}}
        self.mock.replies = [(400, bad)]
        with self.assertRaises(BambooError) as e:
            self.client.cypher("MATCH (n RETURN n")
        self.assertEqual((e.exception.code, e.exception.status, e.exception.retryable), ("SYNTAX", 400, False))
        self.assertEqual(len(self.mock.requests), 1)

        # A write without a key is never retried: it might already have applied.
        down = {"error": {"code": "OUTCOME_UNKNOWN", "message": "?", "retryable": True}}
        self.mock.replies = [(503, down), (200, {})]
        with self.assertRaises(BambooError):
            self.client.cypher("CREATE (n:Fact {text: 'x'})")
        self.assertEqual(len(self.mock.requests), 2)

        self.mock.replies = [(502, "<html>bad gateway</html>")] * 3
        with self.assertRaises(BambooError) as e:
            self.client.health()
        self.assertEqual((e.exception.code, e.exception.retryable), ("HTTP_502", True))

    def test_unreachable_and_config(self):
        down = Bamboo("http://127.0.0.1:9", retries=1, backoff=0)
        with self.assertRaises(BambooError) as e:
            down.health()
        self.assertEqual(e.exception.code, "UNAVAILABLE")
        self.assertIn("cannot reach", str(e.exception))
        with self.assertRaises(ValueError):
            Bamboo("ftp://x")
        self.assertNotIn("bmb_t", repr(self.client))
        os.environ["BAMBOO_URL"] = "http://example.invalid:1"
        try:
            self.assertEqual(Bamboo(token="").url, "http://example.invalid:1")
        finally:
            del os.environ["BAMBOO_URL"]


@unittest.skipUnless(os.environ.get("BAMBOO_E2E_URL"), "set BAMBOO_E2E_URL to a running bamboo serve")
class EndToEnd(unittest.TestCase):
    def test_remember_then_recall(self):
        m = Bamboo(os.environ["BAMBOO_E2E_URL"], token=os.environ.get("BAMBOO_E2E_TOKEN"))
        self.assertEqual(m.health()["status"], "ok")
        saved = m.remember("The python sdk stores plain text", about=["python-sdk"])
        again = m.recall("python sdk plain text", k=3)
        self.assertEqual(again.facts[0].id, saved.id)
        self.assertIn("[1] The python sdk stores plain text", m.context("python sdk"))
        rows = m.cypher("MATCH (e:Entity {name: $n}) RETURN e.name AS name", {"n": "python-sdk"}, min_seq=saved.seq)
        self.assertEqual(rows.records(), [{"name": "python-sdk"}])


if __name__ == "__main__":
    unittest.main()
