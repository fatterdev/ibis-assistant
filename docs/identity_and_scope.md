# Project identity and scope

**Date:** 2026-11-25
**Status:** Proposed (architecture draft)
**Engine:** [decision_engine.md](decision_engine.md) — this is its first client.

One repository, one stable identity that survives every everyday motion
(rename, move, worktree, clone, remote change); and a first-class way for a
memory to span several repositories as one coordinated whole.

This document is written **greenfield**: there are no deployed stores to
migrate, so there is no legacy id, no alias table and no dual id form. Anything
that would have been "back-compat" is simply removed. This is a design
decision, not a consequence.

## 1. The principle

> **A memory must know what *work* it belongs to, not where the work happened.**

Paths, folder names and display names are *hints*. Git evidence, explicit
declarations and recorded decisions are *facts*. Today the two are mixed, and
the mix is the source of the fragmentation: `memory_add`, `ingest_code` and the
OpenCode plugin each resolve "the project" independently, so one repository
appears as several ids. A worktree, a clone or a rename silently becomes a
*new* project with an empty memory.

## 2. Identity is assigned, never derived

Every identity scheme so far has tried to **derive** the id from something —
and every derivable thing can be renamed upstream:

| Derived from | Fails when |
|---|---|
| folder / display name | rename, move, two same-named repos |
| remote URL | remote migrates (`gitlab` → `github`) |
| root commit OID | shallow clone, snapshot import, `filter-branch` |

So the id is **assigned** at first sight and never recomputed:

```
repo:<ulid>                 ← opaque, orderable, assigned once
  label:        string      ← display, mutable
  remote:       string      ← current remote, UNIQUE while set, mutable
  remote_history: [(remote, first_seen, last_seen)]   ← append-only
  status:       active | archived | deleted           ← lifecycle (D7)
  created_at:   datetime
```

- The **id is immutable**; `remote` and `label` are attributes and may change.
- A remote change (rename/transfer) updates `remote` and appends to
  `remote_history`. **No row moves, no memory is re-parented.**
- `remote` is UNIQUE *while set*: two different repositories with the same
  remote are the same repository, by construction.
- **Archive ≠ delete ≠ purge (D7).** Archive is reversible (`status=archived`,
  data kept, queries exclude by default). Delete is a **tombstone**: the id and
  `remote_history` stay, memories become `archived`, the home scope is
  tombstoned, lineage stays; a reappearance is a continuation judgement, not a
  new id. Purge is the only hard delete and is an explicit store-reset
  operation.
- The old `repo:<slug>` and `repo:<slug>_<hash8>` forms and the
  `project_record_id` / `semantic_project_record_id` pair are **deleted**; one
  function, one id form, no `project_key` vs `name` duality. `ProjectConfig.name`
  becomes a display label and nothing more.

## 3. Continuation is a judgement, not an id

Because the id is assigned, the rename problem changes shape: it is no longer
"what should the id be?", it is "**is this new sighting the same repository I
already know?**". That question is answered by the decision engine, from
locally-observable evidence, at the moment a sighting cannot be matched.

```
sighting -> collector matches `remote_history`?
  matched          -> same id, done (quiet)
  unmatched        -> build a brief -> engine judges continuation
```

### 3.1 The evidence brief

| Signal | Answers | Reliability |
|---|---|---|
| `remote_history` membership | "have I seen this remote?" | decisive when present |
| ancestry overlap (shared OIDs) | "is history continuous?" | strong, but confused by rewrite |
| tree/fingerprint similarity | "is this the same project shape?" | confused by vendored copies |
| module layout / ecosystem | "does it cohere as the same project?" | strong corroboration |
| old remote reachability | "did the old one leave?" | multiplier, never sufficient |
| declaration (human/agent) | "do we know this that the machines can't?" | decisive, but recorded |

Collectors gather these **as observations**, not scores; the judgement reads
the brief (see `decision_engine.md` §4).

### 3.2 Invariants (enforced outside judgement)

1. **A live old remote is not a continuation** — it is a fork, however similar,
   and is linked via a scope (§5), never fused.
2. **No source may conclude "continuation" alone** — not ancestry, not a
   fingerprint, not a declaration without being recorded, not the model.
3. **A declaration is decisive only as a recorded, reversible event** — it
   re-parents nothing, it only resolves the current sighting.

### 3.3 Outcomes

| Outcome | Action |
|---|---|
| `continued` | same id; `remote_history` grows; `identity_continued` event + a memory so agents see it in recall |
| `forked` | new id; `repo -forked_from-> repo` edge; optional scope link |
| `ambiguous` | abstain → task (or ask) → resolved → recorded; priors adjust |

The **rename-continuity acceptance test** (§7) is the gate: after a remote
change, `memory_search` returns the same hits, the same ids, and a session
created before the rename still resolves — because nothing moved.

## 4. Sessions bind once

The console fragmentation is not a repo-id problem; it is that **captures are
attributed to a directory** the host happened to hand over. A session must
bind to a repo **at creation**, from git evidence, and be referenced thereafter:

```
session:<ulid>   { repo, branch, start_commit, actor, harness, started_at, ended_at }
```

- **Resolved (2026-11-26, D2):** the session is the **conversation**, not the
  commit. The row stores `start_commit`; every capture records the current
  commit. A commit never opens a new session. The binding record is
  [2026-11-26-wq13-decisions.md](planning/2026-11-26-wq13-decisions.md).

- Attribution is resolved **once**; every observation, capture and telemetry
  event references the session, and the repo is a join, not a guess.
- Two consoles opening the same repo produce the same `repo`, and their
  sessions are distinguishable by `harness`/`actor`, not by path.
- The workspace tells us **where to look for `.git`**; it never *is* the
  identity.

## 5. Scope: the coordinated whole

A **scope** is a first-class grouping of repositories — your N:M idea, applied
to the right axis (repos ↔ scopes, not names ↔ ids).

```
scope:<ulid>   { name (unique), kind: workspace|domain|initiative, created_at }

repo    -member_of-> scope   (role: authority | member | observer)
memory  -member_of-> scope   (deliberate sharing, 0..N)
repo    -forked_from-> repo  (fork lineage only; a rename is a continuation, not a fork)
```

| role | meaning |
|---|---|
| `authority` | source of truth for shared claims; wins on conflict |
| `member` | participates fully |
| `observer` | reads, never contributes |

- **N:M is here** — a repo in several scopes, a scope over several repos.
- **Precedence** is a property of the edge (role), applied only when two
  memories conflict inside a scope, and a conflict is always surfaced as a
  task, never silently resolved.
- Sharing is an **edge**: a memory is shared *into* a scope, never copied, never
  re-parented. Its owner stays its own repo.
- **Resolved (2026-11-26, D4):** every repo auto-belongs to a **home** scope
  `home:<repo-id>` (kind `workspace`, role `authority`, one member). The scope
  union is always the query path; there is no repo-vs-scope branch. The home
  scope is **one** of the repo's memberships: the repo can be in several scopes
  (home + team + initiative), and the auto scope does not cap the others.
- **Resolved (2026-11-26, D3a):** authority is **per-edge**, not a global
  property of the repo: the same repo can be authority in several scopes.
  Within one scope, multiple authorities are allowed; a conflict among them has
  **no default winner** — the task lists all authority claims. The
  single-authority default of D3 applies only when exactly one authority is
  involved.
- **Resolved (2026-11-26, D5):** `forked_from` is permanent lineage; a later
  scope adds a `member_of` edge and never consumes the fork edge.
- **Resolved (2026-11-26, D3):** the authority wins the **default proposal**,
  but every conflict is still a task; a consumer-local override is a new claim
  with an explicit `supersedes`/`derived_from` link, not a precedence
  inversion.

### 5.1 Memory ownership stays single

```
memory { repo (required, indexed), kind, title, content, status, visibility, … }
repo -owner_of-> memory          (exactly one)
```

`memory.repo` stays a required scalar for the cheap hot-path filter; the
`member_of` edges add sharing without copying. The hot query is one statement
over indexed fields and edges:

```sql
SELECT * FROM memory
WHERE repo = $session.repo
   OR id IN (SELECT VALUE in FROM member_of
             WHERE out IN (SELECT VALUE out FROM member_of WHERE in = $session.repo))
```

No DiskANN-window graph predicate (the `repo->has_memory->memory` pattern that
forces widen-then-filter today, `memory/mod.rs:1566`); the scope union is
indexable on `member_of.in` / `member_of.out`.

## 6. Consolidated rules

1. **One resolver, one answer.** `ingest`, `search`, `capture`, `recall`, `logs`
   all resolve the repo the same way; nothing derives identity from a string.
2. **Identity never changes.** A `repo` row is immutable in its id.
3. **Ownership is single, sharing is explicit.** A memory belongs to one repo;
   it is shared *into* scopes, never copied.
4. **Sessions bind once.** Attribution is resolved at session start.
5. **Precedence lives in roles.** `authority > member > observer`, and conflicts
   surface as tasks.
6. **No silent splits.** A repo that cannot be matched is a judgement (§3), and
   an ambiguous judgement abstains.

## 7. Rename-continuation acceptance test

The acceptance criterion for §2–§3, written as a test, not a footnote:

> Given a repo `gitlab.com/acme/ibis` with memories and sessions,
> after the remote moves to `github.com/acme/ibis` and a new sighting is
> ingested:
>
> 1. the repo id is unchanged;
> 2. `remote_history` is `[(gitlab.com/acme/ibis, …), (github.com/acme/ibis, …)]`;
> 3. `memory_search` returns the same ids it returned before;
> 4. a session created before the rename still resolves to the same repo;
> 5. an `identity_continued` event and a recall-visible memory record the move;
> 6. the same scenario with a **live** old remote produces a *fork* (new id +
>    `forked_from`), never a fusion.

## 8. Integration review (first client of the engine)

| Site | Today | Change |
|---|---|---|
| `ibis-server/src/identity.rs` | static priority + preflight | becomes the identity `DecisionDomain`: collectors + invariants |
| `ibis-git/src/project.rs` | `ProjectKeySource`, `preflight` | become `Collector`/`Invariant` implementations |
| `ibis-db/src/ids.rs` | dual id forms | **one assigned id**; legacy/semantic helpers deleted (B6: `project_record_id` / `semantic_project_record_id` / `project_record_id_for` removed; `canonical_repo_ref` only canonicalizes an existing reference) |
| `memory/mod.rs` `repo_record_id` | display name → `repo:<slug>` derivation | assigned-id-only (B6): an assigned/legacy `repo:` id canonicalizes, a display name is rejected and read paths select nothing |
| `tools.rs:381,694` | `basename_string` bypass | removed (B6): the ingest lanes take the assigned id plus a display label; `basename_string` remains a display helper only |
| `memory/mod.rs:1647` scope filter | `project = repo OR id IN repo->has_memory->memory` | scope union (§5.1); the graph predicate leaves the hot path |
| `memory_search` / `memory_list` | project filter only | add `scope=` filter; workstreams promoted to scopes or retired |

**Implemented (wave C, 2026-11-27):** structural invalidation across scopes
(a changed authority claim flags dependent memories) is the C4 client of the
engine; F1 is green and the propagation is recorded and reversible.

## 9. Non-goals

- **Cross-store sharing** (shadow / test / personal stores remain comparable,
  not shared). A distributed propagation protocol is out of scope; if wanted,
  it is its own spec.
- **Automatic remote merge without evidence** — a remote change is never fused
  on name or URL similarity alone; it is a judgement with a brief.
- **Retro-fitting deployed data** — greenfield, no migration layer.

## 10. Decisions (resolved 2026-11-26)

All five open decisions are resolved; the binding record is
[2026-11-26-wq13-decisions.md](planning/2026-11-26-wq13-decisions.md):

1. **No-remote repos:** declared `local://<ulid>`, minted once and persisted
   in the repo (D1).
2. **Session granularity:** the session is the conversation; each capture
   records the current commit (D2).
3. **Precedence:** authority wins the default proposal; every conflict is a
   task; local overrides are explicit supersessions (D3).
4. **Scope default:** every repo auto-belongs to a **home** scope (D4).
5. **Fork policy:** `forked_from` is permanent lineage (D5).

Wave A (the engine + identity parity, D6), wave B (assigned ids, sessions,
scopes, scope-union queries, rename continuation) and wave C (structural
invalidation, promotion, cross-scope conflict propagation, continuation auto,
learning) are implemented (2026-11-26/27); the B6.1/B6.2 residuals closed D7
repo-level hide, the legacy cleanup, the configurable continuation policy and
the embedded identity memories. The multi-agent handoffs are
[wave A](planning/2026-11-26-wq13-agent-prompts.md),
[wave B](planning/2026-11-26-wq13-wave-b-handoff.md) and
[wave C](planning/2026-11-27-wq13-wave-c-handoff.md).

---

See [decision_engine.md](decision_engine.md) for the framework this document is
the first client of, and the anti-patterns the engine must not repeat.
