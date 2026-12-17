---
version: 1
id: nightly-ingest
name: Nightly Ibis ingest
description: Refresh the project knowledge graph overnight, distill new session captures into typed memory, and report what changed.
schedule:
  kind: cron
  expression: "0 3 * * *"
  timeZone: local
---
Nightly ingest and memory distillation for this workspace. This pass may create
and curate memories through the safe paths below; it is not a report-only job.

1. Run the Ibis MCP tool `ingest_code` for the workspace folder.
2. Run `analyze_logs` on any new application logs since the last run (skip if none).
3. Take a bounded snapshot of current memory per kind before distilling:
   `memory_list(project_name=<project>, kind=<kind>, status=current, limit=50)`
   for each of decision, fix, rule, constraint, gotcha. Keep the ids so you can
   report what the pass adds.
4. Call `memory_consolidate(project_name=<project>, max_items=20)`. It extracts
   typed memories from the session digests, merges same-kind duplicates at the
   configured `ai.consolidation.safe_merge_similarity` (default 0.90), and
   decays noise. The tool reports the effective bar in its result; use that
   value. Do not pass `similarity_min` unless the operator explicitly asks for
   a different bar. It never hard-deletes or supersedes a team typed memory.
   The tool returns immediately: if the pass is still running, report the task
   id and defer the delta to the next run; never start a second pass. If a
   daemon already owns the pass, the tool says so - do not retry.
   Safe merge bar: same-kind only, at or above the effective bar reported by
   the tool. A lower-similarity merge the pass applied is "already applied,
   flagged for review" - do not undo it or run a second merge pass.
5. Read the review queue with `memory_review(action=list, project_name=<project>)`.
   Auto-apply only these safe actions:
   - `memory_promote(id, confidence, evidence)` for pending rows that meet the
     evidence/confidence bar (confidence >= 0.75 and evidence; fix/gotcha always
     need evidence; decision/rule/constraint may use an explicit reason). The
     tool refuses below-bar rows: report the refusal, do not use
     `memory_review(action=accept)` as a bypass.
   - `memory_review(action=archive, id, note)` for pending rows that are clearly
     noise (routine tool output, transient chatter, or a duplicate of a row that
     is already current). Soft archive only.
6. Present a table and wait for human confirmation before every supersede or
   delete of a team typed memory, and before accepting a pending row below the
   evidence/confidence bar. Do not apply those unattended; leave the proposal in
   the report and apply it only after an explicit operator confirmation.
7. Report, grouped by kind (decision, fix, rule, constraint, gotcha):
   - new current memories created by the pass (id + one-line title);
   - proposed/pending rows, with the reason they stayed pending;
   - duplicates merged (old id -> surviving id, similarity when available);
   - noise archived (id + one-line reason);
   - ticketing sync health (`ticket_get_capabilities`, only if ticketing is
     configured).
8. Privacy: personal memories stay local-only; never copy personal content into
   a team row, a team/cloud prompt, or the report. Never store secrets; capture
   redaction is already on - do not re-add raw transcript text.
Do not modify source files.
