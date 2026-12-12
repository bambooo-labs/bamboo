#!/usr/bin/env python3
"""Seed a running `bamboo serve` with a small demo company.

Creates six people with different roles, three teams, agent tokens for
each person, about a hundred memories across private, team and company
visibility, replaced facts with history, near-duplicates and
contradictions for the review queue, and a few suggested memories.

Standard library only (Python 3.10+). Talks to the server over its HTTP
API with an administrator token:

    python3 docs/demo/seed.py --url http://127.0.0.1:8080 --token "$ADMIN_TOKEN"

The token can also come from BAMBOO_TOKEN, the URL from BAMBOO_URL; or
sign in as an administrator person with --admin-user.
Passwords are generated at random and printed once; nothing is written to
disk unless --save is given. Running it twice against the same server is
refused, because the demo people already exist.
"""

from __future__ import annotations

import argparse
import datetime as dt
import getpass
import hashlib
import json
import math
import os
import re
import secrets
import string
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass, field

# ---------------------------------------------------------------------------
# The company
# ---------------------------------------------------------------------------

TEAMS = ["platform", "payments", "support"]


@dataclass
class Person:
    username: str
    name: str
    role: str  # admin | member | read-only | auditor
    teams: list[str]
    company: bool
    title: str
    agents: list[str]  # agent token names, issued as <username>.<agent>
    password: str = ""
    tokens: dict[str, str] = field(default_factory=dict)

    @property
    def agent_token(self) -> str:
        """The token this person's first agent writes with."""
        return self.tokens[self.agents[0]]


PEOPLE = [
    Person("maya", "Maya Chen", "admin", ["platform"], True,
           "Platform lead, administrator", ["claude-code", "cursor"]),
    Person("omar", "Omar Haddad", "admin", ["payments"], True,
           "Payments lead, administrator", ["claude-code"]),
    Person("lena", "Lena Vogel", "member", ["platform"], True,
           "Platform engineer", ["claude-code", "chatgpt"]),
    Person("sam", "Sam Okafor", "member", ["payments", "support"], True,
           "Payments engineer, on the support rota", ["cursor"]),
    Person("riya", "Riya Patel", "read-only", ["support"], True,
           "Support analyst (read-only)", ["claude-desktop"]),
    Person("theo", "Theo Laurent", "auditor", [], False,
           "Security auditor", ["audit-script"]),
]

# Plain memories: (author, visibility, text, about, source).
# "team" means the author's first team.
MEMORIES: list[tuple[str, str, str, list[str], str]] = [
    # --- company-wide -----------------------------------------------------
    ("maya", "company", "Production deploys are frozen from 20 December to 3 January; only incident fixes ship in that window.", ["deploy freeze"], "https://wiki.example.com/eng/freeze"),
    ("maya", "company", "All services log in JSON to the central log pipeline; plain-text logs are dropped at ingest.", ["logging"], "https://wiki.example.com/eng/logging"),
    ("maya", "company", "Incidents are declared in the #incident channel and get a commander within 10 minutes.", ["incident process"], "https://wiki.example.com/eng/incidents"),
    ("maya", "company", "Every incident with customer impact gets a blameless postmortem within five working days.", ["incident process", "postmortem"], "https://wiki.example.com/eng/incidents"),
    ("maya", "company", "The engineering all-hands is on the first Thursday of every month at 16:00 CET.", ["all-hands"], "https://calendar.example.com/eng"),
    ("maya", "company", "Architecture decisions are recorded as ADRs in the docs/adr folder of each repository.", ["adr"], "https://wiki.example.com/eng/adr"),
    ("maya", "company", "The status page is status.example.com and is updated by the incident commander.", ["status page", "incident process"], "https://wiki.example.com/eng/incidents"),
    ("omar", "company", "Customer card data never leaves the payments VPC; other teams use tokenised references.", ["pci", "payments-api"], "https://wiki.example.com/payments/pci"),
    ("omar", "company", "The payments team owns checkout, refunds, payouts and the ledger service.", ["payments team"], "https://wiki.example.com/teams/payments"),
    ("omar", "company", "Questions about invoices go to the payments team in #payments-help, not to support.", ["invoices", "payments team"], "https://wiki.example.com/teams/payments"),
    ("lena", "company", "Service dashboards live in Grafana under the folder named after the owning team.", ["grafana", "dashboards"], "https://wiki.example.com/eng/observability"),
    ("lena", "company", "New services start from the service template repository, which sets up CI, logging and alerts.", ["service template"], "https://git.example.com/platform/service-template"),
    ("lena", "company", "Secrets are stored in Vault; services read them at start-up through the sidecar.", ["vault", "secrets"], "https://wiki.example.com/platform/vault"),
    ("sam", "company", "Support hours are 07:00 to 22:00 CET on weekdays and 09:00 to 17:00 CET at weekends.", ["support hours"], "https://wiki.example.com/support/hours"),
    ("sam", "company", "Customer-facing incident updates are written by support and reviewed by the incident commander.", ["incident process", "support team"], "https://wiki.example.com/support/incidents"),
    ("sam", "company", "The public API changelog is published every Tuesday at docs.example.com/changelog.", ["api changelog"], "https://docs.example.com/changelog"),
    ("omar", "company", "Quarterly business reviews with the top 20 merchants are run by the payments lead.", ["merchants", "qbr"], "https://wiki.example.com/payments/qbr"),
    ("maya", "company", "Kubernetes clusters run in eu-west-1 (primary) and eu-central-1 (disaster recovery).", ["kubernetes", "regions"], "https://wiki.example.com/platform/clusters"),
    ("lena", "company", "Feature flags are created in the flags service and must name an owner and an expiry date.", ["feature flags"], "https://wiki.example.com/platform/flags"),
    ("sam", "company", "The customer satisfaction survey goes out 24 hours after a ticket is closed.", ["csat", "support team"], "https://wiki.example.com/support/csat"),
    # --- team:platform ----------------------------------------------------
    ("maya", "team", "The platform on-call rotation is Maya, Lena and two contractors, one week each.", ["platform on-call"], "https://pager.example.com/platform"),
    ("maya", "team", "Cluster upgrades happen on the second Wednesday of each month, staging first, production a week later.", ["kubernetes", "upgrades"], "https://wiki.example.com/platform/upgrades"),
    ("maya", "team", "The platform team budget for cloud spend is reviewed monthly against the forecast sheet.", ["cloud spend"], "https://sheets.example.com/platform-spend"),
    ("maya", "team", "Terraform state for production lives in the platform-tfstate bucket with object lock enabled.", ["terraform"], "https://git.example.com/platform/infra"),
    ("maya", "team", "Node pools use spot instances for batch workloads and on-demand instances for APIs.", ["kubernetes", "cost"], "https://wiki.example.com/platform/nodes"),
    ("lena", "team", "The ingress controller is ingress-nginx, pinned to version 1.11 until the Gateway API migration.", ["ingress"], "https://git.example.com/platform/infra/pull/412"),
    ("lena", "team", "Prometheus keeps 15 days of metrics; long-term metrics go to the Thanos store.", ["prometheus", "thanos"], "https://wiki.example.com/platform/metrics"),
    ("lena", "team", "The CI runners autoscale between 4 and 40 machines based on the queue length.", ["ci runners"], "https://git.example.com/platform/runners"),
    ("lena", "team", "Base images are rebuilt every night and scanned for CVEs before they are published.", ["base images", "security"], "https://git.example.com/platform/images"),
    ("lena", "team", "The service mesh adds mutual TLS between all pods in the production namespaces.", ["service mesh", "mtls"], "https://wiki.example.com/platform/mesh"),
    ("lena", "team", "Backups of the production databases are restored into a scratch cluster every Sunday to test them.", ["backups", "postgres"], "https://wiki.example.com/platform/backups"),
    ("lena", "team", "The DNS for internal services is managed by external-dns from Kubernetes annotations.", ["dns"], "https://wiki.example.com/platform/dns"),
    ("maya", "team", "Runbooks for every page-worthy alert live in the runbooks repository, linked from the alert.", ["runbooks", "alerts"], "https://git.example.com/platform/runbooks"),
    ("maya", "team", "Staging is rebuilt from scratch every Friday night to catch configuration drift.", ["staging"], "https://wiki.example.com/platform/staging"),
    ("lena", "team", "The log pipeline drops debug-level logs from production after 3 days.", ["logging"], "https://wiki.example.com/eng/logging"),
    # --- team:payments ----------------------------------------------------
    ("omar", "team", "The ledger service is the source of truth for balances; checkout never writes balances itself.", ["ledger", "checkout"], "https://wiki.example.com/payments/ledger"),
    ("omar", "team", "Payouts to merchants run daily at 06:00 UTC and settle in one to two business days.", ["payouts"], "https://wiki.example.com/payments/payouts"),
    ("omar", "team", "The payments on-call rotation is Omar and Sam, alternating weeks, with the platform team as backup.", ["payments on-call"], "https://pager.example.com/payments"),
    ("omar", "team", "Chargebacks are answered within 7 days with evidence from the order and delivery records.", ["chargebacks"], "https://wiki.example.com/payments/chargebacks"),
    ("omar", "team", "The card processor sandbox resets every night; test cards are listed in the payments wiki.", ["sandbox", "card processor"], "https://wiki.example.com/payments/sandbox"),
    ("omar", "team", "Currency conversion uses the rates published at 16:00 CET by the central bank feed.", ["currency conversion"], "https://wiki.example.com/payments/fx"),
    ("sam", "team", "Idempotency keys on the payments API are kept for 24 hours; retries after that create a new charge.", ["payments-api", "idempotency"], "https://docs.example.com/api/idempotency"),
    ("sam", "team", "Failed payout batches are retried three times, then raised to the payments on-call.", ["payouts"], "https://wiki.example.com/payments/payouts"),
    ("sam", "team", "The checkout service calls fraud scoring before authorising any card payment over 50 EUR.", ["checkout", "fraud"], "https://wiki.example.com/payments/fraud"),
    ("sam", "team", "Reconciliation with the card processor runs every morning and flags mismatches in #payments-recon.", ["reconciliation"], "https://wiki.example.com/payments/recon"),
    ("sam", "team", "Merchant onboarding needs a KYC check that usually takes two business days.", ["merchant onboarding", "kyc"], "https://wiki.example.com/payments/kyc"),
    ("omar", "team", "Database migrations on the ledger need a second reviewer from the payments team.", ["ledger", "migrations"], "https://wiki.example.com/payments/ledger"),
    ("sam", "team", "The payments API returns 409 when the same idempotency key is reused with a different body.", ["payments-api", "idempotency"], "https://docs.example.com/api/idempotency"),
    ("omar", "team", "Refund requests over 30 days old go through the manual refunds queue.", ["refunds"], "https://wiki.example.com/payments/refunds"),
    ("sam", "team", "Webhook deliveries to merchants are retried with exponential backoff for up to 72 hours.", ["webhooks"], "https://docs.example.com/api/webhooks"),
    # --- team:support -----------------------------------------------------
    ("sam", "team2", "Tickets tagged billing are routed to the payments team after the first reply.", ["ticket routing", "billing"], "https://wiki.example.com/support/routing"),
    ("sam", "team2", "The support macros for refunds were updated to link to the new refund policy page.", ["macros", "refunds"], "https://wiki.example.com/support/macros"),
    ("sam", "team2", "Enterprise customers have a named support contact and a shared Slack channel.", ["enterprise support"], "https://wiki.example.com/support/enterprise"),
    ("sam", "team2", "Tickets without a customer reply for 5 days are closed automatically with a follow-up email.", ["ticket lifecycle"], "https://wiki.example.com/support/lifecycle"),
    ("sam", "team2", "The support knowledge base is reviewed every quarter; outdated articles are archived.", ["knowledge base"], "https://wiki.example.com/support/kb"),
    ("sam", "team2", "Escalations to engineering go through a Jira ticket in the ESC project, never a direct message.", ["escalations"], "https://wiki.example.com/support/escalations"),
    ("sam", "team2", "The most common ticket topic last quarter was password resets, followed by invoice questions.", ["ticket topics"], "https://reports.example.com/support/q3"),
    ("sam", "team2", "Phone support is only offered to enterprise customers.", ["phone support", "enterprise support"], "https://wiki.example.com/support/enterprise"),
    ("sam", "team2", "Refunds approved by support are paid back to the original card within 5 business days.", ["refund policy"], "https://wiki.example.com/support/refunds"),
    # --- private ----------------------------------------------------------
    ("maya", "private", "I want to propose moving the staging cluster to arm64 nodes to cut costs.", ["staging", "cost"], "notes://maya"),
    ("maya", "private", "Remember to ask finance about the reserved-instance renewal before February.", ["cloud spend"], "notes://maya"),
    ("maya", "private", "Draft agenda for the platform offsite: mesh rollout, on-call load, Gateway API.", ["offsite"], "notes://maya"),
    ("maya", "private", "My preferred format for design reviews is a one-page doc sent a day in advance.", ["design reviews"], "notes://maya"),
    ("maya", "private", "Check whether the Thanos compactor is keeping up after the retention change.", ["thanos"], "notes://maya"),
    ("omar", "private", "Prepare the payouts latency numbers for the next merchant review.", ["payouts", "qbr"], "notes://omar"),
    ("omar", "private", "Idea: let merchants choose weekly payouts to reduce transfer fees.", ["payouts"], "notes://omar"),
    ("omar", "private", "Follow up with the card processor about the new 3-D Secure exemption rules.", ["card processor", "3ds"], "notes://omar"),
    ("omar", "private", "I prefer code reviews on the ledger to include a test that replays real transactions.", ["ledger", "code review"], "notes://omar"),
    ("lena", "private", "My local kind cluster needs at least 8 GB of memory for the full mesh setup.", ["service mesh", "local setup"], "notes://lena"),
    ("lena", "private", "TODO: write the ADR for replacing ingress-nginx with the Gateway API.", ["ingress", "adr"], "notes://lena"),
    ("lena", "private", "The flaky integration test is in the runners repo, test_scale_down; it times out under load.", ["ci runners", "flaky tests"], "notes://lena"),
    ("lena", "private", "Use make dev-up in the service template repository to start everything locally.", ["service template", "local setup"], "notes://lena"),
    ("lena", "private", "I keep a scratch namespace called lena-sandbox in staging for experiments.", ["staging"], "notes://lena"),
    ("lena", "private", "Ask Maya whether the CI runner budget can grow for the end-of-year release.", ["ci runners", "cloud spend"], "notes://lena"),
    ("sam", "private", "The merchant with the most chargebacks this month is in the travel sector; review their evidence pack.", ["chargebacks"], "notes://sam"),
    ("sam", "private", "My shortcut for the reconciliation report is the saved query recon-daily in the BI tool.", ["reconciliation"], "notes://sam"),
    ("sam", "private", "Support shift swap with a colleague next Thursday; I cover the evening.", ["support rota"], "notes://sam"),
    ("sam", "private", "I want to write a macro for the most common invoice question about VAT numbers.", ["macros", "invoices"], "notes://sam"),
    ("sam", "private", "Try the new webhook replay tool on the sandbox before showing it to merchants.", ["webhooks", "sandbox"], "notes://sam"),
]

# Facts that change over time: each chain is written oldest first, every
# later version superseding the one before, with valid_from in the past.
# (author, visibility, about, source, [(days ago, text), ...])
CHAINS: list[tuple[str, str, list[str], str, list[tuple[int, str]]]] = [
    ("omar", "team", ["payments-api", "webhooks"], "https://git.example.com/payments/api/pull/88", [
        (120, "The payments-api webhook timeout is 10 seconds."),
        (60, "The payments-api webhook timeout is 20 seconds."),
        (14, "The payments-api webhook timeout is 30 seconds."),
    ]),
    ("maya", "company", ["on-call handover"], "https://wiki.example.com/eng/on-call", [
        (90, "On-call handover happens every Monday at 09:00 CET."),
        (21, "On-call handover happens every Tuesday at 10:00 CET."),
    ]),
    ("lena", "team", ["postgres"], "https://wiki.example.com/platform/postgres", [
        (200, "Production Postgres runs version 14."),
        (45, "Production Postgres runs version 16 after the November upgrade."),
    ]),
    ("sam", "team2", ["support sla"], "https://wiki.example.com/support/sla", [
        (150, "The first-response target for urgent tickets is 4 hours."),
        (30, "The first-response target for urgent tickets is 1 hour."),
    ]),
    ("lena", "private", ["local setup"], "notes://lena", [
        (40, "My laptop runs the platform tools with Docker Desktop."),
        (5, "My laptop runs the platform tools with Colima instead of Docker Desktop."),
    ]),
]

# Pairs for the review queue. Each pair shares a scope (and an owner when
# private), so consolidation compares them.
# (author, visibility, about, source, text, kind)
REVIEW: list[tuple[str, str, list[str], str, str, str]] = [
    # near-duplicates (SAME_AS) and an exact repeat (supersede)
    ("lena", "team", ["deploy pipeline"], "https://wiki.example.com/platform/deploys",
     "The deploy pipeline runs the integration tests before every production release.", "duplicate"),
    ("maya", "team", ["deploy pipeline"], "https://wiki.example.com/platform/deploys",
     "The deploy pipeline runs integration tests before every production release.", "duplicate"),
    ("sam", "team2", ["refund policy"], "https://wiki.example.com/support/refunds",
     "Customers can request a full refund within 14 days of purchase.", "duplicate"),
    ("sam", "team2", ["refund policy"], "https://wiki.example.com/support/refunds",
     "Customers can request a full refund within 14 days of their purchase.", "duplicate"),
    ("maya", "company", ["code review"], "https://wiki.example.com/eng/reviews",
     "Every pull request needs one approving review before it is merged.", "repeat"),
    ("lena", "company", ["code review"], "https://wiki.example.com/eng/reviews",
     "Every pull request needs one approving review before it is merged!", "repeat"),
    # contradictions (CONFLICTS_WITH)
    ("omar", "team", ["payments-api", "rate limits"], "https://wiki.example.com/payments/limits",
     "The payments-api rate limit is 100 requests per second per merchant.", "conflict"),
    ("sam", "team", ["payments-api", "rate limits"], "https://docs.example.com/api/limits",
     "The payments-api rate limit is 250 requests per second per merchant.", "conflict"),
    ("maya", "team", ["staging"], "https://wiki.example.com/platform/staging",
     "Staging uses anonymised copies of production data.", "conflict"),
    ("lena", "team", ["staging"], "https://wiki.example.com/platform/staging",
     "Staging never uses anonymised copies of production data.", "conflict"),
]

# Shares of private notes: (owner, note, shared with, "read" | "edit").
SHARES = [
    ("lena", "Use make dev-up in the service template repository to start everything locally.", "sam", "read"),
    ("lena", "TODO: write the ADR for replacing ingress-nginx with the Gateway API.", "maya", "edit"),
    ("maya", "Draft agenda for the platform offsite: mesh rollout, on-call load, Gateway API.", "lena", "edit"),
    ("omar", "Prepare the payouts latency numbers for the next merchant review.", "sam", "read"),
]

# A restricted memory: found by no search, read by id only, every read logged.
RESTRICTED = ("omar", "Merchant 4471 is under a fraud investigation; hold their payouts and do not contact them.",
              ["fraud", "payouts"], "notes://omar", "sam")

# Company facts that other people confirm are still true.
CONFIRMATIONS = {
    "Production deploys are frozen from 20 December to 3 January; only incident fixes ship in that window.":
        ["omar", "lena", "sam"],
    "Incidents are declared in the #incident channel and get a commander within 10 minutes.":
        ["lena", "sam"],
    "Secrets are stored in Vault; services read them at start-up through the sidecar.":
        ["maya", "omar"],
}

# Written without a visibility: company-wide when organisation mode is on.
ORG_DEFAULT = [
    ("maya", "The company holiday calendar is in the HR portal under Time off.", ["holidays"], "https://wiki.example.com/company/holidays"),
    ("omar", "Expense reports are due by the fifth working day of each month.", ["expenses"], "https://wiki.example.com/company/expenses"),
]

# Held for a person to approve (shown under Review in the console).
SUGGESTIONS = {
    "maya": [
        "The Gateway API migration should start with the internal services.",
        "Cluster autoscaler logs are in the kube-system namespace.",
    ],
}

# ---------------------------------------------------------------------------
# HTTP
# ---------------------------------------------------------------------------


class ApiError(Exception):
    def __init__(self, status: int, code: str, message: str):
        super().__init__(f"{status} {code}: {message}")
        self.status, self.code, self.message = status, code, message


class Client:
    def __init__(self, base: str, bearer: str | None):
        self.base = base.rstrip("/")
        self.bearer = bearer

    def call(self, method: str, path: str, body: object | None = None,
             headers: dict[str, str] | None = None) -> tuple[object, dict[str, str]]:
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=data, method=method)
        req.add_header("Accept", "application/json")
        if data is not None:
            req.add_header("Content-Type", "application/json")
        if self.bearer:
            req.add_header("Authorization", f"Bearer {self.bearer}")
        for k, v in (headers or {}).items():
            req.add_header(k, v)
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                raw = r.read()
                hdrs = {k.lower(): v for k, v in r.headers.items()}
                return (json.loads(raw) if raw else None), hdrs
        except urllib.error.HTTPError as e:
            raw = e.read()
            try:
                err = json.loads(raw)["error"]
                raise ApiError(e.code, err.get("code", "?"), err.get("message", "")) from None
            except (ValueError, KeyError, TypeError):
                raise ApiError(e.code, "HTTP", raw.decode(errors="replace")[:200]) from None
        except urllib.error.URLError as e:
            sys.exit(f"cannot reach Bamboo at {self.base}: {e.reason}")

    def get(self, path: str) -> object:
        return self.call("GET", path)[0]

    def post(self, path: str, body: object) -> object:
        return self.call("POST", path, body)[0]

    def cypher(self, query: str, params: dict | None = None, **extra) -> dict:
        body = {"query": query, "params": params or {}}
        body.update(extra)
        return self.post("/v1/cypher", body)  # type: ignore[return-value]


def login(base: str, username: str, password: str) -> Client:
    """Sign in with a password; returns a client that uses the session."""
    anon = Client(base, None)
    _, hdrs = anon.call("POST", "/v1/auth/login", {"username": username, "password": password})
    m = re.search(r"bamboo_session=([^;]+)", hdrs.get("set-cookie", ""))
    if not m:
        sys.exit(f"sign-in for {username} returned no session")
    return Client(base, m.group(1))


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

DIMS = 768


def word_vector(text: str, dims: int = DIMS) -> list[float]:
    """A bag-of-words vector (hashed words), so texts that share most words
    point the same way. Used only when the server has no embedding model,
    so that consolidation can compare the review pairs."""
    v = [0.0] * dims
    for w in re.findall(r"[a-z0-9]+", text.lower()):
        h = int.from_bytes(hashlib.sha256(w.encode()).digest()[:8], "little")
        v[h % dims] += 1.0 if h & (1 << 40) == 0 else -1.0
    n = math.sqrt(sum(x * x for x in v)) or 1.0
    return [x / n for x in v]


def password() -> str:
    alphabet = string.ascii_letters + string.digits
    return "-".join("".join(secrets.choice(alphabet) for _ in range(6)) for _ in range(3))


def visibility(p: Person, vis: str) -> str:
    if vis == "team":
        return f"team:{p.teams[0]}"
    if vis == "team2":
        return f"team:{p.teams[1]}"
    return vis


def iso(days_ago: int) -> str:
    t = dt.datetime.now(dt.timezone.utc) - dt.timedelta(days=days_ago)
    return t.replace(microsecond=0).isoformat().replace("+00:00", "Z")


def step(msg: str) -> None:
    print(f"==> {msg}", flush=True)


# ---------------------------------------------------------------------------
# Seeding steps
# ---------------------------------------------------------------------------


def check_fresh(admin: Client) -> None:
    try:
        me = admin.get("/v1/auth/me")
    except ApiError as e:
        sys.exit(f"the token was refused ({e}); pass an administrator token with --token")
    if not (isinstance(me, dict) and me.get("admin")):
        sys.exit("this needs an administrator token "
                 "(make one with: bamboo token create demo-admin --admin)")
    try:
        users = admin.get("/v1/admin/users")
    except ApiError as e:
        if e.status == 409:
            sys.exit(f"this server cannot store people ({e.message})")
        raise
    existing = {u["username"] for u in users.get("users", [])}  # type: ignore[union-attr]
    taken = sorted(existing & {p.username for p in PEOPLE})
    if taken:
        sys.exit(
            "refusing to seed: the demo people already exist on this server "
            f"({', '.join(taken)}).\nStart a fresh server on an empty folder to seed again."
        )


def create_teams(admin: Client) -> None:
    step("teams: " + ", ".join(TEAMS))
    for t in TEAMS:
        admin.cypher("CALL org.setTeam($t, null) YIELD team RETURN team", {"t": t})


def create_people(admin: Client) -> None:
    step("people: " + ", ".join(f"{p.username} ({p.role})" for p in PEOPLE))
    for p in PEOPLE:
        p.password = password()
        admin.post("/v1/admin/users", {
            "username": p.username, "display_name": p.name, "role": p.role,
            "teams": p.teams, "company": p.company, "password": p.password,
        })
        for t in p.teams:
            admin.cypher("CALL org.addMember($p, $t) YIELD changed RETURN changed",
                         {"p": p.username, "t": t})


def create_agent_tokens(base: str) -> None:
    step("agent tokens (each person signs in and issues their own)")
    for p in PEOPLE:
        session = login(base, p.username, p.password)
        for agent in p.agents:
            r = session.post("/v1/me/tokens", {"name": agent})
            p.tokens[agent] = r["token"]  # type: ignore[index]
        session.call("POST", "/v1/auth/logout", {})


class Writer:
    """Writes memories as each person, through their own agent token."""

    def __init__(self, base: str, people: dict[str, Person]):
        self.people = people
        self.clients = {u: Client(base, p.agent_token) for u, p in people.items()
                        if p.role in ("admin", "member")}
        self.count = 0
        self.ids: dict[str, str] = {}
        self.vectors_needed: bool | None = None

    def remember(self, author: str, vis: str | None, text: str, about: list[str], source: str,
                 valid_from: str | None = None, supersedes: str | None = None,
                 vector: bool = False) -> str:
        p = self.people[author]
        body = {"text": text, "about": about, "source": source,
                "idempotency_key": "demo-" + hashlib.sha256(
                    f"{author}|{vis}|{text}".encode()).hexdigest()[:32]}
        if vis is not None:
            body["visibility"] = visibility(p, vis)
        if valid_from:
            body["valid_from"] = valid_from
        if supersedes:
            body["supersedes"] = supersedes
        c = self.clients[author]
        r = c.post("/v1/remember", body)
        self.count += 1
        fid = r["id"]  # type: ignore[index]
        self.ids[text] = fid
        if vector and not r.get("embedded"):  # type: ignore[union-attr]
            self.vectors_needed = True
            c.cypher("MATCH (f:Fact) WHERE id(f) = $id SET f.embedding = $v",
                     {"id": fid, "v": word_vector(text)})
        return fid


def seed_memories(w: Writer) -> None:
    step(f"{len(MEMORIES)} memories")
    for author, vis, text, about, source in MEMORIES:
        w.remember(author, vis, text, about, source)


def seed_history(w: Writer) -> list[str]:
    step(f"{len(CHAINS)} facts that changed over time (memory.invalidate through supersedes)")
    current = []
    for author, vis, about, source, versions in CHAINS:
        prev = None
        for days, text in versions:
            prev = w.remember(author, vis, text, about, source, valid_from=iso(days), supersedes=prev)
        current.append(prev)
    return current


def seed_review(w: Writer) -> None:
    step(f"{len(REVIEW)} memories for the review queue (near-duplicates and contradictions)")
    for author, vis, about, source, text, _ in REVIEW:
        w.remember(author, vis, text, about, source, vector=True)


def consolidate(admin: Client) -> list[dict]:
    try:
        r = admin.cypher("CALL memory.consolidate({}) YIELD action, kept, other, similarity, reason "
                         "RETURN action, kept, other, similarity, reason")
    except ApiError as e:
        if e.code == "CONFIG":
            print("    consolidation is off on this server; start it with docs/demo/bamboo.toml "
                  "to fill the review queue")
            return []
        raise
    cols = r["columns"]
    rows = [dict(zip(cols, row)) for row in r["rows"]]
    counts: dict[str, int] = {}
    for row in rows:
        counts[row["action"]] = counts.get(row["action"], 0) + 1
    step("consolidation: " + (", ".join(f"{n} {a}" for a, n in sorted(counts.items())) or "nothing found"))
    return rows


def seed_suggestions(base: str, people: dict[str, Person]) -> None:
    for author, texts in SUGGESTIONS.items():
        c = Client(base, people[author].agent_token)
        try:
            c.post("/v1/suggestions", {"suggestions": [{"text": t} for t in texts]})
        except ApiError as e:
            if e.code == "CONFIG":
                print("    suggestions are off on this server; skipped")
                return
            raise
        step(f"{len(texts)} suggested memories waiting for {author} to approve")


def seed_sharing(w: Writer) -> None:
    """Shares private notes with named people, and marks one memory restricted."""
    for owner, text, who, right in SHARES:
        w.clients[owner].cypher("CALL memory.share($id, $p, $r) YIELD changed RETURN changed",
                                {"id": w.ids[text], "p": who, "r": right})
    owner, text, about, source, reader = RESTRICTED
    fid = w.remember(owner, "private", text, about, source)
    c = w.clients[owner]
    c.cypher("CALL memory.share($id, $p, 'read') YIELD changed RETURN changed", {"id": fid, "p": reader})
    c.cypher("CALL memory.restrict($id, true) YIELD restricted RETURN restricted", {"id": fid})
    # The reader opens it by id: that read is logged as `restricted_view`.
    w.clients[reader].cypher("MATCH (f:Fact) WHERE id(f) = $id RETURN f.text", {"id": fid})
    step(f"{len(SHARES)} shares ({sum(r == 'edit' for *_, r in SHARES)} can edit), "
         f"1 restricted memory shared with {reader}")


def seed_confirmations(w: Writer) -> None:
    """Other people confirm that some company facts are still true."""
    for text, people in CONFIRMATIONS.items():
        for who in people:
            w.clients[who].cypher("CALL memory.confirm($id) YIELD confirmations RETURN confirmations",
                                  {"id": w.ids[text]})
    step(f"{len(CONFIRMATIONS)} company facts confirmed by several people")


def seed_organisation(w: Writer) -> None:
    """Memories written without a visibility: company-wide in organisation mode."""
    vis = set()
    for author, text, about, source in ORG_DEFAULT:
        fid = w.remember(author, None, text, about, source)
        r = w.clients[author].cypher("MATCH (f:Fact) WHERE id(f) = $id RETURN f.visibility", {"id": fid})
        vis.add(r["rows"][0][0])
    step(f"{len(ORG_DEFAULT)} memories with no visibility given: stored as {', '.join(sorted(vis))}")


def seed_audit_events(base: str) -> None:
    """A mistyped password, so the Audit dashboard has a failed sign-in."""
    try:
        login(base, "riya", "not-the-right-password")
    except ApiError as e:
        if e.status != 401:
            raise
    step("audit: sign-ins, token and people changes, shares, one failed sign-in")


# ---------------------------------------------------------------------------


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--url", default=os.environ.get("BAMBOO_URL", "http://127.0.0.1:8080"))
    ap.add_argument("--token", default=os.environ.get("BAMBOO_TOKEN"),
                    help="administrator token (default: BAMBOO_TOKEN)")
    ap.add_argument("--admin-user", metavar="NAME",
                    help="sign in as this administrator person instead of using a token "
                         "(password from BAMBOO_PASSWORD, or asked for)")
    ap.add_argument("--save", metavar="FILE",
                    help="also write the passwords and tokens to FILE (mode 0600) as shell variables")
    ap.add_argument("--no-consolidate", action="store_true",
                    help="leave the near-duplicates for a consolidation run from the console")
    a = ap.parse_args()
    if a.admin_user:
        pw = os.environ.get("BAMBOO_PASSWORD") or getpass.getpass(f"Password for {a.admin_user}: ")
        try:
            admin = login(a.url, a.admin_user, pw)
        except ApiError as e:
            sys.exit(f"sign-in as {a.admin_user} failed ({e.code}: {e.message})")
    elif a.token:
        admin = Client(a.url, a.token)
    else:
        sys.exit("pass an administrator token with --token or BAMBOO_TOKEN "
                 "(make one with: bamboo token create demo-admin --admin), "
                 "or an administrator person with --admin-user")
    try:
        check_fresh(admin)
        create_teams(admin)
        create_people(admin)
        create_agent_tokens(a.url)
        people = {p.username: p for p in PEOPLE}
        w = Writer(a.url, people)
        seed_memories(w)
        seed_history(w)
        seed_review(w)
        if w.vectors_needed:
            print("    no embedding model on the server: the review memories got word-count vectors")
        seed_suggestions(a.url, people)
        seed_sharing(w)
        seed_confirmations(w)
        seed_organisation(w)
        seed_audit_events(a.url)
        if not a.no_consolidate:
            consolidate(admin)
    except ApiError as e:
        sys.exit(f"seeding failed: {e}\nStart a fresh server on an empty data folder and run the script again.")

    print(f"\nDone: {w.count} memories written.\n")
    print("Sign in at " + a.url.rstrip("/") + "/admin (passwords are shown only now):\n")
    print(f"  {'user':<6} {'role':<10} {'teams':<18} password")
    for p in PEOPLE:
        print(f"  {p.username:<6} {p.role:<10} {','.join(p.teams) or '-':<18} {p.password}")
    print("\nAgent tokens (each acts as its person, never wider):\n")
    for p in PEOPLE:
        for agent, tok in p.tokens.items():
            print(f"  {p.username + '.' + agent:<20} {tok}")
    if a.save:
        fd = os.open(a.save, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write("# Bamboo demo credentials. Keep private; delete with the demo data.\n")
            for p in PEOPLE:
                u = p.username.upper()
                f.write(f"{u}_PASSWORD='{p.password}'\n")
                f.write(f"{u}_TOKEN='{p.agent_token}'\n")
        print(f"\nSaved as shell variables in {a.save} (MAYA_TOKEN, RIYA_PASSWORD, ...).")


if __name__ == "__main__":
    main()
