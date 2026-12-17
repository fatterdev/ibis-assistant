# Decision engine

**Date:** 2026-11-25
**Status:** Proposed (architecture draft)
**First client:** [identity_and_scope.md](identity_and_scope.md) (project identity / continuation)

A reusable framework for the one thing Ibis does over and over: **gather mixed,
partly-unreliable evidence and turn it into a recorded, reversible judgement.**

This is not an identity feature. Identity is the first *client* of the engine
and the worked example that proves the abstraction. Promotion, structural
invalidation, decay, retrieval ranking and capture extraction are later clients
(see §9).

## 1. The pattern

Six places already re-implement the same shape, each with its own thresholds
and none with a shared notion of "why did we decide this":

| Decision | Evidence | Decided today |
|---|---|---|
| Project identity / continuation | remote, ancestry, tree, declarations | `ibis-server/src/identity.rs` — static priority + special-case preflight |
| Structural invalidation | anchor hash, source hash, path | three separate passes, own thresholds (`memory/lifecycle.rs`) |
| Promotion / review | confidence, evidence count, kind | hard-coded `>= 0.75` + per-kind rules (`memory_promote`) |
| Retrieval ranking | vector, keyword, entity, synaptic | weights in `retrieval_boost` |
| Capture → claim extraction | signals, LM candidates | rules + model, separate |
| Decay / stale | tier, pins, momentum, age | per-tier constants (`dynamics/decay.rs`) |

They differ in domain and severity, but the *form* is identical:

```
collect evidence -> compare against thresholds -> act -> (maybe) remember
```

The engine makes that form explicit once, and makes the last step
non-optional.

## 2. What happens

```
collect -> enforce -> judge -> record -> (learn)
```

These are the steps a decision passes through, **not five equal actors**. The
engine's actual substance is three constraints (§3); the steps are where those
constraints are visible.

1. **Collect** — raw facts about the subject, unimpeachable and un-scored.
2. **Enforce** — invariants that are true by construction, evaluated *outside*
   judgement and never overridden by it.
3. **Judge** — read the brief and reason; return a verdict **plus rationale**.
4. **Record** — persist verdict, evidence consulted, reasoning, and how to undo.
5. **Learn** — resolved decisions adjust priors; they never rewrite rules.

Whether "learn" is its own step, a property of recording, or out of scope for
the first client is deliberately unsettled (§3). Ordering is not unsettled:
invariants box the judgement in (§5), and the record is what makes a wrong call
reversible (§7).

## 3. Doctrine and proposed seams

**Doctrine — the three constraints this framework is *for*.** These are the
load-bearing part; everything else is derived.

| # | Constraint | What it kills |
|---|---|---|
| C1 | Evidence is gathered as **facts**, never pre-scored conclusions | the decision tree, and every threshold in disguise |
| C2 | Some rules are **laws**, enforced outside reasoning | a model fusing two live forks because it argued well |
| C3 | Every verdict carries its **rationale** and a way to **undo** it | wrong answers that are indistinguishable from guesses |

**Proposed seams — hypotheses about where to cut, not conclusions.** These
came from the loop and are named here only so the first client can test them;
none of them has earned the word *contract*, and the count is not meant to be
meaningful.

| Seam | Open question it hides |
|---|---|
| Collector | real seam — but is "invariant" a *separate* collector, or a property of evidence? |
| Invariant | open — it may be a flag ("hard, not arguable") rather than an entity |
| Judgement | **not one thing** — a plain function in `deterministic` mode, a model in `reason` mode |
| Recorder | may be a law of the engine core (non-optional) rather than something a domain registers |
| Policy | **configuration, not a peer** — it was only ever in this list to make five |
| Learn | appears in the loop but not as a seam — an inconsistency to resolve |

A `DecisionDomain` (identity, promotion, …) is a first-cut grouping of these
seams; it is expected to change shape once `identity.rs` is re-implemented
against it. A `Verdict` is
`{ subject, conclusion, confidence, sources, rationale, invariants_applied,
reversible_by }` — that shape is doctrine (C3), the seams that produce it are
not.

The three constraints are the only part of this document that must survive
contact with the code. The seams are a bet, and the identity domain is how the
bet gets cashed or called off.

## 4. The brief, not the scores

Collectors do **not** reduce evidence to numbers that then decide. A number like
`ancestry_overlap = 0.12` is itself a threshold in disguise — it says "low
means different" without saying *why* it's low. Instead the judgement receives
a **brief**: the raw observations plus, where a score is genuinely useful, the
score *and* its provenance.

> A judgement told *"shared ancestry 0.12, but the old remote was deleted, the
> tree moved three files, module layout identical, and the project declares the
> same ecosystem"* can reason that low overlap is consistent with a history
> rewrite. No threshold can.

This is the property that distinguishes the engine from a static decision tree
or a weighted sum: **the reader sees the evidence, not a pre-digested verdict.**

## 5. Invariants are laws, not verdicts

Some things are true by construction and must never be argued with. For
identity: *a live old remote is not a continuation* (it is a fork, however
similar). For decay: *a pinned memory does not decay*. These are enforced
before judgement and are **not** inputs to it.

The engine deliberately cannot learn its way out of an invariant. The moment a
reasoning model is allowed to argue with a law, "reasoning" becomes permission
to override the one signal that prevents fusing two live repositories. The
judgement reasons *within* declared invariants; it never reasons about whether
they apply.

An invariant carries a rationale in its own right and is recorded alongside the
verdict, so a later human can change the law — but only by changing the
declaration, never by arguing in a case.

## 6. Tension gate

Judgement is the expensive step (a model, and the latency it adds). It must
not run on every case. Collectors decide **only** whether the evidence is
tense:

- **Quiet** — the evidence is unambiguous in one direction: act deterministically,
  record.
- **Tense** — signals contradict (rewritten history vs vendored copy), an old
  remote is dead, overlap is ambiguous, or a declaration conflicts with a
  fingerprint: **brief the judgement.**

The tension test is itself a `Collector` output, not a hidden threshold on the
scores. If a case is wrongly judged quiet, that is itself a recorded, learnable
event (§8). Accepting a cheap tension test is a deliberate trade, not a
regression to "threshold decides": the cost of a false "quiet" is a wrong
verdict *that is still recorded and reversible*.

## 7. Explainability and provenance

The verdict's rationale is the deliverable, not decoration:

- which facts it used, which it discounted, and **why**;
- what would change its mind (a counterfactual);
- the invariants that boxed it.

Without this, a reasoned verdict is indistinguishable from a guess and the audit
path is lost. The `Recorder` stores the rationale with the sources; the
`reversible_by` field names the action that undoes the verdict (for identity:
none, because a wrong continuation re-parents nothing — §identity).

## 8. Learning from resolved decisions

When a verdict is later overturned (a human resolves an abstention task, a
fingerprint was wrong), that outcome is a new fact. It adjusts **priors** — how
much weight a source carries in this domain — and it never rewrites the
evidence or the verdict itself. History stays append-only; only expectations
move.

This is the difference between a rule engine and a judgement model: the engine
gets better at *the next* similar case without ever mutating the one it got
wrong.

## 9. Integration review

Where in the current code the engine could land, and how confidently.

**Verified in today's tree**

| Site | File | Fit |
|---|---|---|
| Identity resolution | `ibis-server/src/identity.rs` (249 lines) | **Strongest candidate** — already separates *resolve* from *preflight*, which is exactly evidence vs invariant |
| Resolve/preflight primitives | `ibis-git/src/project.rs` (`ProjectKeySource`, `preflight`) | pure, testable — become `Collector` + `Invariant` |
| Id minting | `ibis-db/src/ids.rs` (dual legacy/semantic forms) | collapses to one assigned id (greenfield) |
| Promotion gate | `tools_memory.rs` `memory_promote` | second domain, low risk |
| Structural invalidation | `memory/lifecycle.rs` | third domain, **gated on F1** (see identity doc) |
| Decay / stale | `memory/dynamics/decay.rs` | later domain |

**Needs checking before promising**

- How `retrieval_boost` weights are configured — externalised or compiled in.
- Whether WQ-12 capture/extraction has one decision point or several.
- The `memory_reflect` task queue as the natural sink for abstentions (it
  exists; its contract must be confirmed before the engine binds to it).

**Proposed seam:** the engine is a library crate (`ibis-decide`) with no
knowledge of repos, memories or models. Domains register collectors, invariants
and a judgement adapter. `identity.rs` becomes the first domain, and its
behaviour must stay **byte-identical** for every case the current preflight
already decides — that identity-preservation is the acceptance test that proves
the refactor safe.

## 10. When not to use it

A general engine invites applying it where a hard rule is correct. **A pinned
memory never decays** is a law, not a verdict. Routing it through judgement
would make the engine *easier* to reach and the system *less* trustworthy.

Rules of thumb, to be enforced in review:

- **Is the answer knowable by construction?** Invariant, not judgement.
- **Is the cost per case negligible?** A model cannot sit on the retrieval hot
  path; ranking must stay deterministic and *observed*, with the engine
  reviewing its outcomes offline, not deciding per query.
- **Does a wrong answer undo cleanly?** If not, the judgement must abstain
  earlier and the invariant set must be wider.

## 11. Modes and settings

The engine has three modes; the domain sets a default and the policy may
tighten it.

| Mode | Behaviour |
|---|---|
| `deterministic` | quiet cases decided by rules; tense cases → task |
| `reason` | tense cases briefed to a model, verdict requires cited rationale |
| `reason+arbitrate` | as `reason`, plus the model may *propose* a verdict inside the band where the system abstains |

Settings surface (per domain, with defaults):

```
decision.<domain>:
  mode:               deterministic | reason | reason+arbitrate
  tension:            collector-implemented test + report
  brief:              { include: [...], max_tokens }
  invariants:         [ named declarations ]
  judgement:          { provider, model, timeout_ms, temperature }
  require_rationale:  true
  on_abstain:         task | ask | accept_with_flag
  learn_from:         resolved_tasks
```

Implemented in B0 (2026-11-26): `DecisionPolicy { mode, on_abstain }`,
`Tension::Tense { reason }`, `DecisionOutcome { Verdict, Task }` and an
injected `JudgeProvider`. Hard invariants are evaluated before the tension
gate, so a law forces its verdict even on a tense brief with no provider.
Deterministic + tense tasks; reason + tense without a provider tasks (or
accepts with a flag per policy).

## 12. Cost and telemetry

The cost asymmetry is explicit, not hidden:

- **Identity continuation** — rare, high stakes: a model call is justified.
- **Retrieval ranking** — per-query: a model call is not; the engine observes,
  it does not decide.
- **Promotion / decay** — per-item, off the hot path: `reason` is affordable.

Every judgement records its latency and token cost, so the *decision budget* of
a store is visible in the same telemetry as tool calls.

## 13. Anti-patterns already committed

Listed so the engine's review section can catch their next incarnation:

1. Identity resolved differently per lane (ingest bypasses the resolver with
   `basename_string`).
2. Three invalidation passes, each with its own thresholds.
3. Promotion as a magic constant plus per-kind branches.
4. Retrieval weights compiled in with no provenance.
5. Free-text `details.scope` used as pseudo-identity.
6. A dual id generation (`legacy`/`semantic`) that must never be re-introduced
   now that the store is greenfield.

## 14. Acceptance criteria

1. `identity.rs` re-implemented as a domain with **unchanged behaviour** on
   every currently-decided case (golden tests).
2. A tense case briefs a model, produces a verdict **with cited rationale**,
   and the rationale survives a round-trip to the `Recorder`.
3. An invariant cannot be overridden by a judgement (test with a hostile
   rationale).
4. A wrongly-judged quiet case is recorded, overturned by a task, and the
   priors move for the next similar case — while the original verdict row is
   unchanged.
5. A law (pinned-memory decay) never reaches judgement.

---

See [identity_and_scope.md](identity_and_scope.md) for the first client:
identity, continuation, sessions, scopes, and the rename-continuity acceptance
test.
