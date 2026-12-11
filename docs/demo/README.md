# Team demo

A small company in Bamboo: six people with different roles, three teams, agent tokens, about a hundred memories, facts that changed over time, and a review queue. Everything below runs on one machine against a fresh `bamboo serve`; it takes about five minutes.

## 1. Start a fresh server

```bash
export BAMBOO_STORAGE_URL="file://$(mktemp -d)"     # an empty folder; delete it to start over
ADMIN_TOKEN=$(bamboo token create demo-admin --admin)
bamboo serve --config docs/demo/bamboo.toml > serve.log 2>&1 &
```

[`bamboo.toml`](bamboo.toml) turns anonymous access off and turns on consolidation and suggested memories. Run the commands from the repository root (or point `--config` at the file). Without an installed `bamboo`, use `cargo run --release -p bamboo-cli --` in its place.

## 2. Seed the company

```bash
python3 docs/demo/seed.py --token "$ADMIN_TOKEN" --save demo.env
. ./demo.env        # MAYA_PASSWORD, MAYA_TOKEN, LENA_TOKEN, ...
```

The script (Python 3.10+, standard library only) talks to the HTTP API and prints each person's password and agent tokens. Passwords are random and shown only then; `--save` also writes them to a file (mode 0600) so the commands below can use them. To seed as an administrator person instead of a token: `bamboo user add boss --role admin` before starting the server, then `seed.py --admin-user boss`.

| Person | Role | Teams | Agent tokens |
|---|---|---|---|
| `maya` Maya Chen | admin | platform | `maya.claude-code`, `maya.cursor` |
| `omar` Omar Haddad | admin | payments | `omar.claude-code` |
| `lena` Lena Vogel | member | platform | `lena.claude-code`, `lena.chatgpt` |
| `sam` Sam Okafor | member | payments, support | `sam.cursor` |
| `riya` Riya Patel | read-only | support | `riya.claude-desktop` |
| `theo` Theo Laurent | auditor | none | `theo.audit-script` |

Everyone except Theo has company scope. Each person signs in and issues their own agent tokens (`/v1/me/tokens`), so a token acts as its person and is never wider; an administrator's agent token is not an administrator token. Maya, Omar, Lena and Sam write memories through their first token:

* 79 memories: 20 for the company, 15 each for platform and payments, 9 for support and 20 private notes;
* 5 facts that changed over time, written with `supersedes` (which calls `memory.invalidate`) and dated in the past, 11 versions in all; the payments webhook timeout went from 10 to 20 to 30 seconds;
* 10 memories for the review queue: two near-duplicate pairs, one exact repeat and two contradictions. Without an embedding model, the script gives these ten simple word-count vectors so that consolidation can compare them;
* two suggested memories waiting for Maya.

It then runs `memory.consolidate` once: 2 conflicts flagged, 2 near-duplicate pairs linked `SAME_AS`, 1 repeat superseded. Running the script a second time is refused, because the people already exist.

## 3. The console, as each person

Open <http://127.0.0.1:8080/admin> and sign in with a username and password.

* **Maya and Omar** (admin) see every page. Administrators read every scope, so *Memories* lists all 93 current memories, private notes included, with their owners. *People* shows the six people with their roles and teams, *Access* the nine tokens (eight agent tokens and `demo-admin`).
* **Lena, Sam, Riya and Theo** are signed in but get *This console is for administrators.* What they can read is what their agents read, in the next step.

## 4. Recall as different people

```bash
BAMBOO_TOKEN=$SAM_TOKEN  bamboo recall "webhook timeout"   # 30 seconds: payments is Sam's team
BAMBOO_TOKEN=$LENA_TOKEN bamboo recall "webhook timeout"   # nothing: Lena is on platform
BAMBOO_TOKEN=$RIYA_TOKEN bamboo recall "refunds"           # support and company facts, not team:payments
BAMBOO_TOKEN=$OMAR_TOKEN bamboo recall "refunds"           # payments and company facts, not team:support
```

Only the current version of a changed fact comes back, and of a `SAME_AS` pair only one. Each person also recalls their own private notes and nobody else's (try `"staging"` as Lena and as Maya).

```bash
BAMBOO_TOKEN=$RIYA_TOKEN bamboo remember "Test"            # FORBIDDEN: this account is read-only
BAMBOO_TOKEN=$THEO_TOKEN bamboo recall "refunds"           # FORBIDDEN: auditors may only read the audit trail
curl -s http://127.0.0.1:8080/v1/cypher -H "Authorization: Bearer $THEO_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"query": "CALL memory.audit({limit: 5}) YIELD at, actor, action RETURN at, actor, action"}'
```

## 5. The review queue

Sign in as Maya and open *Review*:

* **Conflicting facts**: "The payments-api rate limit is 250 / 100 requests per second" (different numbers) and "Staging uses / never uses anonymised copies of production data" (one is negated). *Keep this one* closes the other with `memory.invalidate`, so it stays in history; *Both are right: dismiss* removes the flag.
* **Consolidation**: *Preview* shows what a run would change; after the script's run it finds nothing new.
* **Suggested memories waiting for you**: Maya's two suggestions, with *Approve* and *Dismiss*.

## 6. History of a fact

In *Memories*, search `webhook timeout` and open "The payments-api webhook timeout is 30 seconds." Its *History* lists the 20-second and 10-second versions with their dates, and its *Audit trail* the write that replaced the previous one. Tick *Include superseded* to list all three, or set *As of (time travel)* to about three months ago to see only the 10-second version.

## 7. The audit trail

*Audit* lists every write, newest first: who (`maya`, `sam`, ... or `demo-admin` for the setup and the consolidation run), the action and what it created, updated or deleted. Filter by *Who* (for example `sam`) or by an object id, and export as JSON or CSV. Reads are not recorded.

## Start over

```bash
kill %1                                    # the server started above
rm -rf "${BAMBOO_STORAGE_URL#file://}" demo.env
```
