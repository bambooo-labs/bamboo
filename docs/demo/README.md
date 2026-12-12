# Team demo

> [!WARNING]
> Demo only: never use this config, these people or these tokens in production; run it on an empty data folder.

A small company in Bamboo: six people with different roles, three teams, agent tokens, about a hundred memories, shared and restricted memories, facts confirmed by several people, facts that changed over time, a review queue and an audit trail. Everything below runs on one machine against a fresh `bamboo serve` and takes about ten minutes.

## 1. Start a fresh server

```bash
export BAMBOO_STORAGE_URL="file://$(mktemp -d)"     # an empty folder; delete it to start over
ADMIN_TOKEN=$(bamboo token create demo-admin --admin)
bamboo serve --config docs/demo/bamboo.toml > serve.log 2>&1 &
```

[`bamboo.toml`](bamboo.toml) turns anonymous access off and turns on organisation mode, consolidation and suggested memories. Run the commands from the repository root (or point `--config` at the file). Without an installed `bamboo`, use `cargo run --release -p bamboo-cli --` in its place.

## 2. Seed the company

```bash
python3 docs/demo/seed.py --token "$ADMIN_TOKEN" --save demo.env
. ./demo.env        # MAYA_PASSWORD, MAYA_TOKEN, LENA_TOKEN, ...
```

The script needs Python 3.10 or later and only the standard library. It talks to the HTTP API and prints each person's password and agent tokens. Passwords are random and shown only then; `--save` also writes them to a file (mode 0600) so the commands below can use them. To seed as an administrator person instead of a token: `bamboo user add boss --role admin` before starting the server, then `seed.py --admin-user boss`.

| Person | Role | Teams | Agent tokens |
|---|---|---|---|
| `maya` Maya Chen | admin | platform | `maya.claude-code`, `maya.cursor` |
| `omar` Omar Haddad | admin | payments | `omar.claude-code` |
| `lena` Lena Vogel | member | platform | `lena.claude-code`, `lena.chatgpt` |
| `sam` Sam Okafor | member | payments, support | `sam.cursor` |
| `riya` Riya Patel | read-only | support | `riya.claude-desktop` |
| `theo` Theo Laurent | auditor | none | `theo.audit-script` |

Everyone except Theo has company scope. Each person signs in and issues their own agent tokens (`/v1/me/tokens`). A token acts as its person and is never wider, so an administrator's agent token is not an administrator token. Maya, Omar, Lena and Sam write through their first token:

* 79 memories: 20 for the company, 15 each for platform and payments, 9 for support and 20 private notes;
* 5 facts that changed over time, written with `supersedes` (which calls `memory.invalidate`) and dated in the past, 11 versions in all. The payments webhook timeout went from 10 to 20 to 30 seconds;
* 10 memories for the review queue: two near-duplicate pairs, one exact repeat and two contradictions. Without an embedding model, the script gives these ten simple word-count vectors so that consolidation can compare them;
* two suggested memories waiting for Maya;
* four private notes shared with a colleague (two *can read*, two *can edit*), and one restricted memory of Omar's, shared with Sam;
* three company facts confirmed by other people with `memory.confirm` (the deploy freeze by everyone who writes);
* two memories written with no visibility, which organisation mode stores as `company`;
* one mistyped password for Riya, so the audit dashboard shows a failed sign-in.

It then runs `memory.consolidate` once: 2 conflicts flagged, 2 near-duplicate pairs linked `SAME_AS`, 1 repeat superseded. Running the script a second time is refused, because the people already exist.

## 3. The console, as each person

Open <http://127.0.0.1:8080/admin> and sign in with a username and password.

* **Maya and Omar** (admin) see every page. Administrators read every memory that is not restricted, private notes included, with their owners. *People* shows the six people, *Access* the nine tokens (eight agent tokens and `demo-admin`).
* **Theo** (auditor) sees only *Audit*: the whole trail, with *Verify chain*.
* **Lena, Sam and Riya** see only *Audit*, holding their own writes and sign-ins. What else they can read is what their agents read, in the next step.

## 4. Recall as different people

```bash
BAMBOO_TOKEN=$SAM_TOKEN  bamboo recall "deploy freeze"     # Maya Chen, <date> · confirmed by 4: Maya Chen, Omar Haddad, ...
BAMBOO_TOKEN=$SAM_TOKEN  bamboo recall "webhook timeout"   # 30 seconds: payments is Sam's team
BAMBOO_TOKEN=$LENA_TOKEN bamboo recall "webhook timeout"   # nothing: Lena is on platform
BAMBOO_TOKEN=$SAM_TOKEN  bamboo recall "make dev-up"       # Lena's private note, shared with Sam
BAMBOO_TOKEN=$RIYA_TOKEN bamboo recall "refunds"           # support and company facts, not team:payments
BAMBOO_TOKEN=$OMAR_TOKEN bamboo recall "refunds"           # payments and company facts, not team:support
```

Each fact names who recorded it and when, and who else confirmed it. Only the current version of a changed fact comes back, and only one memory of a `SAME_AS` pair. Each person also recalls their own private notes and the notes shared with them, and nobody else's (try `"staging"` as Lena and as Maya). The restricted memory (`"merchant 4471"`) is found by nobody, Omar included. Its owner and Sam can read it only by id.

```bash
BAMBOO_TOKEN=$RIYA_TOKEN bamboo remember "Test"            # FORBIDDEN: this account is read-only
BAMBOO_TOKEN=$THEO_TOKEN bamboo recall "refunds"           # FORBIDDEN: auditors may only read the audit trail
curl -s http://127.0.0.1:8080/v1/cypher -H "Authorization: Bearer $THEO_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"query": "CALL memory.audit({limit: 5}) YIELD at, actor, action RETURN at, actor, action"}'
```

## 5. Sharing, restrictions and confirmations

Sign in as Maya. In *Memories*, search `Draft agenda` and open the note:

* *Who can see this* shows it private to Maya and shared with Lena, who *can edit*. *Share…* and *Remove* change that; *Mark restricted* hides a memory from every search.
* Search `deploys are frozen`: the list shows *Confirmed by 4*. Its panel lists who confirmed it and when, and has *Confirm it is still true*.
* The *Restricted* button lists restricted memories by id, owner and number of people, never their text. Administrators cannot read them.

## 6. The review queue

Open *Review*:

* **Conflicting facts**: "The payments-api rate limit is 250 / 100 requests per second" (different numbers) and "Staging uses / never uses anonymised copies of production data" (one is negated). *Keep this one* closes the other with `memory.invalidate`, so it stays in history. *Both are right: dismiss* removes the flag.
* **Consolidation**: *Preview* shows what a run would change. After the script's run, it finds nothing new.
* **Suggested memories waiting for you**: Maya's two suggestions, with *Approve* and *Dismiss*.

## 7. History of a fact

In *Memories*, search `webhook timeout` and open "The payments-api webhook timeout is 30 seconds." Its *History* lists, newest first, who created it, the 20-second and 10-second versions it replaced, and when. Tick *Include superseded* to list all three, or set *As of (time travel)* to about three months ago to see only the 10-second version.

## 8. Who knows what

*Who knows what* maps subjects against people and teams: each cell counts the memories that person owns, or that are shared with that team, about that subject. Click a cell to open those memories. Counts cover only what the viewer may read, so restricted memories never appear.

## 9. The audit trail

*Audit* opens with the last seven days: writes and sign-ins per day (with Riya's failed one), top actors and the chain status. Below are the entries, newest first: who did it, a readable action (writes, sign-ins, people and tokens added, shares, restricted reads such as Sam opening Omar's restricted memory) and what changed. Filter by who, action, object id or time, export as JSON, CSV or NDJSON, and press *Verify chain* to check every entry against its hash and get the head hash to record elsewhere. Reads are not recorded, except reads of restricted memories.

## Start over

```bash
kill %1                                    # the server started above
rm -rf "${BAMBOO_STORAGE_URL#file://}" demo.env
```
