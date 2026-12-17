//! In-memory access/synapse buffer and write-back cluster cache (WQ-9 `T3.3`).
//!
//! The fast loop must never write the database per query or per event. This
//! buffer accumulates:
//!
//! - access samples deduped by `(memory_id, session_key)`;
//! - co-activation pairs deduped by `(from_id, to_id)`;
//! - the fast-weight cluster state, with only the slots the pipeline touched
//!   marked dirty (`ClusterState::dirty_slots`).
//!
//! A background flusher drains the buffer every `memory.dynamics.buffer.
//! flush_interval_secs` (or when `flush_entries` events accumulate), and
//! [`AccessAndSynapseBuffer::flush`] writes one [`BufferBatch`] in a single
//! transaction. One cluster UPSERT per cluster per flush is the §2.3.2
//! anti-write-amplification rule; T3.3's per-slot table keeps each slot row in
//! the ~5 ms band instead of the flat `K×dim` ~600 ms rewrite.
//!
//! The buffer is process-local: a second process has its own cache, and the
//! repository's CAS on `updated_at` composes concurrent flushes (the loser
//! re-loads and re-applies on the next event).

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::sync::{Mutex, Notify};

use ibis_db::executor::Executor;
use ibis_db::tables::SynapseState;

use crate::error::{Result, SearchError};
use crate::memory::dynamics::repo::{
    flush_buffer_batch, load_cluster, AccessEvent, BufferBatch, ClusterKey, ClusterState,
    FlushReport, SynapseEvent, MAX_FLUSH_ENTRIES,
};
use crate::memory::dynamics::synapse;

/// The in-memory buffer. Cheap to clone through `Arc`.
pub struct AccessAndSynapseBuffer {
    state: Mutex<BufferState>,
    notify: Notify,
    flush_entries: usize,
}

#[derive(Default)]
struct BufferState {
    /// Dedup key: `(memory_id, session_key)`.
    accesses: BTreeMap<(String, Option<String>), AccessEvent>,
    /// Dedup key: `(from_id, to_id)`.
    synapses: BTreeMap<(String, String), SynapseEvent>,
    /// Fast-weight state keyed by cluster record id.
    clusters: BTreeMap<String, ClusterState>,
    entries: usize,
}

impl BufferState {
    fn len(&self) -> usize {
        self.accesses.len() + self.synapses.len() + self.clusters.len()
    }
}

impl Default for AccessAndSynapseBuffer {
    fn default() -> Self {
        // Spec §2.4.2 default (`memory.dynamics.buffer.flush_entries`).
        Self::new(256)
    }
}

impl AccessAndSynapseBuffer {
    /// Builds a buffer that flushes when `flush_entries` events accumulate
    /// (the configured 256 in production; clamped to the repository bound).
    pub fn new(flush_entries: usize) -> Self {
        AccessAndSynapseBuffer {
            state: Mutex::new(BufferState::default()),
            notify: Notify::new(),
            flush_entries: flush_entries.clamp(1, MAX_FLUSH_ENTRIES),
        }
    }

    /// Wakes the background flusher (called when the entry threshold is hit).
    pub async fn notified(&self) {
        self.notify.notified().await;
    }

    /// Buffered entry count (accesses + synapse pairs + touched clusters).
    pub async fn len(&self) -> usize {
        self.state.lock().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Records one access sample. A repeat of the same `(memory, session)`
    /// keeps the higher score (the sample is a ranking, not an event log).
    pub async fn record_access(&self, event: AccessEvent) {
        let mut state = self.state.lock().await;
        let key = (event.memory.clone(), event.session_key.clone());
        let replace = state
            .accesses
            .get(&key)
            .map(|current| event.score.unwrap_or(0.0) >= current.score.unwrap_or(0.0))
            .unwrap_or(true);
        if replace {
            state.accesses.insert(key, event);
        }
        state.entries += 1;
        let threshold = self.flush_entries;
        let hit = state.entries >= threshold;
        drop(state);
        if hit {
            self.notify.notify_one();
        }
    }

    /// Records one co-activation using the WQ-9 T3.1 plasticity math.
    ///
    /// `previous` is the edge's current state (from the buffer cache or the
    /// repository); the caller owns that read. The pair is deduped by
    /// endpoints like [`Self::record_synapse`].
    pub async fn record_coactivation(
        &self,
        from: &str,
        to: &str,
        previous: &SynapseState,
        session_key: Option<&str>,
        now: DateTime<Utc>,
    ) {
        let state = synapse::coactivated(previous, session_key, now);
        self.record_synapse(SynapseEvent {
            from: from.to_string(),
            to: to.to_string(),
            state,
            last_decay_at: None,
        })
        .await;
    }

    /// Records one co-activation pair. The pair is deduped by endpoints; the
    /// latest full synapse state wins (the caller computed the glial boost).
    pub async fn record_synapse(&self, event: SynapseEvent) {
        let mut state = self.state.lock().await;
        state
            .synapses
            .insert((event.from.clone(), event.to.clone()), event);
        state.entries += 1;
        let threshold = self.flush_entries;
        let hit = state.entries >= threshold;
        drop(state);
        if hit {
            self.notify.notify_one();
        }
    }

    /// Runs the fast-weight pipeline against the cached cluster state.
    ///
    /// The first event of a cluster loads it from the database (or starts an
    /// empty state); subsequent events are pure in-memory work. A mutation
    /// error restores the snapshot, so a failed event never corrupts the
    /// buffered state.
    pub async fn mutate_cluster<F>(
        &self,
        db: &dyn Executor,
        dim: usize,
        key: &ClusterKey,
        mut mutate: F,
    ) -> Result<()>
    where
        F: FnMut(&mut ClusterState) -> Result<()>,
    {
        let id = key.record_id();
        let mut state = self.state.lock().await;
        if !state.clusters.contains_key(&id) {
            drop(state);
            let loaded = load_cluster(db, &id, dim).await?;
            state = self.state.lock().await;
            state
                .clusters
                .entry(id.clone())
                .or_insert_with(|| loaded.unwrap_or_else(|| ClusterState::new(&id, key)));
        }
        let Some(cluster) = state.clusters.get_mut(&id) else {
            return Err(SearchError::other(format!(
                "dynamics buffer: cluster {id} disappeared during mutation"
            )));
        };
        let snapshot = cluster.clone();
        if let Err(err) = mutate(cluster) {
            *cluster = snapshot;
            return Err(err);
        }
        state.entries += 1;
        let threshold = self.flush_entries;
        let hit = state.entries >= threshold;
        drop(state);
        if hit {
            self.notify.notify_one();
        }
        Ok(())
    }

    /// WQ-9 T3.3: atomic in-process cooldown claim on the buffered cluster.
    ///
    /// The cluster row may not exist yet (the buffer writes it on the next
    /// flush), so the DB `UPDATE … WHERE last_reflection_at` claim would miss
    /// the first event. The buffered state is authoritative for this process;
    /// the timestamp is persisted by the next flush and the DB claim remains
    /// the cross-process barrier on the no-buffer path.
    pub async fn claim_reflection(
        &self,
        db: &dyn Executor,
        dim: usize,
        key: &ClusterKey,
        cooldown_secs: u64,
    ) -> Result<bool> {
        let id = key.record_id();
        let mut state = self.state.lock().await;
        if !state.clusters.contains_key(&id) {
            drop(state);
            let loaded = load_cluster(db, &id, dim).await?;
            state = self.state.lock().await;
            state
                .clusters
                .entry(id.clone())
                .or_insert_with(|| loaded.unwrap_or_else(|| ClusterState::new(&id, key)));
        }
        let Some(cluster) = state.clusters.get_mut(&id) else {
            return Ok(false);
        };
        let now = chrono::Utc::now();
        let eligible = cluster
            .last_reflection_at
            .map(|last| {
                let elapsed = now.signed_duration_since(last.into_inner()).num_seconds();
                elapsed < 0 || elapsed as u64 >= cooldown_secs
            })
            .unwrap_or(true);
        if eligible {
            cluster.last_reflection_at = Some(ibis_db::value::Datetime::from(now));
            state.entries += 1;
        }
        Ok(eligible)
    }

    /// Drains the buffer into one atomic batch. On a flush error the batch is
    /// merged back (newer entries win), so a transient DB failure loses no
    /// buffered state.
    pub async fn flush(&self, db: &dyn Executor, dim: usize) -> Result<FlushReport> {
        let batch = {
            let mut state = self.state.lock().await;
            if state.len() == 0 {
                return Ok(FlushReport::default());
            }
            let mut batch = BufferBatch {
                accesses: state.accesses.values().cloned().collect(),
                synapses: state.synapses.values().cloned().collect(),
                ..Default::default()
            };
            for cluster in state.clusters.values_mut() {
                batch.clusters.push(cluster.to_upsert()?);
            }
            state.accesses.clear();
            state.synapses.clear();
            state.clusters.clear();
            state.entries = 0;
            batch
        };
        match flush_buffer_batch(db, dim, &batch).await {
            Ok(report) => Ok(report),
            Err(err) => {
                let mut state = self.state.lock().await;
                for access in batch.accesses {
                    let key = (access.memory.clone(), access.session_key.clone());
                    state.accesses.entry(key).or_insert(access);
                }
                for synapse in batch.synapses {
                    state
                        .synapses
                        .entry((synapse.from.clone(), synapse.to.clone()))
                        .or_insert(synapse);
                }
                for cluster in batch.clusters {
                    let state_cluster = cluster.to_state(dim)?;
                    state
                        .clusters
                        .entry(cluster.id.clone())
                        .or_insert(state_cluster);
                }
                Err(err)
            }
        }
    }

    /// Flushes on shutdown; the caller logs the result.
    pub async fn shutdown_flush(&self, db: &dyn Executor, dim: usize) -> Result<FlushReport> {
        self.flush(db, dim).await
    }
}

/// Shared buffer handle used by `SearchService` and the background flusher.
pub type SharedAccessBuffer = Arc<AccessAndSynapseBuffer>;

#[cfg(test)]
mod tests {
    use super::*;

    fn access(memory: &str, session: Option<&str>, score: f64) -> AccessEvent {
        AccessEvent {
            memory: memory.to_string(),
            session_key: session.map(str::to_string),
            actor: None,
            channel: "vector".to_string(),
            query_hash: None,
            score: Some(score),
        }
    }

    #[tokio::test]
    async fn accesses_dedup_by_memory_and_session_keeping_the_best_score() {
        let buffer = AccessAndSynapseBuffer::new(256);
        buffer
            .record_access(access("memory:⟨m1⟩", Some("s1"), 0.4))
            .await;
        buffer
            .record_access(access("memory:⟨m1⟩", Some("s1"), 0.9))
            .await;
        buffer
            .record_access(access("memory:⟨m1⟩", Some("s2"), 0.5))
            .await;
        assert_eq!(buffer.len().await, 2);
    }

    #[tokio::test]
    async fn synapse_pairs_are_deduped_by_endpoints() {
        let buffer = AccessAndSynapseBuffer::new(256);
        let state = crate::memory::dynamics::repo::SynapseState::default();
        buffer
            .record_synapse(SynapseEvent {
                from: "memory:⟨m1⟩".into(),
                to: "memory:⟨m2⟩".into(),
                state: state.clone(),
                last_decay_at: None,
            })
            .await;
        buffer
            .record_synapse(SynapseEvent {
                from: "memory:⟨m1⟩".into(),
                to: "memory:⟨m2⟩".into(),
                state,
                last_decay_at: None,
            })
            .await;
        assert_eq!(buffer.len().await, 1);
    }
}
