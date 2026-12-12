# SPDX-License-Identifier: Elastic-2.0
"""Python client for Bamboo, graph memory for AI agents.

    from bamboo_memory import Bamboo

    memory = Bamboo()                      # BAMBOO_URL / BAMBOO_TOKEN, default http://127.0.0.1:8080
    memory.remember("Alex raised the checkout-api timeout to 30 s", about=["checkout-api"])
    prompt_block = memory.context("why did checkout-api time out?")

Only the standard library is used. Every call raises `BambooError` on failure.
"""

from __future__ import annotations

import json
import os
import time
import urllib.error
import urllib.request
import uuid
from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional, Sequence

__all__ = [
    "Bamboo",
    "BambooError",
    "Fact",
    "Recall",
    "Remembered",
    "CypherResult",
    "DEFAULT_URL",
]

__version__ = "0.6.0"

DEFAULT_URL = "http://127.0.0.1:8080"


class BambooError(Exception):
    """An error returned by Bamboo, or a failure to reach it.

    `code` is Bamboo's error code (for example `INVALID_ARGUMENT`,
    `UNAUTHENTICATED`, `FORBIDDEN`, `UNAVAILABLE`), or `UNAVAILABLE` when the
    server could not be reached. `retryable` says whether trying again may help.
    """

    def __init__(self, code: str, message: str, retryable: bool = False, status: int = 0):
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message
        self.retryable = retryable
        self.status = status


@dataclass
class Fact:
    """One recalled fact. `n` is its citation number in `Recall.context`."""

    n: int
    id: str
    text: str
    score: float
    valid_from: str
    valid_to: Optional[str]
    confidence: float
    entities: List[str] = field(default_factory=list)
    sources: List[str] = field(default_factory=list)
    via: List[str] = field(default_factory=list)
    tokens: int = 0
    #: Principal that recorded the fact, and its display name when the server knows it.
    owner: str = ""
    owner_name: Optional[str] = None
    created_at: str = ""
    #: Who last changed it, and when (the owner and `created_at` when nobody has).
    updated_by: str = ""
    updated_at: str = ""
    #: People who stated or confirmed it, owner first, as far as the caller may know.
    confirmations: int = 0
    contributors: List[str] = field(default_factory=list)
    #: Display names the server knows, principal -> name.
    names: Dict[str, str] = field(default_factory=dict)

    @classmethod
    def _from(cls, d: Dict[str, Any]) -> "Fact":
        return cls(
            n=int(d.get("n", 0)),
            id=d["id"],
            text=d.get("text", ""),
            score=float(d.get("score", 0.0)),
            valid_from=d.get("valid_from", ""),
            valid_to=d.get("valid_to"),
            confidence=float(d.get("confidence", 1.0)),
            entities=list(d.get("entities", [])),
            sources=list(d.get("sources", [])),
            via=list(d.get("via", [])),
            tokens=int(d.get("tokens", 0)),
            owner=d.get("owner") or "",
            owner_name=d.get("owner_name"),
            created_at=d.get("created_at") or "",
            updated_by=d.get("updated_by") or "",
            updated_at=d.get("updated_at") or "",
            confirmations=int(d.get("confirmations") or 0),
            contributors=list(d.get("contributors") or []),
            names=dict(d.get("names") or {}),
        )


@dataclass
class Recall:
    """The result of `Bamboo.recall`: the prompt block and the facts behind it."""

    context: str
    facts: List[Fact]
    tokens: int
    partitions: List[Dict[str, Any]]

    def __str__(self) -> str:
        return self.context


@dataclass
class Remembered:
    """The result of `Bamboo.remember`."""

    id: str
    partition: str
    seq: int
    deduplicated: bool
    embedded: bool


@dataclass
class CypherResult:
    """The result of `Bamboo.cypher`."""

    columns: List[str]
    rows: List[List[Any]]
    partitions: List[Dict[str, Any]]
    stats: Dict[str, Any]
    deduplicated: bool
    writes: bool

    def records(self) -> List[Dict[str, Any]]:
        """Rows as dicts keyed by column name."""
        return [dict(zip(self.columns, r)) for r in self.rows]

    @property
    def seq(self) -> int:
        """Highest sequence number in the result; pass it as `min_seq` to read your write."""
        return max((p.get("seq", 0) for p in self.partitions), default=0)


def _drop_none(d: Dict[str, Any]) -> Dict[str, Any]:
    return {k: v for k, v in d.items() if v is not None}


class Bamboo:
    """A client for one Bamboo server.

    `url` defaults to `BAMBOO_URL`, then `http://127.0.0.1:8080`; `token` to
    `BAMBOO_TOKEN`. Calls that are safe to repeat (reads, and writes with an
    idempotency key) are retried up to `retries` times on retryable errors.
    """

    def __init__(
        self,
        url: Optional[str] = None,
        token: Optional[str] = None,
        *,
        timeout: float = 30.0,
        retries: int = 2,
        backoff: float = 0.2,
    ):
        base = (url or os.environ.get("BAMBOO_URL") or DEFAULT_URL).strip().rstrip("/")
        if not base.startswith(("http://", "https://")):
            raise ValueError(f"url must start with http:// or https://, got {base!r}")
        self.url = base
        self.token = token if token is not None else os.environ.get("BAMBOO_TOKEN") or None
        self.timeout = timeout
        self.retries = max(0, retries)
        self.backoff = backoff

    def __repr__(self) -> str:
        return f"Bamboo(url={self.url!r}, token={'***' if self.token else None})"

    # -- transport ---------------------------------------------------------

    def _request(self, method: str, path: str, body: Any = None, *, retry: bool = True, raw: bool = False) -> Any:
        data = None if body is None else json.dumps(body).encode("utf-8")
        headers = {"accept": "application/json", "user-agent": f"bamboo-memory-python/{__version__}"}
        if data is not None:
            headers["content-type"] = "application/json"
        if self.token:
            headers["authorization"] = f"Bearer {self.token}"
        attempts = 1 + (self.retries if retry else 0)
        last: Optional[BambooError] = None
        for attempt in range(attempts):
            if attempt:
                time.sleep(self.backoff * (2 ** (attempt - 1)))
            req = urllib.request.Request(self.url + path, data=data, method=method, headers=headers)
            try:
                with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                    payload = resp.read()
                    return payload.decode("utf-8") if raw else json.loads(payload or b"null")
            except urllib.error.HTTPError as e:
                last = self._error(e)
            except (urllib.error.URLError, OSError) as e:
                reason = getattr(e, "reason", e)
                last = BambooError("UNAVAILABLE", f"cannot reach Bamboo at {self.url}: {reason}", True)
            if not last.retryable:
                break
        assert last is not None
        raise last

    @staticmethod
    def _error(e: "urllib.error.HTTPError") -> BambooError:
        try:
            err = json.loads(e.read() or b"{}").get("error", {})
        except (ValueError, AttributeError):
            err = {}
        code = err.get("code") or f"HTTP_{e.code}"
        retryable = bool(err.get("retryable", e.code in (429, 502, 503, 504)))
        return BambooError(code, err.get("message") or str(e.reason), retryable, e.code)

    # -- memory ------------------------------------------------------------

    def remember(
        self,
        text: str,
        *,
        about: Optional[Sequence[str]] = None,
        source: Optional[str] = None,
        visibility: Optional[str] = None,
        confidence: Optional[float] = None,
        valid_from: Optional[str] = None,
        supersedes: Optional[str] = None,
        partition: Optional[str] = None,
        idempotency_key: Optional[str] = None,
    ) -> Remembered:
        """Store one fact from text. Bamboo embeds it and links `about` entities and `source`.

        An idempotency key is generated when none is given, so retries never store it twice.
        """
        body = _drop_none(
            {
                "text": text,
                "about": list(about) if about else None,
                "source": source,
                "visibility": visibility,
                "confidence": confidence,
                "valid_from": valid_from,
                "supersedes": supersedes,
                "partition": partition,
                "idempotency_key": idempotency_key or f"sdk-{uuid.uuid4()}",
            }
        )
        r = self._request("POST", "/v1/remember", body)
        return Remembered(r["id"], r["partition"], int(r["seq"]), bool(r["deduplicated"]), bool(r["embedded"]))

    def recall(
        self,
        query: str,
        *,
        k: Optional[int] = None,
        token_budget: Optional[int] = None,
        hops: Optional[int] = None,
        as_of: Optional[str] = None,
        partitions: Optional[Sequence[str]] = None,
        vector: Optional[Sequence[float]] = None,
        min_seq: Optional[int] = None,
    ) -> Recall:
        """Recall what is relevant to `query`: a cited `<memory>` block plus the facts."""
        r = self._request("POST", "/v1/recall", self._recall_body(locals()))
        return Recall(r["context"], [Fact._from(f) for f in r["facts"]], int(r["tokens"]), r.get("partitions", []))

    def context(self, query: str, **options: Any) -> str:
        """Just the `<memory>` block for `query`, ready to paste into a prompt."""
        options["query"] = query
        body = self._recall_body(options)
        body["format"] = "text"
        return self._request("POST", "/v1/recall", body, raw=True)

    @staticmethod
    def _recall_body(o: Dict[str, Any]) -> Dict[str, Any]:
        return _drop_none(
            {
                "query": o["query"],
                "k": o.get("k"),
                "token_budget": o.get("token_budget"),
                "hops": o.get("hops"),
                "as_of": o.get("as_of"),
                "partitions": list(o["partitions"]) if o.get("partitions") else None,
                "vector": list(o["vector"]) if o.get("vector") else None,
                "min_seq": o.get("min_seq"),
            }
        )

    # -- general -----------------------------------------------------------

    def cypher(
        self,
        query: str,
        params: Optional[Dict[str, Any]] = None,
        *,
        partition: Optional[str] = None,
        partitions: Optional[Sequence[str]] = None,
        idempotency_key: Optional[str] = None,
        temporal: Optional[str] = None,
        as_of: Optional[str] = None,
        min_seq: Optional[int] = None,
    ) -> CypherResult:
        """Run one openCypher statement. Writes are retried only with an idempotency key."""
        body = _drop_none(
            {
                "query": query,
                "params": params or None,
                "partition": partition,
                "partitions": list(partitions) if partitions else None,
                "idempotency_key": idempotency_key,
                "temporal": temporal,
                "as_of": as_of,
                "min_seq": min_seq,
            }
        )
        # A write without a key could apply twice if a retry follows a lost reply.
        r = self._request("POST", "/v1/cypher", body, retry=idempotency_key is not None or _looks_read_only(query))
        return CypherResult(
            r["columns"], r["rows"], r.get("partitions", []), r.get("stats", {}), bool(r.get("deduplicated")), bool(r.get("writes"))
        )

    def health(self) -> Dict[str, Any]:
        """`{"status", "role", "partitions"}`."""
        return self._request("GET", "/v1/health")


_WRITE_WORDS = ("CREATE", "MERGE", "SET", "DELETE", "REMOVE", "DETACH", "INVALIDATE", "DROP")


def _looks_read_only(query: str) -> bool:
    upper = query.upper()
    return not any(w in upper for w in _WRITE_WORDS)
