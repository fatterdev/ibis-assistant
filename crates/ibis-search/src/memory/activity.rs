//! Retrieval activity recording (`T4.2` session wiring).
//!
//! `memory_search`/`load_session_context` are read paths: they must not write
//! synchronously. They feed the process-local [`AccessAndSynapseBuffer`],
//! which the daemon flushes every 2 s (or 256 entries) into `memory_access`
//! and `co_activated`. Access samples are deduped by `(memory, session)`; the
//! co-activation pair is deduped by endpoints.
//!
//! Co-activation math needs the current edge state. It is loaded in **one**
//! bounded query for the top hits (default 3 → 3 pairs), never per pair. The
//! edge itself is created by the buffer flush, never on the read path.

use std::collections::HashMap;

use ibis_db::executor::Vars;
use ibis_db::tables::SynapseState;
use ibis_db::value::{RecordId, Value, F64, I64};
use sha2::{Digest, Sha256};

use super::dynamics::repo::{co_activated_edge_id, plain_record_id, AccessEvent, SynapseEvent};
use super::Memory;
use crate::error::Result;
use crate::rows;
use crate::search::SearchService;

fn query_hash(query: &str) -> String {
    let digest = Sha256::digest(query.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn record_value(id: &str) -> Result<Value> {
    if !ibis_db::ids::is_safe_record_id(id) {
        return Err(crate::SearchError::other(format!(
            "activity: unsafe record id {id:?}"
        )));
    }
    let (table, key) = id.split_once(':').ok_or_else(|| {
        crate::SearchError::other(format!("activity: malformed record id {id:?}"))
    })?;
    Ok(Value::RecordId(RecordId::new(
        table,
        key.trim_matches(|c| c == '\u{27e8}' || c == '\u{27e9}'),
    )))
}

fn state_from_row(row: &ibis_db::value::Object) -> SynapseState {
    SynapseState {
        synaptic_weight: rows::numeric_float_opt(rows::field(row, "synaptic_weight")).map(F64),
        glial_trace: rows::numeric_float_opt(rows::field(row, "glial_trace")).map(F64),
        coactivation_count: rows::numeric_float_opt(rows::field(row, "coactivation_count"))
            .map(|value| I64(value as i64)),
        last_coactivated_at: match rows::field(row, "last_coactivated_at") {
            Value::Datetime(at) => Some(*at),
            _ => None,
        },
        last_session_key: match rows::field(row, "last_session_key") {
            Value::String(key) => Some(key.clone()),
            _ => None,
        },
    }
}

/// WQ-14 D5: the `memory_access` writer is enabled independently from
/// `memory.dynamics.mode` (shadow records read events too).
fn access_log_enabled(dynamics: &crate::memory::dynamics::DynamicsSettings) -> bool {
    dynamics.is_active() && dynamics.access_log.enabled
}

/// WQ-14 D5: co-activation and the `access_count` fold stay `enforce`-only, so
/// shadow cannot change ranking.
fn coactivation_enabled(dynamics: &crate::memory::dynamics::DynamicsSettings) -> bool {
    dynamics.is_enforce() && dynamics.access_log.enabled
}

impl SearchService {
    /// Records the top hits of one search into the in-memory dynamics buffer.
    ///
    /// Best-effort: every failure is a debug/warn log, never a search error.
    /// WQ-14 D5: the `memory_access` writer is independent from
    /// `memory.dynamics.mode`; `shadow` records read events too. The
    /// `access_count`/`last_accessed_at` fold and co-activation stay
    /// `enforce`-only, so shadow never changes ranking.
    pub async fn record_memory_activity(
        &self,
        actor_ctx: &crate::ActorContext,
        query: &str,
        actor: &str,
        session_key: &str,
        memories: &[Memory],
        channel: &str,
    ) {
        let hits: Vec<(String, f64)> = memories
            .iter()
            .map(|memory| (memory.id.clone(), memory.score))
            .collect();
        self.record_hit_activity(actor_ctx, query, actor, session_key, &hits, channel)
            .await;
    }

    /// Same as [`Self::record_memory_activity`] for `ask_project` results,
    /// where only the memory/reasoning ids carry dynamics.
    pub async fn record_hit_activity(
        &self,
        actor_ctx: &crate::ActorContext,
        query: &str,
        actor: &str,
        session_key: &str,
        hits: &[(String, f64)],
        channel: &str,
    ) {
        // WQ-14 T1.1: search counters are L0 and always-on; the access-log
        // policy below only decides whether `memory_access` is written.
        ibis_ai::Metrics::global().record_search(hits.len());
        if !access_log_enabled(&self.dynamics) {
            return;
        }
        // `memory_access.memory` is `record<memory>`: `ask_project` also
        // returns file/commit/reasoning hits, which must not poison the batch.
        let hits: Vec<&(String, f64)> = hits
            .iter()
            .filter(|(id, _)| id.starts_with("memory:"))
            .collect();
        let top = self.dynamics.access_log.top_hits.min(hits.len());
        if top == 0 {
            return;
        }
        let session = session_key.trim();
        let session = (!session.is_empty()).then(|| session.to_string());
        let resolved_actor = actor_ctx.resolve_actor(actor);
        let hash = query_hash(query);
        for (id, score) in hits.iter().take(top) {
            if !ibis_db::ids::is_safe_record_id(id) {
                continue;
            }
            self.buffer
                .record_access(AccessEvent {
                    memory: id.clone(),
                    session_key: session.clone(),
                    actor: Some(resolved_actor.clone()).filter(|actor| !actor.is_empty()),
                    channel: channel.to_string(),
                    query_hash: Some(hash.clone()),
                    score: Some(*score),
                })
                .await;
        }
        if top >= 2 && coactivation_enabled(&self.dynamics) {
            let memories: Vec<Memory> = hits
                .iter()
                .take(top)
                .map(|(id, score)| Memory {
                    id: id.clone(),
                    score: *score,
                    ..Default::default()
                })
                .collect();
            self.record_coactivations(&memories, session.as_deref())
                .await;
        }
    }

    async fn record_coactivations(&self, memories: &[Memory], session: Option<&str>) {
        let Some(db) = self.db.as_ref() else {
            return;
        };
        let mut pairs: Vec<(String, String, String)> = Vec::new();
        for (index, left) in memories.iter().enumerate() {
            if !left.id.starts_with("memory:") {
                continue;
            }
            for right in memories.iter().skip(index + 1) {
                if left.id == right.id || !right.id.starts_with("memory:") {
                    continue;
                }
                // The prefetch keys come from `rows::record_id` (plain form);
                // normalize the deterministic id to the same rendering.
                pairs.push((
                    left.id.clone(),
                    right.id.clone(),
                    plain_record_id(&co_activated_edge_id(&left.id, &right.id)),
                ));
            }
        }
        if pairs.is_empty() {
            return;
        }
        let ids = pairs
            .iter()
            .map(|(_, _, id)| record_value(id))
            .collect::<Result<Vec<_>>>();
        let ids = match ids {
            Ok(ids) => Value::from_t(ids),
            Err(err) => {
                tracing::debug!("activity: co-activation ids rejected: {err}");
                return;
            }
        };
        let mut vars = Vars::new();
        vars.insert("ids".to_string(), ids);
        let outcome = db
            .smart_query(
                "SELECT id, synaptic_weight, glial_trace, coactivation_count, \
                 last_coactivated_at, last_session_key, last_decay_at \
                 FROM co_activated WHERE id IN $ids;",
                vars,
            )
            .await;
        let mut states: HashMap<String, SynapseState> = HashMap::new();
        let mut last_decays: HashMap<String, ibis_db::value::Datetime> = HashMap::new();
        match outcome {
            Ok(outcome) => {
                let rows_values = rows::normalize_rows(&outcome).unwrap_or_default();
                for row in rows::object_rows(&rows_values) {
                    let id = rows::record_id(rows::field(row, "id"));
                    if !id.is_empty() {
                        if let Value::Datetime(at) = rows::field(row, "last_decay_at") {
                            last_decays.insert(id.clone(), *at);
                        }
                        states.insert(id, state_from_row(row));
                    }
                }
            }
            Err(err) => {
                tracing::debug!("activity: co-activation prefetch failed (fail-open): {err}");
                return;
            }
        }
        let now = chrono::Utc::now();
        for (from, to, edge_id) in pairs {
            let state = states.get(&edge_id).cloned().unwrap_or_default();
            let next = crate::memory::dynamics::synapse::coactivated(&state, session, now);
            self.buffer
                .record_synapse(SynapseEvent {
                    from,
                    to,
                    state: next,
                    last_decay_at: last_decays.get(&edge_id).copied(),
                })
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_hash_is_stable_and_hex() {
        let hash = query_hash("where is the pricing module");
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(hash, query_hash("where is the pricing module"));
        assert_ne!(hash, query_hash("other"));
    }

    #[test]
    fn record_value_binds_typed_records() {
        assert!(matches!(
            record_value("memory:m1").expect("record"),
            Value::RecordId(_)
        ));
        assert!(record_value("memory:m1; DROP").is_err());
    }

    #[tokio::test]
    async fn hit_activity_ignores_non_memory_sources() {
        let mut service = crate::search::SearchService::new(None, None);
        service.dynamics = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: "enforce".to_string(),
                ..Default::default()
            },
        );
        let hits = vec![
            ("memory:m1".to_string(), 0.9),
            ("reasoning:r1".to_string(), 0.8),
            ("file_chunk:f1".to_string(), 0.7),
        ];
        service
            .record_hit_activity(&crate::ActorContext::LOCAL, "q", "", "s1", &hits, "vector")
            .await;
        // Only the memory hit is eligible for `memory_access`/`co_activated`.
        assert_eq!(service.buffer.len().await, 1);
    }

    /// WQ-14 D5: shadow records `memory_access` events but not co-activations.
    #[tokio::test]
    async fn shadow_buffers_accesses_without_coactivation() {
        let mut service = crate::search::SearchService::new(None, None);
        service.dynamics = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: "shadow".to_string(),
                ..Default::default()
            },
        );
        let hits = vec![
            ("memory:m1".to_string(), 0.9),
            ("memory:m2".to_string(), 0.8),
            ("memory:m3".to_string(), 0.7),
        ];
        service
            .record_hit_activity(&crate::ActorContext::LOCAL, "q", "", "s1", &hits, "vector")
            .await;
        // Three accesses; a co-activation would add three pairs (len 6).
        assert_eq!(service.buffer.len().await, 3);
    }

    /// WQ-14 D5: `mode=off` (or the master flag) keeps the writer silent.
    #[tokio::test]
    async fn off_buffers_no_accesses() {
        let mut service = crate::search::SearchService::new(None, None);
        service.dynamics = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: false,
                mode: "shadow".to_string(),
                ..Default::default()
            },
        );
        let hits = vec![("memory:m1".to_string(), 0.9)];
        service
            .record_hit_activity(&crate::ActorContext::LOCAL, "q", "", "s1", &hits, "vector")
            .await;
        assert_eq!(service.buffer.len().await, 0);
    }

    /// WQ-14 D5: only `enforce` opens the co-activation fold.
    #[test]
    fn access_log_and_coactivation_policy_follow_mode() {
        let shadow = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: "shadow".to_string(),
                ..Default::default()
            },
        );
        assert!(access_log_enabled(&shadow));
        assert!(!coactivation_enabled(&shadow));

        let enforce = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: true,
                mode: "enforce".to_string(),
                ..Default::default()
            },
        );
        assert!(access_log_enabled(&enforce));
        assert!(coactivation_enabled(&enforce));

        let off = crate::memory::dynamics::DynamicsSettings::from_config(
            &ibis_core::config::MemoryDynamicsConfig {
                enabled: false,
                mode: "enforce".to_string(),
                ..Default::default()
            },
        );
        assert!(!access_log_enabled(&off));
        assert!(!coactivation_enabled(&off));
    }
}
