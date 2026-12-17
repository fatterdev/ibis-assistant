//! Spool writer, replay drainer, rotation and quota (WQ-11 `T1.2`).
//!
//! The spool is the durability boundary between the async ingest endpoint and
//! the file-first log tree (WQ-11 §3.2/§3.3). It is **transient**: it holds a
//! batch only until the single drainer appends it to the active log, then the
//! batch is marked `.done` and pruned. It is not a log store and it is not
//! queryable.
//!
//! ```text
//! <spool_root>/<project>/<source>/<seq>-<batch_id>.ndjson.tmp   write in progress
//!                                        ...ndjson.ready          durable, awaiting drain
//!                                        ...ndjson.done           appended, retention 1h
//!                                        ...ndjson.bad            corrupt, kept for inspection
//!
//! <logs_root>/_ingest/<project>/<source>/<YYYY-MM-DD>.log        rotate=daily
//!                                        <YYYY-MM-DD>-<part>.log rotate=size
//!                                        active.log             rotate=off
//! ```
//!
//! Invariants:
//! - **One writer per process.** The spool assumes a single process writes a
//!   given source; the cross-process `log_ingest:<source>` lease is WQ-10
//!   `T4.1`, not this task. Two processes sharing one spool root can reuse a
//!   sequence number; two drainers can append the same `.ready` twice.
//! - **Atomic batch files.** A batch is written to `.ndjson.tmp`, optionally
//!   fsynced (`log_ingestion.spool.fsync`), then renamed to `.ndjson.ready`.
//!   The ingest endpoint answers 202 only after the rename, so a `.ready`
//!   file is always complete.
//! - **Crash window.** The drainer appends to the active log, fsyncs, then
//!   renames `.ready` → `.done`. A crash between the append and the rename
//!   replays the batch: **duplicate lines are possible** at the file layer.
//!   HTTP retries are deduped by `batch_id` in `log_ingest_batch` (WQ-11
//!   `T1.4`); the `.done` file name keeps the batch id for forensics. Closing
//!   this file-layer window needs a durable drainer ledger and is deliberately
//!   not coupled to the DB here (the spool must work with no DB).
//! - **Quota.** `log_ingestion.spool.quota_bytes` (`0` = unlimited) bounds the
//!   pending `.tmp`/`.ready` bytes. The counter is seeded by a walk at
//!   [`Spool::open`] and updated atomically on every write/consume. `.done`
//!   files are not counted: their size is bounded by the retention sweep.
//! - **Replay.** [`Spool::drain_once`] scans every `.ready` file in numeric
//!   sequence order per source, so a restart drains what a crash left behind
//!   before (or while) new batches are accepted.
//!
//! Path safety: `project` and `source` are strictly sanitized by
//! [`sanitize_component`] — absolute paths and `.`/`..` components are
//! rejected, separators and control characters become `_`, Windows reserved
//! device names are prefixed, and the length is bounded. The sanitized names
//! are the on-disk identity, so `acme/api` and `acme\api` share one spool
//! directory and one sequence.
//!
//! File-first ownership (WQ-11 §3.2, `T1.3`):
//! - `logs_root/_ingest/**` is **Ibis-owned**: the drainer creates, appends and
//!   rotates it; nothing outside this module writes there.
//! - `logs_root/<project>/**` is **application-owned**: the drainer never
//!   touches it (no append, no rotation, no truncation). It is only read by
//!   the watcher, exactly as before.
//! - **One channel per source.** A source is analyzed once: either the
//!   application writes its own file under `logs_root` (watcher channel) or it
//!   ships the same lines to `/api/v1/logs/ingest` (spool → `_ingest` →
//!   watcher). Doing both duplicates every line and every anomaly; the
//!   producer must pick one. The spool cannot detect the other channel: the
//!   app-owned path is not part of the ingest contract.
//! - The active log names (`<date>.log`, `<date>-<part>.log`, `active.log`)
//!   repeat across sources, so the analyzer identifies `_ingest` files by
//!   `<project>__<source>__<file>` (`analyzer::ingest_log_identity`) and each
//!   source keeps its own tailer offset. App-owned logs keep the historical
//!   basename identity (re-keyed by WQ-11 `T2.1`).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ibis_core::config::{Config, LogSpoolRotate, LOG_SPOOL_ROTATE_MAX_BYTES_DEFAULT};
use thiserror::Error;

/// Default delay between two background drain passes.
pub const DEFAULT_DRAIN_INTERVAL: Duration = Duration::from_secs(1);

/// How long a consumed `.done` batch is kept before the sweep removes it.
pub const DONE_RETENTION: Duration = Duration::from_secs(3600);

/// How long an abandoned `.tmp` batch (a crashed write) is kept before the
/// sweep removes it. It is never drained: only a rename makes a batch
/// visible to the drainer.
pub const STALE_TMP_RETENTION: Duration = Duration::from_secs(3600);

/// Maximum characters of one sanitized `project`/`source` component. Matches
/// the HTTP layer identifier bound and keeps the spool path well inside the
/// Windows `MAX_PATH` budget.
pub const MAX_COMPONENT_CHARS: usize = 128;

const SEQ_WIDTH: usize = 20;
const TMP_SUFFIX: &str = ".ndjson.tmp";
const READY_SUFFIX: &str = ".ndjson.ready";
const DONE_SUFFIX: &str = ".ndjson.done";
const BAD_SUFFIX: &str = ".ndjson.bad";

/// Typed spool failures. The HTTP layer maps [`SpoolError::QuotaExceeded`] and
/// [`SpoolError::Io`] to a `503` with `Retry-After: 1`.
#[derive(Debug, Error)]
pub enum SpoolError {
    #[error("spool io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("spool encode/decode error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid spool path component {value:?}: {reason}")]
    InvalidComponent { value: String, reason: &'static str },
    #[error("spool quota exceeded: {used} used + {requested} requested > {quota} bytes")]
    QuotaExceeded {
        used: u64,
        requested: u64,
        quota: u64,
    },
    #[error("spool error: {0}")]
    Other(String),
}

/// Resolved spool settings (one value per `log_ingestion.spool.*` knob plus
/// the derived roots).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolOptions {
    /// Where `.tmp`/`.ready`/`.done` batch files live.
    pub spool_root: PathBuf,
    /// Where the drainer appends the active logs (`<logs_root>/_ingest`).
    pub ingest_root: PathBuf,
    /// Pending-bytes quota; `0` = unlimited.
    pub quota_bytes: u64,
    /// fsync every batch file and active-log append before acknowledging.
    pub fsync: bool,
    /// Active-log rotation policy.
    pub rotate: LogSpoolRotate,
    /// `rotate=size` maximum bytes per active log (`0` is normalized to the
    /// default by [`SpoolOptions::from_config`]).
    pub rotate_max_bytes: u64,
}

impl SpoolOptions {
    /// Resolves the options from the live config. An empty `spool.dir` means
    /// `<logs_root>/_spool`; `rotate_max_bytes=0` falls back to the 64 MiB
    /// default. Unknown `rotate` values were already normalized by the config
    /// loader; [`LogSpoolConfig::resolve_rotate`] keeps this call total.
    ///
    /// [`LogSpoolConfig::resolve_rotate`]: ibis_core::config::LogSpoolConfig::resolve_rotate
    pub fn from_config(cfg: &Config) -> Self {
        let logs_root = Path::new(cfg.logs_root.trim());
        let dir = cfg.log_ingestion.spool.dir.trim();
        let spool_root = if dir.is_empty() {
            logs_root.join("_spool")
        } else {
            PathBuf::from(dir)
        };
        let rotate = cfg.log_ingestion.spool.resolve_rotate().0;
        let rotate_max_bytes = match cfg.log_ingestion.spool.rotate_max_bytes {
            0 => LOG_SPOOL_ROTATE_MAX_BYTES_DEFAULT,
            bytes => bytes,
        };
        SpoolOptions {
            spool_root,
            ingest_root: logs_root.join("_ingest"),
            quota_bytes: cfg.log_ingestion.spool.quota_bytes,
            fsync: cfg.log_ingestion.spool.fsync,
            rotate,
            rotate_max_bytes,
        }
    }
}

/// What one drain pass did. `skipped` is `true` when another pass already
/// holds the in-process drain guard (the pass is serialized, never concurrent).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DrainOutcome {
    pub batches: usize,
    pub lines: u64,
    pub bytes: u64,
    pub corrupt: usize,
    pub pruned_done: usize,
    pub pruned_stale_tmp: usize,
    pub skipped: bool,
}

/// The spool: writer + drainer over one shared quota counter.
///
/// Build it once per process ([`Spool::from_config`]), hand an `Arc` to the
/// ingest writer and to [`Spool::spawn_drainer`].
pub struct Spool {
    options: SpoolOptions,
    /// Pending bytes (`.tmp` + `.ready`), seeded by the open-time walk.
    used_bytes: AtomicU64,
    /// Next sequence per sanitized source directory. Lazily seeded by
    /// scanning the directory, then monotonic for the process lifetime.
    sequences: Mutex<HashMap<PathBuf, u64>>,
    /// Serializes [`Spool::drain_once`] inside the process.
    drain_guard: Mutex<()>,
}

impl Spool {
    /// Opens the spool: creates both roots and seeds the quota counter from
    /// the pending files already on disk (crash replay budget).
    pub fn open(options: SpoolOptions) -> Result<Self, SpoolError> {
        fs::create_dir_all(&options.spool_root)?;
        fs::create_dir_all(&options.ingest_root)?;
        let used = pending_bytes_under(&options.spool_root)?;
        Ok(Spool {
            options,
            used_bytes: AtomicU64::new(used),
            sequences: Mutex::new(HashMap::new()),
            drain_guard: Mutex::new(()),
        })
    }

    /// [`Spool::open`] with the options resolved from `cfg`.
    pub fn from_config(cfg: &Config) -> Result<Self, SpoolError> {
        Spool::open(SpoolOptions::from_config(cfg))
    }

    /// Resolved options (roots, quota, rotation).
    pub fn options(&self) -> &SpoolOptions {
        &self.options
    }

    /// `<spool_root>` — the `.tmp`/`.ready`/`.done` tree.
    pub fn spool_root(&self) -> &Path {
        &self.options.spool_root
    }

    /// `<logs_root>/_ingest` — where the drainer appends the active logs.
    pub fn ingest_root(&self) -> &Path {
        &self.options.ingest_root
    }

    /// Bytes currently charged against the quota (`.tmp` + `.ready`).
    pub fn pending_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::SeqCst)
    }

    /// Durably writes one batch and returns the `.ready` path.
    ///
    /// The file name is `<seq>-<batch_id>.ndjson.tmp`; after the optional
    /// fsync it is renamed to `.ndjson.ready`. On any failure the `.tmp` is
    /// removed and the quota reservation is released, so a rejected request
    /// leaves nothing behind.
    pub fn write_batch(
        &self,
        project: &str,
        source: &str,
        batch_id: &str,
        lines: &[String],
    ) -> Result<PathBuf, SpoolError> {
        let project = sanitize_component(project)?;
        let source = sanitize_component(source)?;
        let batch_id = sanitize_batch_id(batch_id);
        let dir = self.options.spool_root.join(&project).join(&source);
        fs::create_dir_all(&dir)?;

        let payload = encode_lines(lines)?;
        let bytes = payload.len() as u64;
        self.reserve(bytes)?;

        let written = (|| -> Result<PathBuf, SpoolError> {
            let seq = self.next_sequence(&dir)?;
            let stem = format!("{seq:0SEQ_WIDTH$}-{batch_id}");
            let tmp = dir.join(format!("{stem}{TMP_SUFFIX}"));
            let ready = dir.join(format!("{stem}{READY_SUFFIX}"));
            self.write_atomic(&tmp, &ready, &payload)?;
            Ok(ready)
        })();

        if written.is_err() {
            self.release(bytes);
        }
        written
    }

    /// One replay/drain pass. Consumes every `.ready` batch in sequence order
    /// per source, appends the decoded lines to the active log, fsyncs when
    /// configured and renames the batch to `.done`. Also prunes expired
    /// `.done` files and abandoned `.tmp` files.
    ///
    /// `now` drives the rotation date and the retention comparison, so tests
    /// can pin or advance the clock. The pass is serialized: a concurrent
    /// caller gets [`DrainOutcome::skipped`].
    pub fn drain_once(&self, now: DateTime<Utc>) -> Result<DrainOutcome, SpoolError> {
        // Serialized in-process; a poisoned guard still drains (a panic in a
        // previous pass must not wedge the spool).
        let _guard = match self.drain_guard.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Ok(DrainOutcome {
                    skipped: true,
                    ..DrainOutcome::default()
                })
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        };
        let mut outcome = DrainOutcome::default();
        self.prune(&now, &mut outcome)?;
        for (dir, project, source) in self.source_dirs()? {
            self.drain_source(&dir, &project, &source, now, &mut outcome)?;
        }
        Ok(outcome)
    }

    /// [`Spool::drain_once`] with the wall clock.
    pub fn drain_now(&self) -> Result<DrainOutcome, SpoolError> {
        self.drain_once(Utc::now())
    }

    /// Spawns the single background drainer: drain immediately (boot replay),
    /// then every `interval`. Each pass runs on the blocking pool.
    pub fn spawn_drainer(self: Arc<Self>, interval: Duration) -> tokio::task::JoinHandle<()> {
        let interval = interval.max(Duration::from_millis(50));
        tokio::spawn(async move {
            loop {
                let spool = self.clone();
                match tokio::task::spawn_blocking(move || spool.drain_now()).await {
                    Ok(Ok(outcome)) => {
                        if outcome.batches > 0 || outcome.corrupt > 0 {
                            tracing::debug!(
                                "Spool drain: {} batches, {} lines, {} corrupt",
                                outcome.batches,
                                outcome.lines,
                                outcome.corrupt
                            );
                        }
                    }
                    Ok(Err(e)) => tracing::warn!("Spool drain failed: {e}"),
                    Err(e) => tracing::warn!("Spool drain task failed: {e}"),
                }
                tokio::time::sleep(interval).await;
            }
        })
    }

    fn write_atomic(&self, tmp: &Path, ready: &Path, payload: &[u8]) -> Result<(), SpoolError> {
        let result = (|| -> Result<(), SpoolError> {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(tmp)?;
            file.write_all(payload)?;
            if self.options.fsync {
                file.sync_all()?;
            }
            drop(file);
            // A leftover target cannot exist (the sequence is unique), but a
            // manual replay could plant one; rename over it deterministically.
            if ready.exists() {
                let _ = fs::remove_file(ready);
            }
            fs::rename(tmp, ready)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }

    fn next_sequence(&self, dir: &Path) -> Result<u64, SpoolError> {
        let mut sequences = self
            .sequences
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(next) = sequences.get_mut(dir) {
            let seq = *next;
            *next = next.saturating_add(1);
            return Ok(seq);
        }
        let seq = max_sequence(dir)?.saturating_add(1).max(1);
        sequences.insert(dir.to_path_buf(), seq.saturating_add(1));
        Ok(seq)
    }

    fn reserve(&self, bytes: u64) -> Result<(), SpoolError> {
        let quota = self.options.quota_bytes;
        let mut current = self.used_bytes.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_add(bytes);
            if quota != 0 && next > quota {
                return Err(SpoolError::QuotaExceeded {
                    used: current,
                    requested: bytes,
                    quota,
                });
            }
            match self.used_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    fn release(&self, bytes: u64) {
        let mut current = self.used_bytes.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_sub(bytes);
            match self.used_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// `(source dir, sanitized project, sanitized source)` for every
    /// `<spool_root>/<project>/<source>/` directory, sorted for determinism.
    fn source_dirs(&self) -> Result<Vec<(PathBuf, String, String)>, SpoolError> {
        let mut dirs = Vec::new();
        for project_entry in fs::read_dir(&self.options.spool_root)? {
            let project_entry = project_entry?;
            if !project_entry.file_type()?.is_dir() {
                continue;
            }
            let project = project_entry.file_name().to_string_lossy().into_owned();
            for source_entry in fs::read_dir(project_entry.path())? {
                let source_entry = source_entry?;
                if !source_entry.file_type()?.is_dir() {
                    continue;
                }
                let source = source_entry.file_name().to_string_lossy().into_owned();
                dirs.push((source_entry.path(), project.clone(), source));
            }
        }
        dirs.sort();
        Ok(dirs)
    }

    fn drain_source(
        &self,
        dir: &Path,
        project: &str,
        source: &str,
        now: DateTime<Utc>,
        outcome: &mut DrainOutcome,
    ) -> Result<(), SpoolError> {
        for ready in ready_batches(dir)? {
            let bytes = fs::metadata(&ready).map(|meta| meta.len()).unwrap_or(0);
            let payload = fs::read(&ready)?;
            let lines = match decode_lines(&payload) {
                Ok(lines) => lines,
                Err(e) => {
                    // A batch we cannot decode can never be replayed: quarantine
                    // it instead of retrying forever, and give the quota back.
                    tracing::error!("Spool batch {} is corrupt: {e}", ready.display());
                    let _ = rename_with_suffix(&ready, READY_SUFFIX, BAD_SUFFIX);
                    self.release(bytes);
                    outcome.corrupt += 1;
                    continue;
                }
            };

            let mut body = Vec::with_capacity(payload.len());
            for line in &lines {
                body.extend_from_slice(line.as_bytes());
                body.push(b'\n');
            }
            let target = self.active_log_path(project, source, now, body.len() as u64)?;
            append_all(&target, &body, self.options.fsync)?;
            rename_with_suffix(&ready, READY_SUFFIX, DONE_SUFFIX)?;
            self.release(bytes);
            outcome.batches += 1;
            outcome.lines += lines.len() as u64;
            outcome.bytes += bytes;
        }
        Ok(())
    }

    fn active_log_path(
        &self,
        project: &str,
        source: &str,
        now: DateTime<Utc>,
        append_bytes: u64,
    ) -> Result<PathBuf, SpoolError> {
        let dir = self.options.ingest_root.join(project).join(source);
        fs::create_dir_all(&dir)?;
        let day = now.format("%Y-%m-%d").to_string();
        let path = match self.options.rotate {
            LogSpoolRotate::Off => dir.join("active.log"),
            LogSpoolRotate::Daily => dir.join(format!("{day}.log")),
            LogSpoolRotate::Size => {
                let max = self.options.rotate_max_bytes.max(1);
                let part = next_part(&dir, &day, max, append_bytes)?;
                dir.join(format!("{day}-{part:04}.log"))
            }
        };
        Ok(path)
    }

    fn prune(&self, now: &DateTime<Utc>, outcome: &mut DrainOutcome) -> Result<(), SpoolError> {
        let now_secs = now.timestamp();
        for (dir, _, _) in self.source_dirs()? {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_done = name.ends_with(DONE_SUFFIX);
                let is_stale_tmp = name.ends_with(TMP_SUFFIX);
                if !is_done && !is_stale_tmp {
                    continue;
                }
                let limit = if is_done {
                    DONE_RETENTION
                } else {
                    STALE_TMP_RETENTION
                };
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let Ok(modified) = meta.modified() else {
                    continue;
                };
                let modified: DateTime<Utc> = modified.into();
                if now_secs.saturating_sub(modified.timestamp()) < limit.as_secs() as i64 {
                    continue;
                }
                if fs::remove_file(entry.path()).is_ok() {
                    if is_done {
                        outcome.pruned_done += 1;
                    } else {
                        // The open-time walk counted this `.tmp`; give it back.
                        self.release(meta.len());
                        outcome.pruned_stale_tmp += 1;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Sanitizes one `project`/`source` component into a safe single path
/// component.
///
/// Rejected (no path is created): empty, absolute paths (`/x`, `\x`,
/// `C:\x`, `C:x`), and any `/`- or `\`-separated part equal to `.` or `..`.
/// Separators, drive colons, NULs and control characters become `_`; trailing
/// dots/spaces (silently stripped by Windows) are trimmed; Windows reserved
/// device names are prefixed with `_`; the result is bounded to
/// [`MAX_COMPONENT_CHARS`] characters.
pub fn sanitize_component(raw: &str) -> Result<String, SpoolError> {
    let trimmed = raw.trim();
    let invalid = |reason: &'static str| SpoolError::InvalidComponent {
        value: raw.to_string(),
        reason,
    };
    if trimmed.is_empty() {
        return Err(invalid("empty"));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(invalid("absolute path"));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(invalid("absolute path"));
    }
    if trimmed
        .split(['/', '\\'])
        .any(|part| part == "." || part == "..")
    {
        return Err(invalid("traversal component"));
    }
    if trimmed.contains('\0') {
        return Err(invalid("NUL byte"));
    }

    let mut sanitized = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            '/' | '\\' | ':' => sanitized.push('_'),
            ch if ch.is_control() => sanitized.push('_'),
            ch => sanitized.push(ch),
        }
    }
    let sanitized = sanitized.trim_end_matches(['.', ' ']).to_string();
    let mut sanitized = if sanitized.is_empty() {
        "_".to_string()
    } else {
        sanitized
    };
    if is_windows_reserved(&sanitized) {
        sanitized.insert(0, '_');
    }
    if sanitized.chars().count() > MAX_COMPONENT_CHARS {
        sanitized = sanitized.chars().take(MAX_COMPONENT_CHARS).collect();
    }
    Ok(sanitized)
}

/// `true` for the DOS device names Windows refuses to create.
fn is_windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && bytes[3].is_ascii_digit()
        && bytes[3] != b'0'
}

/// Keeps only `[A-Za-z0-9._-]` in the file-name part of a batch, so an
/// `Idempotency-Key` cannot inject separators. Empty becomes `batch`.
fn sanitize_batch_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out == "." || out == ".." {
        out = "batch".to_string();
    }
    if out.chars().count() > MAX_COMPONENT_CHARS {
        out = out.chars().take(MAX_COMPONENT_CHARS).collect();
    }
    out
}

/// One JSON string per line; decoding is the exact inverse.
fn encode_lines(lines: &[String]) -> Result<Vec<u8>, SpoolError> {
    let mut payload = Vec::new();
    for line in lines {
        serde_json::to_writer(&mut payload, line)?;
        payload.push(b'\n');
    }
    Ok(payload)
}

fn decode_lines(payload: &[u8]) -> Result<Vec<String>, SpoolError> {
    let text = std::str::from_utf8(payload)
        .map_err(|e| SpoolError::Other(format!("batch is not UTF-8: {e}")))?;
    let mut lines = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        lines.push(serde_json::from_str(line)?);
    }
    Ok(lines)
}

fn pending_bytes_under(root: &Path) -> Result<u64, SpoolError> {
    let mut total = 0u64;
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|e| SpoolError::Other(format!("spool walk failed: {e}")))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name.ends_with(READY_SUFFIX) || name.ends_with(TMP_SUFFIX) {
            total = total.saturating_add(entry.metadata().map(|meta| meta.len()).unwrap_or(0));
        }
    }
    Ok(total)
}

fn max_sequence(dir: &Path) -> Result<u64, SpoolError> {
    let mut max = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.ends_with(TMP_SUFFIX)
            || name.ends_with(READY_SUFFIX)
            || name.ends_with(DONE_SUFFIX)
            || name.ends_with(BAD_SUFFIX))
        {
            continue;
        }
        max = max.max(sequence_of(&name));
    }
    Ok(max)
}

fn sequence_of(name: &str) -> u64 {
    name.split_once('-')
        .and_then(|(seq, _)| seq.parse::<u64>().ok())
        .unwrap_or(0)
}

fn path_sequence(path: &Path) -> u64 {
    path.file_name()
        .map(|name| sequence_of(&name.to_string_lossy()))
        .unwrap_or(0)
}

fn ready_batches(dir: &Path) -> Result<Vec<PathBuf>, SpoolError> {
    let mut batches = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(READY_SUFFIX) {
            batches.push(entry.path());
        }
    }
    batches.sort_by(|a, b| {
        path_sequence(a)
            .cmp(&path_sequence(b))
            .then_with(|| a.cmp(b))
    });
    Ok(batches)
}

fn next_part(dir: &Path, day: &str, max_bytes: u64, append_bytes: u64) -> Result<u32, SpoolError> {
    let mut max_part = 0u32;
    let mut max_size = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name
            .strip_prefix(day)
            .and_then(|rest| rest.strip_prefix('-'))
        else {
            continue;
        };
        let Some(part) = rest.strip_suffix(".log") else {
            continue;
        };
        if part.len() != 4 || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(part) = part.parse::<u32>() else {
            continue;
        };
        if part >= max_part {
            max_part = part;
            max_size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        }
    }
    if max_part == 0 {
        return Ok(1);
    }
    if max_size.saturating_add(append_bytes) > max_bytes {
        Ok(max_part.saturating_add(1))
    } else {
        Ok(max_part)
    }
}

fn append_all(path: &Path, body: &[u8], fsync: bool) -> Result<(), SpoolError> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(body)?;
    if fsync {
        file.sync_all()?;
    }
    Ok(())
}

fn rename_with_suffix(path: &Path, from: &str, to: &str) -> Result<PathBuf, SpoolError> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let renamed = match name.strip_suffix(from) {
        Some(stem) => format!("{stem}{to}"),
        None => format!("{name}{to}"),
    };
    let target = path.with_file_name(renamed);
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(path, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(root: &Path) -> SpoolOptions {
        SpoolOptions {
            spool_root: root.join("spool"),
            ingest_root: root.join("logs").join("_ingest"),
            quota_bytes: 0,
            fsync: true,
            rotate: LogSpoolRotate::Daily,
            rotate_max_bytes: 64 * 1024 * 1024,
        }
    }

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn source_dir(spool: &Spool, project: &str, source: &str) -> PathBuf {
        spool.spool_root().join(project).join(source)
    }

    fn files_with_suffix(dir: &Path, suffix: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(suffix))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn write_is_atomic_and_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::open(options(tmp.path())).unwrap();
        let original = lines(&["plain", "with \"quotes\" and \\slashes\\", "日本語 ✓"]);

        let ready = spool
            .write_batch("acme/api", "orders.log", "batch-1", &original)
            .unwrap();

        assert_eq!(
            ready.parent().unwrap().to_path_buf(),
            source_dir(&spool, "acme_api", "orders.log")
        );
        assert!(ready.to_string_lossy().ends_with(".ndjson.ready"));
        assert!(files_with_suffix(ready.parent().unwrap(), TMP_SUFFIX).is_empty());
        assert_eq!(
            files_with_suffix(ready.parent().unwrap(), READY_SUFFIX),
            vec![ready.file_name().unwrap().to_string_lossy().into_owned()]
        );

        let payload = fs::read(&ready).unwrap();
        assert_eq!(decode_lines(&payload).unwrap(), original);
        assert_eq!(
            spool.pending_bytes(),
            payload.len() as u64,
            "the ready file is charged against the quota"
        );
    }

    #[test]
    fn quota_is_enforced_and_cleans_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        let first = lines(&["first line"]);
        let first_bytes = encode_lines(&first).unwrap().len() as u64;
        let mut opts = options(tmp.path());
        opts.quota_bytes = first_bytes;
        let spool = Spool::open(opts).unwrap();

        spool
            .write_batch("acme", "app.log", "batch-1", &first)
            .unwrap();
        let error = spool
            .write_batch("acme", "app.log", "batch-2", &lines(&["second line"]))
            .unwrap_err();
        assert!(matches!(error, SpoolError::QuotaExceeded { .. }));
        assert_eq!(spool.pending_bytes(), first_bytes);

        let dir = source_dir(&spool, "acme", "app.log");
        assert!(
            files_with_suffix(&dir, TMP_SUFFIX).is_empty(),
            "no .tmp left"
        );
        assert_eq!(files_with_suffix(&dir, READY_SUFFIX).len(), 1);

        // quota=0 is unlimited.
        let unlimited = Spool::open(SpoolOptions {
            quota_bytes: 0,
            ..options(tmp.path())
        })
        .unwrap();
        unlimited
            .write_batch("acme", "big.log", "batch-1", &lines(&["x"; 4096]))
            .unwrap();
    }

    #[test]
    fn sanitization_rejects_traversal_and_absolute_paths() {
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "a/../b",
            "../escape",
            "..\\escape",
            "/etc/passwd",
            "\\server\\share",
            "C:\\windows",
            "c:relative",
        ] {
            assert!(sanitize_component(bad).is_err(), "{bad:?} must be rejected");
        }

        assert_eq!(sanitize_component("acme/api").unwrap(), "acme_api");
        assert_eq!(sanitize_component("acme\\api").unwrap(), "acme_api");
        assert_eq!(sanitize_component(" orders.log ").unwrap(), "orders.log");
        assert_eq!(sanitize_component("con").unwrap(), "_con");
        assert_eq!(sanitize_component("aux.log").unwrap(), "_aux.log");
        assert_eq!(sanitize_component("trailing.").unwrap(), "trailing");
        assert_eq!(
            sanitize_component(&"x".repeat(MAX_COMPONENT_CHARS + 10))
                .unwrap()
                .chars()
                .count(),
            MAX_COMPONENT_CHARS
        );

        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::open(options(tmp.path())).unwrap();
        assert!(spool
            .write_batch("..", "app.log", "batch", &lines(&["x"]))
            .is_err());
        assert_eq!(spool.pending_bytes(), 0);
        assert!(spool.spool_root().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn sequence_continues_across_writer_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let first = {
            let spool = Spool::open(options(tmp.path())).unwrap();
            (1..=3)
                .map(|index| {
                    spool
                        .write_batch("acme", "app.log", &format!("b{index}"), &lines(&["x"]))
                        .unwrap()
                })
                .collect::<Vec<_>>()
        };
        assert!(first[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("00000000000000000001-"));

        let spool = Spool::open(options(tmp.path())).unwrap();
        let fourth = spool
            .write_batch("acme", "app.log", "b4", &lines(&["x"]))
            .unwrap();
        assert!(
            fourth
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("00000000000000000004-"),
            "a restarted writer must continue after the highest existing sequence"
        );
    }

    #[test]
    fn replay_drains_ready_in_sequence_order() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let spool = Spool::open(options(tmp.path())).unwrap();
            spool
                .write_batch("acme/api", "orders.log", "b1", &lines(&["one", "two"]))
                .unwrap();
            spool
                .write_batch("acme/api", "orders.log", "b2", &lines(&["three"]))
                .unwrap();
            spool
                .write_batch("acme/api", "orders.log", "b3", &lines(&["four"]))
                .unwrap();
        } // drop the writer before any drain: the crash window

        let spool = Spool::open(options(tmp.path())).unwrap();
        let now = Utc::now();
        let outcome = spool.drain_once(now).unwrap();
        assert_eq!(outcome.batches, 3);
        assert_eq!(outcome.lines, 4);
        assert_eq!(outcome.corrupt, 0);
        assert_eq!(spool.pending_bytes(), 0);

        let dir = source_dir(&spool, "acme_api", "orders.log");
        assert!(files_with_suffix(&dir, READY_SUFFIX).is_empty());
        assert_eq!(files_with_suffix(&dir, DONE_SUFFIX).len(), 3);

        let active = spool
            .ingest_root()
            .join("acme_api")
            .join("orders.log")
            .join(format!("{}.log", now.format("%Y-%m-%d")));
        assert_eq!(
            fs::read_to_string(active).unwrap(),
            "one\ntwo\nthree\nfour\n"
        );
    }

    #[test]
    fn daily_rotation_uses_the_drain_date() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::open(options(tmp.path())).unwrap();
        let day = DateTime::parse_from_rfc3339("2026-11-17T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        spool
            .write_batch("acme", "app.log", "b1", &lines(&["hello"]))
            .unwrap();
        spool.drain_once(day).unwrap();

        let active = spool
            .ingest_root()
            .join("acme")
            .join("app.log")
            .join("2026-11-17.log");
        assert_eq!(fs::read_to_string(active).unwrap(), "hello\n");
    }

    #[test]
    fn size_rotation_opens_a_new_part_when_full() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::open(SpoolOptions {
            rotate: LogSpoolRotate::Size,
            rotate_max_bytes: 12,
            ..options(tmp.path())
        })
        .unwrap();
        let day = Utc::now();
        for (index, line) in ["aaaa", "bbbb", "cccc"].iter().enumerate() {
            spool
                .write_batch("acme", "app.log", &format!("b{index}"), &lines(&[line]))
                .unwrap();
            spool.drain_once(day).unwrap();
        }

        let dir = spool.ingest_root().join("acme").join("app.log");
        let day = day.format("%Y-%m-%d");
        assert_eq!(
            fs::read_to_string(dir.join(format!("{day}-0001.log"))).unwrap(),
            "aaaa\nbbbb\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join(format!("{day}-0002.log"))).unwrap(),
            "cccc\n"
        );
    }

    #[test]
    fn off_rotation_uses_active_log() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::open(SpoolOptions {
            rotate: LogSpoolRotate::Off,
            ..options(tmp.path())
        })
        .unwrap();
        spool
            .write_batch("acme", "app.log", "b1", &lines(&["hello"]))
            .unwrap();
        spool.drain_once(Utc::now()).unwrap();
        let active = spool
            .ingest_root()
            .join("acme")
            .join("app.log")
            .join("active.log");
        assert_eq!(fs::read_to_string(active).unwrap(), "hello\n");
    }

    #[test]
    fn done_and_stale_tmp_are_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::open(options(tmp.path())).unwrap();
        let now = Utc::now();
        spool
            .write_batch("acme", "app.log", "b1", &lines(&["hello"]))
            .unwrap();
        spool.drain_once(now).unwrap();

        let dir = source_dir(&spool, "acme", "app.log");
        assert_eq!(files_with_suffix(&dir, DONE_SUFFIX).len(), 1);
        fs::write(dir.join("00000000000000000099-stale.ndjson.tmp"), b"junk").unwrap();

        let outcome = spool.drain_once(now + chrono::Duration::hours(2)).unwrap();
        assert_eq!(outcome.pruned_done, 1);
        assert_eq!(outcome.pruned_stale_tmp, 1);
        assert!(files_with_suffix(&dir, DONE_SUFFIX).is_empty());
        assert!(files_with_suffix(&dir, TMP_SUFFIX).is_empty());
        assert_eq!(spool.pending_bytes(), 0);
    }

    #[test]
    fn corrupt_ready_is_quarantined_and_quota_released() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::open(options(tmp.path())).unwrap();
        let ready = spool
            .write_batch("acme", "app.log", "b1", &lines(&["hello"]))
            .unwrap();
        fs::write(&ready, b"{not json}\n").unwrap();

        let outcome = spool.drain_once(Utc::now()).unwrap();
        assert_eq!(outcome.corrupt, 1);
        assert_eq!(outcome.batches, 0);
        assert_eq!(spool.pending_bytes(), 0);
        let dir = ready.parent().unwrap();
        assert!(files_with_suffix(dir, READY_SUFFIX).is_empty());
        assert_eq!(files_with_suffix(dir, BAD_SUFFIX).len(), 1);
    }

    #[test]
    fn options_resolve_from_config_defaults() {
        let mut cfg = Config {
            logs_root: "/tmp/ibis-logs".to_string(),
            ..Config::default()
        };
        let opts = SpoolOptions::from_config(&cfg);
        assert_eq!(opts.spool_root, PathBuf::from("/tmp/ibis-logs/_spool"));
        assert_eq!(opts.ingest_root, PathBuf::from("/tmp/ibis-logs/_ingest"));
        assert_eq!(opts.rotate, LogSpoolRotate::Daily);
        assert_eq!(opts.rotate_max_bytes, LOG_SPOOL_ROTATE_MAX_BYTES_DEFAULT);
        assert!(opts.fsync);

        cfg.log_ingestion.spool.dir = "C:/custom-spool".into();
        cfg.log_ingestion.spool.rotate = "size".into();
        cfg.log_ingestion.spool.rotate_max_bytes = 0;
        let opts = SpoolOptions::from_config(&cfg);
        assert_eq!(opts.spool_root, PathBuf::from("C:/custom-spool"));
        assert_eq!(opts.rotate, LogSpoolRotate::Size);
        assert_eq!(opts.rotate_max_bytes, LOG_SPOOL_ROTATE_MAX_BYTES_DEFAULT);
    }
}
