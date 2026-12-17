//! Memory payload budgets (`T4.2`, spec §2.4.1).
//!
//! The MCP memory surfaces are bounded by an estimated token budget: the
//! ranked list is cut from the tail (the lowest-ranked / lowest-weight hits),
//! never mid-item, and the response reports `truncated` + `omitted_count`.
//! The estimate is [`ibis_ai::types::estimate_tokens`] over the title and
//! content plus a small per-item overhead for the envelope; it is deliberately
//! conservative and deterministic (no tokenizer dependency).

use ibis_ai::types::estimate_tokens;

use super::Memory;

/// Fixed per-item envelope cost (id, kind, status, scores, JSON keys).
pub const MEMORY_ENVELOPE_TOKENS: usize = 24;

/// Marker inserted where a head/tail cut removed the middle of a body.
pub const MEMORY_TRUNCATION_MARKER: &str = "\n…[truncated]…\n";

/// Estimated tokens of one memory item as serialized in a tool payload.
pub fn estimate_memory_tokens(memory: &Memory) -> usize {
    estimate_tokens(&memory.title) + estimate_tokens(&memory.content) + MEMORY_ENVELOPE_TOKENS
}

/// Result of capping the expanded memory body (`memory_expand`, T4.2 residual 2).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BudgetedMainBody {
    pub memory: Memory,
    /// Estimated tokens of the returned body.
    pub tokens: usize,
    /// Estimated tokens before the cut (the pre-cut value, always set).
    pub original_tokens: usize,
    pub truncated: bool,
}

/// Head/tail cut: keeps the beginning and the end of `content` and inserts
/// `marker` where the middle was. The result never exceeds `max_bytes` unless
/// the marker alone is longer than the cap (then only the marker is returned),
/// and it never splits a UTF-8 character. Returns `None` when the content
/// already fits.
pub fn truncate_head_tail(content: &str, max_bytes: usize, marker: &str) -> Option<String> {
    if content.len() <= max_bytes {
        return None;
    }
    let budget = max_bytes.saturating_sub(marker.len());
    if budget == 0 {
        return Some(marker.to_string());
    }
    let head_budget = budget.div_ceil(2);
    let tail_budget = budget - head_budget;
    let head_end = floor_char_boundary(content, head_budget);
    let tail_start = ceil_char_boundary(content, content.len() - tail_budget);
    if head_end == 0 {
        return Some(format!("{marker}{}", &content[tail_start..]));
    }
    if tail_start >= content.len() || tail_start <= head_end {
        return Some(format!("{}{marker}", &content[..head_end]));
    }
    Some(format!(
        "{}{marker}{}",
        &content[..head_end],
        &content[tail_start..]
    ))
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Caps the main memory body (title + content + envelope) at `max_tokens`.
///
/// The title and the envelope are never cut; the content gets a head/tail cut
/// so the beginning and the end survive. The marker is a floor: a cap smaller
/// than the marker keeps the marker and reports the real `tokens`. When the
/// title + envelope alone exceed the cap the overflow is unavoidable and
/// `tokens` reports the real value (soft cap). Every other field is preserved
/// untouched.
pub fn apply_memory_body_budget(mut memory: Memory, max_tokens: usize) -> BudgetedMainBody {
    let original_tokens = estimate_memory_tokens(&memory);
    if original_tokens <= max_tokens {
        return BudgetedMainBody {
            tokens: original_tokens,
            original_tokens,
            memory,
            truncated: false,
        };
    }
    let fixed = estimate_tokens(&memory.title).saturating_add(MEMORY_ENVELOPE_TOKENS);
    let available = max_tokens.saturating_sub(fixed);
    // `estimate_tokens` is `bytes / 3 + (non-empty ? 1 : 0)`, so this byte
    // ceiling makes a non-empty content estimate exactly `available`.
    let max_bytes = if available == 0 {
        0
    } else {
        available.saturating_mul(3).saturating_sub(1)
    };
    let original_content = std::mem::take(&mut memory.content);
    let truncated = match truncate_head_tail(&original_content, max_bytes, MEMORY_TRUNCATION_MARKER)
    {
        Some(content) => {
            memory.content = content;
            true
        }
        None => {
            memory.content = original_content;
            false
        }
    };
    let tokens = estimate_memory_tokens(&memory);
    BudgetedMainBody {
        memory,
        tokens,
        original_tokens,
        truncated,
    }
}

/// Result of applying a budget to a ranked list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BudgetedMemories {
    pub memories: Vec<Memory>,
    pub tokens: usize,
    pub truncated: bool,
    pub omitted_count: usize,
}

/// Cuts the ranked list at the budget. At least one item is always kept (a
/// single oversized hit is more useful than an empty answer), and the cut is
/// whole-item: no content is silently truncated.
pub fn apply_memory_budget(memories: Vec<Memory>, max_tokens: usize) -> BudgetedMemories {
    if memories.is_empty() {
        return BudgetedMemories::default();
    }
    if max_tokens == 0 {
        // Budget exhaustion (the fixed sections already consumed the cap) is
        // not an opt-out: keep the first ranked item so the caller still gets
        // the best hit, and report the tail as omitted.
        let kept = memories.first().cloned().into_iter().collect::<Vec<_>>();
        let tokens = kept.iter().map(estimate_memory_tokens).sum();
        let omitted_count = memories.len().saturating_sub(kept.len());
        return BudgetedMemories {
            memories: kept,
            tokens,
            truncated: omitted_count > 0,
            omitted_count,
        };
    }
    let mut tokens = 0usize;
    let mut kept = 0usize;
    for memory in &memories {
        let cost = estimate_memory_tokens(memory);
        if kept > 0 && tokens.saturating_add(cost) > max_tokens {
            break;
        }
        tokens = tokens.saturating_add(cost);
        kept += 1;
    }
    let omitted_count = memories.len().saturating_sub(kept);
    let mut memories = memories;
    memories.truncate(kept);
    BudgetedMemories {
        memories,
        tokens,
        truncated: omitted_count > 0,
        omitted_count,
    }
}

/// Result of applying the fixed-section cap (`T4.2` residual 1).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BudgetedFixedSections {
    pub working_state: Option<Memory>,
    pub rules: Vec<Memory>,
    pub recent_failures: Vec<Memory>,
    pub tokens: usize,
    pub truncated: bool,
    pub omitted_count: usize,
}

fn memory_is_pinned(memory: &Memory) -> bool {
    memory
        .pinned
        .or_else(|| memory.dynamics.as_ref().map(|dynamics| dynamics.pinned))
        .unwrap_or(false)
}

/// Caps the fixed session sections (working state, rules, recent failures)
/// at `max_tokens`.
///
/// Priority: rules/constraints > recent failures > working state. Every
/// non-empty rule/failure section keeps at least its first item and every
/// pinned rule is kept, so a cap smaller than those mandatory heads is soft:
/// the result reports the real `tokens` and the caller can see the overflow.
/// Cuts are whole-item (no title/content truncation). The working state is a
/// single optional item: when it does not fit it is dropped and counted as
/// omitted, never truncated mid-item.
pub fn apply_fixed_section_budget(
    working_state: Option<Memory>,
    rules: Vec<Memory>,
    recent_failures: Vec<Memory>,
    max_tokens: usize,
) -> BudgetedFixedSections {
    let rule_costs: Vec<usize> = rules.iter().map(estimate_memory_tokens).collect();
    let failure_costs: Vec<usize> = recent_failures.iter().map(estimate_memory_tokens).collect();

    let mut keep_rules = vec![false; rules.len()];
    let mut keep_failures = vec![false; recent_failures.len()];
    let mut tokens = 0usize;

    // Mandatory heads: every pinned rule (invariants are never dropped), the
    // first rule when no rule is pinned, and the first recent failure. They
    // keep at least one item in each non-empty section even under a tight cap.
    let mut has_pinned_rule = false;
    for (index, rule) in rules.iter().enumerate() {
        if memory_is_pinned(rule) {
            keep_rules[index] = true;
            has_pinned_rule = true;
            tokens = tokens.saturating_add(rule_costs[index]);
        }
    }
    if !has_pinned_rule && !rules.is_empty() {
        keep_rules[0] = true;
        tokens = tokens.saturating_add(rule_costs[0]);
    }
    if !recent_failures.is_empty() {
        keep_failures[0] = true;
        tokens = tokens.saturating_add(failure_costs[0]);
    }

    // Remaining budget, highest priority first. Each section is cut from its
    // tail: the first item that does not fit stops that section, so ordering
    // is preserved and a huge item never makes a later smaller one jump it.
    for (index, cost) in rule_costs.iter().enumerate() {
        if keep_rules[index] {
            continue;
        }
        if tokens.saturating_add(*cost) > max_tokens {
            break;
        }
        keep_rules[index] = true;
        tokens = tokens.saturating_add(*cost);
    }
    for (index, cost) in failure_costs.iter().enumerate().skip(1) {
        if tokens.saturating_add(*cost) > max_tokens {
            break;
        }
        keep_failures[index] = true;
        tokens = tokens.saturating_add(*cost);
    }

    let mut kept_working = None;
    let mut omitted_count = 0usize;
    if let Some(state) = working_state {
        let cost = estimate_memory_tokens(&state);
        if tokens.saturating_add(cost) <= max_tokens {
            tokens = tokens.saturating_add(cost);
            kept_working = Some(state);
        } else {
            omitted_count += 1;
        }
    }

    let mut kept_rules = Vec::with_capacity(rules.len());
    for (index, rule) in rules.into_iter().enumerate() {
        if keep_rules[index] {
            kept_rules.push(rule);
        } else {
            omitted_count += 1;
        }
    }
    let mut kept_failures = Vec::with_capacity(recent_failures.len());
    for (index, failure) in recent_failures.into_iter().enumerate() {
        if keep_failures[index] {
            kept_failures.push(failure);
        } else {
            omitted_count += 1;
        }
    }

    BudgetedFixedSections {
        working_state: kept_working,
        rules: kept_rules,
        recent_failures: kept_failures,
        tokens,
        truncated: omitted_count > 0,
        omitted_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(id: &str, content: &str) -> Memory {
        Memory {
            id: id.to_string(),
            content: content.to_string(),
            ..Default::default()
        }
    }

    fn fixed_memory(id: &str, kind: &str, body_len: usize, pinned: bool) -> Memory {
        Memory {
            id: id.to_string(),
            kind: kind.to_string(),
            title: format!("{kind} {id}"),
            content: "x".repeat(body_len),
            pinned: Some(pinned),
            ..Default::default()
        }
    }

    fn equalize_titles(memories: &mut [Memory]) {
        for memory in memories {
            memory.title = "same title".to_string();
        }
    }

    #[test]
    fn empty_list_is_an_empty_budget() {
        let budgeted = apply_memory_budget(Vec::new(), 100);
        assert!(budgeted.memories.is_empty());
        assert!(!budgeted.truncated);
        assert_eq!(budgeted.omitted_count, 0);
    }

    #[test]
    fn budget_keeps_whole_items_and_reports_the_tail() {
        let memories = vec![
            memory("memory:a", &"a".repeat(300)),
            memory("memory:b", &"b".repeat(300)),
            memory("memory:c", &"c".repeat(300)),
        ];
        let cost = estimate_memory_tokens(&memories[0]);
        let budgeted = apply_memory_budget(memories, cost * 2 + 1);
        assert_eq!(budgeted.memories.len(), 2);
        assert!(budgeted.truncated);
        assert_eq!(budgeted.omitted_count, 1);
        assert_eq!(budgeted.memories[0].id, "memory:a");
        assert_eq!(budgeted.memories[1].id, "memory:b");
    }

    #[test]
    fn one_oversized_item_is_kept() {
        let memories = vec![memory("memory:a", &"a".repeat(10_000))];
        let budgeted = apply_memory_budget(memories, 1);
        assert_eq!(budgeted.memories.len(), 1);
        assert!(!budgeted.truncated);
        assert_eq!(budgeted.omitted_count, 0);
    }

    #[test]
    fn zero_budget_keeps_one_item_instead_of_bypassing_the_cut() {
        let memories = vec![memory("memory:a", "short"), memory("memory:b", "short")];
        let budgeted = apply_memory_budget(memories, 0);
        assert_eq!(budgeted.memories.len(), 1);
        assert!(budgeted.truncated);
        assert_eq!(budgeted.omitted_count, 1);
    }

    #[test]
    fn token_savings_on_the_budget_fixture_are_at_least_fifteen_percent() {
        // T4.2 gate: a realistic 10-hit list under the 2000-token default
        // budget must drop at least 15% of the estimated tokens while keeping
        // the ranked head whole.
        let memories: Vec<Memory> = (0..10)
            .map(|index| {
                memory(
                    &format!("memory:m{index}"),
                    &format!("durable project memory {index} {}", "context ".repeat(180)),
                )
            })
            .collect();
        let full: usize = memories.iter().map(estimate_memory_tokens).sum();
        let budgeted = apply_memory_budget(memories, 2_000);
        let saved = full.saturating_sub(budgeted.tokens);
        assert!(
            saved * 100 >= full * 15,
            "saved {saved} of {full} tokens ({:.1}%)",
            (saved as f64 / full as f64) * 100.0
        );
        assert!(budgeted.truncated);
        assert!(budgeted.omitted_count > 0);
    }

    #[test]
    fn head_tail_cut_keeps_the_beginning_and_the_end() {
        let content = format!("HEAD{}TAIL", "x".repeat(1_000));
        let cut = truncate_head_tail(&content, 300, MEMORY_TRUNCATION_MARKER)
            .expect("content is longer than the cap");
        assert!(cut.len() <= 300);
        assert!(cut.starts_with("HEAD"));
        assert!(cut.ends_with("TAIL"));
        assert!(cut.contains(MEMORY_TRUNCATION_MARKER));
    }

    #[test]
    fn head_tail_cut_returns_none_when_the_content_fits() {
        assert!(truncate_head_tail("short", 5, MEMORY_TRUNCATION_MARKER).is_none());
        assert!(truncate_head_tail("short", 100, MEMORY_TRUNCATION_MARKER).is_none());
    }

    #[test]
    fn head_tail_cut_never_splits_a_utf8_character() {
        let content = "🦀é".repeat(400);
        for max_bytes in 0..content.len() {
            let cut = truncate_head_tail(&content, max_bytes, MEMORY_TRUNCATION_MARKER)
                .expect("content is longer than the cap");
            assert!(
                cut.len() <= max_bytes.max(MEMORY_TRUNCATION_MARKER.len()),
                "cut is {} bytes for a {max_bytes}-byte cap",
                cut.len()
            );
            assert!(cut.is_char_boundary(cut.len()));
            if max_bytes >= MEMORY_TRUNCATION_MARKER.len() {
                assert!(cut.contains(MEMORY_TRUNCATION_MARKER));
            }
        }
        let cut = truncate_head_tail(&content, 600, MEMORY_TRUNCATION_MARKER)
            .expect("content is longer than the cap");
        assert!(cut.starts_with('🦀'));
        assert!(cut.ends_with('é'));
    }

    fn rich_memory(content_len: usize) -> Memory {
        Memory {
            id: "memory:big".to_string(),
            kind: "decision".to_string(),
            title: "Big decision".to_string(),
            content: format!("HEAD{}TAIL", "x".repeat(content_len - 8)),
            status: "current".to_string(),
            confidence: 0.9,
            visibility: "team".to_string(),
            owner: "fabio".to_string(),
            tags: vec!["t4.2".to_string()],
            branch: "main".to_string(),
            valid_from: "2026-01-01".to_string(),
            valid_until: "2026-12-31".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-02T00:00:00Z".to_string(),
            score: 0.5,
            store: "surreal".to_string(),
            source_hash: "abc".to_string(),
            details: serde_json::json!({"decision": "keep the cap"}),
            memory_tier: "slow".to_string(),
            dynamics: Some(crate::memory::MemoryDynamics {
                pinned: true,
                ..Default::default()
            }),
            decay_applied: true,
            pinned: Some(true),
            relevance_weight: Some(1.5),
            synaptic_boost: Some(0.1),
            truncated: false,
            omitted_count: 0,
        }
    }

    #[test]
    fn main_body_budget_caps_a_hundred_kb_memory_at_the_default() {
        let memory = rich_memory(100_000);
        let original_tokens = estimate_memory_tokens(&memory);
        assert!(original_tokens > 4_000);

        let budgeted = apply_memory_body_budget(memory.clone(), 4_000);

        assert!(budgeted.truncated);
        assert_eq!(budgeted.original_tokens, original_tokens);
        assert!(
            budgeted.tokens <= 4_000,
            "capped body is {} tokens",
            budgeted.tokens
        );
        assert!(estimate_memory_tokens(&budgeted.memory) <= 4_000);
        assert!(budgeted.memory.content.contains(MEMORY_TRUNCATION_MARKER));
        assert!(budgeted.memory.content.starts_with("HEAD"));
        assert!(budgeted.memory.content.ends_with("TAIL"));
        assert!(budgeted.memory.content.len() < memory.content.len());
    }

    #[test]
    fn main_body_budget_preserves_identity_and_graph_fields() {
        let memory = rich_memory(100_000);
        let budgeted = apply_memory_body_budget(memory.clone(), 4_000);
        let capped = budgeted.memory;

        assert_eq!(capped.id, memory.id);
        assert_eq!(capped.kind, memory.kind);
        assert_eq!(capped.title, memory.title);
        assert_eq!(capped.status, memory.status);
        assert_eq!(capped.confidence, memory.confidence);
        assert_eq!(capped.visibility, memory.visibility);
        assert_eq!(capped.owner, memory.owner);
        assert_eq!(capped.tags, memory.tags);
        assert_eq!(capped.branch, memory.branch);
        assert_eq!(capped.valid_from, memory.valid_from);
        assert_eq!(capped.valid_until, memory.valid_until);
        assert_eq!(capped.created_at, memory.created_at);
        assert_eq!(capped.updated_at, memory.updated_at);
        assert_eq!(capped.store, memory.store);
        assert_eq!(capped.source_hash, memory.source_hash);
        assert_eq!(capped.details, memory.details);
        assert_eq!(capped.memory_tier, memory.memory_tier);
        assert_eq!(capped.dynamics, memory.dynamics);
        assert_eq!(capped.decay_applied, memory.decay_applied);
        assert_eq!(capped.pinned, memory.pinned);
        assert_eq!(capped.relevance_weight, memory.relevance_weight);
        assert_eq!(capped.synaptic_boost, memory.synaptic_boost);
        assert_eq!(capped.truncated, memory.truncated);
        assert_eq!(capped.omitted_count, memory.omitted_count);
    }

    #[test]
    fn main_body_budget_leaves_a_small_memory_unchanged() {
        let memory = rich_memory(400);
        let original_tokens = estimate_memory_tokens(&memory);

        let budgeted = apply_memory_body_budget(memory.clone(), 4_000);

        assert!(!budgeted.truncated);
        assert_eq!(budgeted.memory, memory);
        assert_eq!(budgeted.tokens, original_tokens);
        assert_eq!(budgeted.original_tokens, original_tokens);
    }

    #[test]
    fn main_body_budget_keeps_the_marker_under_a_tiny_cap() {
        let memory = rich_memory(1_000);
        let budgeted = apply_memory_body_budget(memory, 128);
        assert!(budgeted.truncated);
        assert!(budgeted.memory.content.contains(MEMORY_TRUNCATION_MARKER));
        assert!(
            budgeted.tokens <= 128,
            "capped body is {} tokens",
            budgeted.tokens
        );
    }

    #[test]
    fn fixed_sections_under_the_cap_are_untouched() {
        let rules = vec![
            fixed_memory("memory:r0", "rule", 300, false),
            fixed_memory("memory:r1", "rule", 300, false),
        ];
        let failures = vec![fixed_memory("memory:f0", "gotcha", 300, false)];
        let working = Some(fixed_memory("memory:w0", "working_state", 300, false));
        let full = rules.iter().map(estimate_memory_tokens).sum::<usize>()
            + failures.iter().map(estimate_memory_tokens).sum::<usize>()
            + working.as_ref().map(estimate_memory_tokens).unwrap_or(0);

        let budgeted = apply_fixed_section_budget(working, rules, failures, full);

        assert_eq!(budgeted.tokens, full);
        assert!(!budgeted.truncated);
        assert_eq!(budgeted.omitted_count, 0);
        assert_eq!(budgeted.rules.len(), 2);
        assert_eq!(budgeted.recent_failures.len(), 1);
        assert!(budgeted.working_state.is_some());
    }

    #[test]
    fn ten_k_token_fixed_sections_are_capped_to_whole_items() {
        let rules: Vec<Memory> = (0..20)
            .map(|index| fixed_memory(&format!("memory:r{index}"), "rule", 1_200, false))
            .collect();
        let failures: Vec<Memory> = (0..5)
            .map(|index| fixed_memory(&format!("memory:f{index}"), "gotcha", 1_200, false))
            .collect();
        let working = Some(fixed_memory("memory:w0", "working_state", 1_200, false));
        let full = rules.iter().map(estimate_memory_tokens).sum::<usize>()
            + failures.iter().map(estimate_memory_tokens).sum::<usize>()
            + working.as_ref().map(estimate_memory_tokens).unwrap_or(0);
        assert!(full >= 10_000, "fixture must exceed 10k tokens, got {full}");

        let budgeted = apply_fixed_section_budget(working, rules, failures, 1_500);

        assert!(
            budgeted.tokens <= 1_500,
            "fixed block is {} tokens",
            budgeted.tokens
        );
        assert!(budgeted.truncated);
        assert!(budgeted.omitted_count > 0);
        assert!(!budgeted.rules.is_empty(), "at least one rule survives");
        assert!(
            !budgeted.recent_failures.is_empty(),
            "at least one failure survives"
        );
        assert!(
            budgeted.working_state.is_none(),
            "working state is the first section dropped"
        );
        assert!(
            budgeted
                .rules
                .iter()
                .all(|rule| rule.content.len() == 1_200),
            "cuts are whole-item, never byte cuts"
        );
        let saved = full.saturating_sub(budgeted.tokens);
        assert!(
            saved * 100 >= full * 15,
            "fixed cap must save >=15%: saved {saved} of {full}"
        );
    }

    #[test]
    fn pinned_rules_survive_a_tight_cap_whole() {
        let pinned = fixed_memory("memory:rule-pinned", "rule", 6_000, true);
        let normal = fixed_memory("memory:rule-normal", "rule", 1_200, false);
        let pinned_tail = fixed_memory("memory:rule-pinned-tail", "rule", 1_200, true);
        let pinned_len = pinned.content.len();

        let budgeted =
            apply_fixed_section_budget(None, vec![pinned, normal, pinned_tail], vec![], 500);

        assert_eq!(budgeted.rules.len(), 2);
        assert_eq!(budgeted.rules[0].id, "memory:rule-pinned");
        assert_eq!(budgeted.rules[1].id, "memory:rule-pinned-tail");
        assert_eq!(
            budgeted.rules[0].content.len(),
            pinned_len,
            "the pinned rule keeps its whole identity/content"
        );
        assert!(budgeted.truncated);
        assert_eq!(budgeted.omitted_count, 1);
        assert!(
            budgeted.tokens > 500,
            "mandatory pinned rules make the cap soft"
        );
    }

    #[test]
    fn pinned_rules_detected_through_the_dynamics_block() {
        let mut pinned = fixed_memory("memory:rule-dynamics-pinned", "rule", 6_000, false);
        pinned.pinned = None;
        pinned.dynamics = Some(crate::memory::MemoryDynamics {
            pinned: true,
            ..Default::default()
        });
        let normal = fixed_memory("memory:rule-normal", "rule", 1_200, false);

        let budgeted = apply_fixed_section_budget(None, vec![pinned, normal], vec![], 500);

        assert_eq!(budgeted.rules.len(), 1);
        assert_eq!(budgeted.rules[0].id, "memory:rule-dynamics-pinned");
        assert_eq!(budgeted.omitted_count, 1);
    }

    #[test]
    fn rules_outrank_failures_outrank_working_state() {
        let mut rules: Vec<Memory> = (0..3)
            .map(|index| fixed_memory(&format!("memory:r{index}"), "rule", 1_200, false))
            .collect();
        let mut failures: Vec<Memory> = (0..2)
            .map(|index| fixed_memory(&format!("memory:f{index}"), "gotcha", 1_200, false))
            .collect();
        let mut working = fixed_memory("memory:w0", "working_state", 1_200, false);
        equalize_titles(&mut rules);
        equalize_titles(&mut failures);
        working.title = "same title".to_string();
        let cost = estimate_memory_tokens(&rules[0]);
        assert!(failures
            .iter()
            .all(|failure| estimate_memory_tokens(failure) == cost));
        assert_eq!(estimate_memory_tokens(&working), cost);

        let budgeted = apply_fixed_section_budget(Some(working), rules, failures, cost * 3);

        assert_eq!(budgeted.rules.len(), 2, "rules get the extra slot");
        assert_eq!(budgeted.recent_failures.len(), 1);
        assert!(
            budgeted.working_state.is_none(),
            "working state is dropped first"
        );
        assert_eq!(budgeted.tokens, cost * 3);
        assert_eq!(budgeted.omitted_count, 3);
    }

    #[test]
    fn failures_outrank_working_state() {
        let mut rules = vec![fixed_memory("memory:r0", "rule", 1_200, false)];
        let mut failures: Vec<Memory> = (0..2)
            .map(|index| fixed_memory(&format!("memory:f{index}"), "gotcha", 1_200, false))
            .collect();
        let mut working = fixed_memory("memory:w0", "working_state", 1_200, false);
        equalize_titles(&mut rules);
        equalize_titles(&mut failures);
        working.title = "same title".to_string();
        let cost = estimate_memory_tokens(&rules[0]);

        let budgeted = apply_fixed_section_budget(Some(working), rules, failures, cost * 3);

        assert_eq!(budgeted.rules.len(), 1);
        assert_eq!(budgeted.recent_failures.len(), 2);
        assert!(budgeted.working_state.is_none());
        assert_eq!(budgeted.omitted_count, 1);
    }

    #[test]
    fn working_state_is_dropped_whole_when_it_does_not_fit() {
        let rule = fixed_memory("memory:r0", "rule", 1_200, false);
        let rule_cost = estimate_memory_tokens(&rule);
        let working = fixed_memory("memory:w0", "working_state", 6_000, false);

        let budgeted = apply_fixed_section_budget(Some(working), vec![rule], vec![], 1_500);

        assert_eq!(budgeted.tokens, rule_cost);
        assert!(budgeted.working_state.is_none());
        assert!(budgeted.truncated);
        assert_eq!(budgeted.omitted_count, 1);
    }

    #[test]
    fn empty_fixed_sections_are_free() {
        let budgeted = apply_fixed_section_budget(None, Vec::new(), Vec::new(), 0);
        assert_eq!(budgeted, BudgetedFixedSections::default());
    }

    #[test]
    fn zero_cap_keeps_the_mandatory_heads() {
        let rule = fixed_memory("memory:r0", "rule", 1_200, false);
        let failure = fixed_memory("memory:f0", "gotcha", 1_200, false);
        let rule_cost = estimate_memory_tokens(&rule);
        let failure_cost = estimate_memory_tokens(&failure);
        let working = fixed_memory("memory:w0", "working_state", 1_200, false);

        let budgeted = apply_fixed_section_budget(Some(working), vec![rule], vec![failure], 0);

        assert_eq!(budgeted.rules.len(), 1);
        assert_eq!(budgeted.recent_failures.len(), 1);
        assert!(budgeted.working_state.is_none());
        assert_eq!(budgeted.tokens, rule_cost + failure_cost);
        assert!(budgeted.truncated);
        assert_eq!(budgeted.omitted_count, 1);
    }
}
