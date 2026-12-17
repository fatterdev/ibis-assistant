---
version: 1
id: weekly-consolidate
name: Weekly Ibis memory consolidation
description: Weekly pass over project memory - deduplicate, merge safe same-kind duplicates, archive noise, and report what is missing.
schedule:
  kind: cron
  expression: "30 10 * * 5"
  timeZone: local
---
Weekly memory curation for this workspace. This pass may merge and archive
through the safe paths below; it never deletes or supersedes a team typed
memory without human confirmation.

1. Search memory per kind: `memory_list(project_name=<project>, kind=<kind>,
   status=current, limit=100)` for decision, fix, rule, constraint, gotcha,
   design, fact. For each kind, run one or two short `memory_search` queries
   (titles of the largest clusters) to catch near-duplicates that differ in
   wording; keep the returned `score` as the similarity. Read the review queue
   with `memory_review(action=list, project_name=<project>)`; pending rows join
   the duplicate table and the below-bar confirmation list.
2. List duplicates and near-duplicates in a table: ids, kinds, titles,
   similarity, and the proposed action (`keep`, `merge`, `supersede`, `delete`,
   `archive`). Only same-kind pairs are merge candidates. Everything else is
   listed, not applied.
3. Run `memory_consolidate(project_name=<project>)`. It is the safe automatic
   merge path: same-kind dedupe at the configured
   `ai.consolidation.safe_merge_similarity` (default 0.90), noise decay, no
   physical delete, no team supersede. The tool reports the effective bar in
   its result; use that value for the table. Do not pass `similarity_min`
   unless the operator explicitly asks for a different bar. If a daemon
   already owns the pass, do not retry; read the result. The pass is
   asynchronous: wait for it or defer the counts to the next run.
4. Classify the pass result with the effective safe bar reported by the tool.
   A same-kind merge at or above that bar is a safe auto-apply. A same-kind
   merge below it is "already applied by the pass, flagged for review": list
   it, do not undo it, do not run a second merge pass. Then auto-apply only:
   - `memory_review(action=archive, id, note)` for clearly-noise pending rows;
   - `memory_promote(id, confidence, evidence)` for pending rows that already
     meet the evidence/confidence bar (the tool refuses below-bar rows).
5. Present a table and wait for human confirmation before:
   - supersede or delete of a team typed memory;
   - a pending row below the evidence/confidence bar (no
     `memory_review(action=accept)` bypass).
   Any other proposed change (cross-kind reclassification, a same-kind pair
   below the effective safe bar that the pass did not merge) is a
   recommendation only: report it, do not apply it in this pass.
6. Run `optimize_knowledge` once.
7. Report per kind (decision, fix, rule, constraint, gotcha, design, fact):
   kept / updated / deleted (soft archive only - no hard delete) counts, the
   merges applied (old -> new), the archived noise, and the single
   highest-impact memory the team is still missing.
8. Privacy: personal memories stay local-only; never copy personal content into
   a team row, a team/cloud prompt, or the report. Never store secrets.
Do not modify source files.
