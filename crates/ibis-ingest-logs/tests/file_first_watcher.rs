//! WQ-11 `T1.3` — file-first integration coverage: spool drainer →
//! `logs_root/_ingest/<project>/<source>/<active log>` → tailer → analyzer.
//!
//! Everything goes through the public API (`Spool`, `LogAnalyzer`, `Tailer`)
//! and a fake `Executor`/`AIProvider`, so the tests need no database, no
//! network and no `notify` event timing:
//!
//! - the drainer is driven explicitly (`drain_once(now)` with a pinned clock),
//!   exactly what the background drainer does once per second;
//! - the tailer runs the real loop (offset resume, ticker flush, partial-line
//!   buffering) with a short poll/ticker interval;
//! - the fake AI records every prompt, so "each line analyzed exactly once"
//!   is measured on the analysis seam, not on an internal counter.
//!
//! The watcher's own registration semantics (which files get a tailer, one
//! tailer per file, `_spool` never watched, `_ingest` picked up after start)
//! are pinned in `src/watcher.rs` unit tests; here the tailer is started
//! explicitly so a failure points at the file/offset contract.
//!
//! Tests share process-global state (the counting allocator used by the load
//! test), so they take a serial lock; `--test-threads=1` is equivalent.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ibis_core::config::{Config, LogSpoolRotate};
use ibis_db::executor::{Executor, QueryOutcome, Vars};
use ibis_db::value::{Number, Object, Value};
use ibis_ingest_logs::analyzer::LogAnalyzer;
use ibis_ingest_logs::spool::{DrainOutcome, Spool, SpoolOptions};
use ibis_ingest_logs::{sanitize_component, Tailer};
use tokio::sync::watch;

// ---------------------------------------------------------------------------
// Counting allocator: the load test reports the Rust heap it actually used.
// ---------------------------------------------------------------------------

struct CountingAllocator;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let current = ALLOCATED.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
        PEAK.fetch_max(current, Ordering::SeqCst);
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let current = ALLOCATED.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
        PEAK.fetch_max(current, Ordering::SeqCst);
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size >= layout.size() {
            let delta = new_size - layout.size();
            let current = ALLOCATED.fetch_add(delta, Ordering::SeqCst) + delta;
            PEAK.fetch_max(current, Ordering::SeqCst);
        } else {
            ALLOCATED.fetch_sub(layout.size() - new_size, Ordering::SeqCst);
        }
        System.realloc(ptr, layout, new_size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        ALLOCATED.fetch_sub(layout.size(), Ordering::SeqCst);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Serializes the tests in this binary (shared heap counters, timing).
/// Async-aware: the guard is held across awaits on purpose.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    SERIAL.lock().await
}

// ---------------------------------------------------------------------------
// Fake DB: per-`log_file` offsets, parsed from the SQL the analyzer emits.
// ---------------------------------------------------------------------------

/// Stores the tailer resume offset **per `log_file` record**, keyed by the
/// record id the analyzer computed. Two files sharing one record would share
/// one offset, which is exactly the defect the `_ingest` identity fixes.
#[derive(Default)]
struct OffsetDb {
    offsets: Mutex<HashMap<String, i64>>,
    sqls: Mutex<Vec<String>>,
}

impl OffsetDb {
    fn new() -> Self {
        Self::default()
    }

    fn offset(&self, log_file_id: &str) -> i64 {
        let key = plain_id(log_file_id);
        *self.offsets.lock().unwrap().get(&key).unwrap_or(&0)
    }

    fn sql_count(&self) -> usize {
        self.sqls.lock().unwrap().len()
    }
}

/// `log_file:⟨key⟩` → `key`.
fn plain_id(log_file_id: &str) -> String {
    log_file_id
        .trim_start_matches("log_file:⟨")
        .trim_end_matches('⟩')
        .to_string()
}

/// The `log_file:⟨…⟩` record id a statement targets, if any.
fn record_key(sql: &str) -> Option<String> {
    let start = sql.find("log_file:⟨")? + "log_file:⟨".len();
    let rest = &sql[start..];
    let end = rest.find('⟩')?;
    Some(rest[..end].to_string())
}

#[async_trait::async_trait]
impl Executor for OffsetDb {
    async fn execute(&self, sql: &str) -> Result<QueryOutcome, ibis_db::DbError> {
        self.sqls.lock().unwrap().push(sql.to_string());
        if sql.contains("SELECT offset") {
            if let Some(key) = record_key(sql) {
                let value = *self.offsets.lock().unwrap().get(&key).unwrap_or(&0);
                let mut object = Object::new();
                object.insert("offset", Value::Number(Number::Int(value)));
                return Ok(QueryOutcome::Single(Value::Object(object)));
            }
        }
        Ok(QueryOutcome::Single(Value::None))
    }

    async fn smart_query(&self, sql: &str, vars: Vars) -> Result<QueryOutcome, ibis_db::DbError> {
        self.sqls.lock().unwrap().push(sql.to_string());
        if sql.contains("SET offset") {
            if let (Some(key), Some(Value::Number(number))) = (record_key(sql), vars.get("offset"))
            {
                if let Some(offset) = number.to_int() {
                    self.offsets.lock().unwrap().insert(key, offset);
                }
            }
        }
        Ok(QueryOutcome::Single(Value::None))
    }
}

// ---------------------------------------------------------------------------
// Fake AI: records every prompt, replies "no anomalies".
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CountingAi {
    /// Only the *analysis* prompts (`build_analyze_prompt`): format discovery
    /// sends a 50-line sample to the same provider but is not an analysis.
    prompts: Mutex<Vec<String>>,
    discovery_calls: AtomicUsize,
}

impl CountingAi {
    /// How many times `line` reached the analysis seam (0 = lost, >1 =
    /// duplicate).
    fn analyzed(&self, line: &str) -> usize {
        self.prompts
            .lock()
            .unwrap()
            .iter()
            .map(|prompt| prompt.matches(line).count())
            .sum()
    }

    fn calls(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }

    fn discovery_calls(&self) -> usize {
        self.discovery_calls.load(Ordering::SeqCst)
    }
}

/// `build_analyze_prompt` ends the context block with this marker; the format
/// discovery prompt (`DISCOVER_FORMAT_INSTRUCTIONS`) does not contain it.
const ANALYSIS_MARKER: &str = "Log text:\n";

#[async_trait::async_trait]
impl ibis_ai::AIProvider for CountingAi {
    fn name(&self) -> &str {
        "counting-ai"
    }

    async fn is_functional(&self) -> bool {
        true
    }

    async fn generate_content(
        &self,
        contents: &[ibis_ai::types::Content],
        _config: ibis_ai::types::GenerationConfig,
    ) -> std::result::Result<ibis_ai::types::Candidate, ibis_ai::AiError> {
        let mut prompt = String::new();
        for content in contents {
            for part in &content.parts {
                prompt.push_str(&part.text);
                prompt.push('\n');
            }
        }
        if prompt.contains(ANALYSIS_MARKER) {
            self.prompts.lock().unwrap().push(prompt);
        } else {
            self.discovery_calls.fetch_add(1, Ordering::SeqCst);
        }
        Ok(ibis_ai::types::Candidate {
            content: ibis_ai::types::Content {
                parts: vec![ibis_ai::types::Part {
                    text: "[]".to_string(),
                }],
                ..Default::default()
            },
            ..Default::default()
        })
    }
}

// ---------------------------------------------------------------------------
// Harness: one temp tree, one spool, one fake DB, one fake AI.
// ---------------------------------------------------------------------------

struct Harness {
    /// Keeps the temp tree alive.
    _tmp: tempfile::TempDir,
    cfg: Arc<Config>,
    options: SpoolOptions,
    spool: Spool,
    db: Arc<OffsetDb>,
    ai: Arc<CountingAi>,
    ai_client: Arc<ibis_ai::Client>,
}

impl Harness {
    fn new(rotate: LogSpoolRotate, rotate_max_bytes: u64) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let logs_root = tmp.path().join("logs");
        let cfg = Arc::new(Config {
            logs_root: logs_root.display().to_string(),
            ..Config::default()
        });
        let options = SpoolOptions {
            spool_root: tmp.path().join("spool"),
            ingest_root: logs_root.join("_ingest"),
            quota_bytes: 0,
            fsync: true,
            rotate,
            rotate_max_bytes,
        };
        let spool = Spool::open(options.clone()).expect("spool open");
        let ai = Arc::new(CountingAi::default());
        let provider = ai.clone() as Arc<dyn ibis_ai::AIProvider>;
        let ai_client = Arc::new(ibis_ai::Client::new(
            Some(provider.clone()),
            Some(provider),
            None,
        ));
        Harness {
            _tmp: tmp,
            cfg,
            options,
            spool,
            db: Arc::new(OffsetDb::new()),
            ai,
            ai_client,
        }
    }

    fn logs_root(&self) -> PathBuf {
        PathBuf::from(self.cfg.logs_root.clone())
    }

    fn ingest_dir(&self, project: &str, source: &str) -> PathBuf {
        self.spool
            .ingest_root()
            .join(sanitize_component(project).expect("project"))
            .join(sanitize_component(source).expect("source"))
    }

    fn active(&self, project: &str, source: &str, file: &str) -> PathBuf {
        self.ingest_dir(project, source).join(file)
    }

    fn write(&self, project: &str, source: &str, batch: &str, lines: &[String]) {
        self.spool
            .write_batch(project, source, batch, lines)
            .expect("write batch");
    }

    fn drain(&self, now: DateTime<Utc>) -> DrainOutcome {
        self.spool.drain_once(now).expect("drain")
    }

    /// A fresh `Spool` over the same roots: the process restarted.
    fn restarted(&self) -> Spool {
        Spool::open(self.options.clone()).expect("reopen spool")
    }

    fn offset(&self, log_file_id: &str) -> i64 {
        self.db.offset(log_file_id)
    }

    async fn wait_for_offset(&self, log_file_id: &str, expected: i64) -> i64 {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let current = self.offset(log_file_id);
            if current >= expected || Instant::now() > deadline {
                return current;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A real tailer over `path`: real analyzer constructor (project + file
    /// identity), fake DB/AI.
    async fn spawn_tailer(&self, path: &Path) -> RunningTailer {
        let path = path.display().to_string();
        let mut analyzer = LogAnalyzer::new_with_project(
            &path,
            "",
            Some(self.cfg.clone()),
            Some(self.db.clone() as Arc<dyn Executor>),
            None,
        )
        .await;
        analyzer.ai = Some(self.ai_client.clone());
        let project = analyzer.project.clone();
        let log_file_id = analyzer.log_file_id.clone();
        let tailer = Arc::new(Tailer {
            path: path.clone(),
            cfg: Some(self.cfg.clone()),
            db: Some(self.db.clone() as Arc<dyn Executor>),
            ai: Some(self.ai_client.clone()),
            analyzer: Arc::new(analyzer),
            poll_interval: Duration::from_millis(20),
            ticker_interval: Duration::from_millis(120),
            max_line_bytes: 4 << 20,
        });
        let (shutdown, rx) = watch::channel(false);
        let runner = tailer.clone();
        let join = tokio::spawn(async move { runner.run(rx).await });
        RunningTailer {
            path,
            project,
            log_file_id,
            shutdown,
            join,
        }
    }
}

struct RunningTailer {
    path: String,
    project: String,
    log_file_id: String,
    shutdown: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl RunningTailer {
    async fn stop(self) {
        self.shutdown.send(true).ok();
        if tokio::time::timeout(Duration::from_secs(10), self.join)
            .await
            .is_err()
        {
            panic!("tailer {} did not stop", self.path);
        }
    }
}

fn batch_lines(batch: usize, count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("ERROR batch{batch:03} line{index:04} id-{batch:03}{index:04}"))
        .collect()
}

fn as_log_text(lines: &[String]) -> String {
    lines.iter().map(|line| format!("{line}\n")).collect()
}

fn count_suffix(dir: &Path, suffix: &str) -> usize {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(suffix))
                .count()
        })
        .unwrap_or(0)
}

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("timestamp")
        .with_timezone(&Utc)
}

// ---------------------------------------------------------------------------
// 1. One batch → one active log → each line analyzed exactly once.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn spool_batch_is_analyzed_exactly_once() {
    let _serial = serial().await;
    let harness = Harness::new(LogSpoolRotate::Off, 0);
    let lines = batch_lines(1, 3);

    harness.write("acme", "orders.log", "b1", &lines);
    let outcome = harness.drain(Utc::now());
    assert_eq!(outcome.batches, 1);
    assert_eq!(outcome.lines, 3);
    assert_eq!(outcome.corrupt, 0);
    assert_eq!(harness.spool.pending_bytes(), 0, "the batch is drained");

    let active = harness.active("acme", "orders.log", "active.log");
    assert_eq!(fs::read_to_string(&active).unwrap(), as_log_text(&lines));

    let tailer = harness.spawn_tailer(&active).await;
    let size = fs::metadata(&active).unwrap().len() as i64;
    assert_eq!(
        harness.wait_for_offset(&tailer.log_file_id, size).await,
        size,
        "the tailer must persist the confirmed end offset"
    );

    for line in &lines {
        assert_eq!(
            harness.ai.analyzed(line),
            1,
            "line must be analyzed exactly once: {line}"
        );
    }
    assert_eq!(harness.ai.calls(), 1, "one analysis batch for three lines");

    // The spool side is fully consumed and the batch is retained as `.done`.
    let spool_dir = harness.spool.spool_root().join("acme").join("orders.log");
    assert_eq!(count_suffix(&spool_dir, ".ndjson.ready"), 0);
    assert_eq!(count_suffix(&spool_dir, ".ndjson.done"), 1);

    tailer.stop().await;
}

// ---------------------------------------------------------------------------
// 2. Append to the same active log: the offset advances, nothing is re-read.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn appending_a_batch_advances_the_offset_without_reanalysis() {
    let _serial = serial().await;
    let harness = Harness::new(LogSpoolRotate::Off, 0);
    let first = batch_lines(1, 2);
    harness.write("acme", "orders.log", "b1", &first);
    harness.drain(Utc::now());

    let active = harness.active("acme", "orders.log", "active.log");
    let first_size = fs::metadata(&active).unwrap().len() as i64;
    let tailer = harness.spawn_tailer(&active).await;
    assert_eq!(
        harness
            .wait_for_offset(&tailer.log_file_id, first_size)
            .await,
        first_size
    );

    let second = batch_lines(2, 2);
    harness.write("acme", "orders.log", "b2", &second);
    harness.drain(Utc::now());
    let total = fs::metadata(&active).unwrap().len() as i64;
    assert!(total > first_size, "the same active log must grow");
    assert_eq!(
        harness.wait_for_offset(&tailer.log_file_id, total).await,
        total,
        "the offset advances to the new end of file"
    );

    for line in first.iter().chain(second.iter()) {
        assert_eq!(
            harness.ai.analyzed(line),
            1,
            "no line is re-analyzed after an append: {line}"
        );
    }

    tailer.stop().await;
}

// ---------------------------------------------------------------------------
// 3. Rotation: the old file is read to EOF, the new file starts at offset 0.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn daily_rotation_reads_the_old_file_and_starts_the_new_one_at_zero() {
    let _serial = serial().await;
    let harness = Harness::new(LogSpoolRotate::Daily, 0);
    let day1 = at("2026-11-17T23:50:00Z");
    let day2 = at("2026-11-18T00:10:00Z");

    // Deliberately smaller than the next batch: if the new file inherited the
    // old offset instead of starting at 0, its head would be skipped and the
    // lines would be lost (not "re-read after a truncation reset").
    let first = batch_lines(1, 2);
    harness.write("acme", "orders.log", "b1", &first);
    harness.drain(day1);
    let old = harness.active("acme", "orders.log", "2026-11-17.log");
    let old_size = fs::metadata(&old).unwrap().len() as i64;
    let old_tailer = harness.spawn_tailer(&old).await;
    assert_eq!(
        harness
            .wait_for_offset(&old_tailer.log_file_id, old_size)
            .await,
        old_size,
        "the old file is read to EOF before the rotation"
    );

    let second = batch_lines(2, 5);
    harness.write("acme", "orders.log", "b2", &second);
    harness.drain(day2);
    let new = harness.active("acme", "orders.log", "2026-11-18.log");
    let new_size = fs::metadata(&new).unwrap().len() as i64;
    assert!(new_size > old_size);

    let new_tailer = harness.spawn_tailer(&new).await;
    assert_ne!(
        old_tailer.log_file_id, new_tailer.log_file_id,
        "a new day is a new log_file record"
    );
    assert_eq!(
        harness
            .wait_for_offset(&new_tailer.log_file_id, new_size)
            .await,
        new_size,
        "the new file is analyzed from byte 0 to EOF"
    );

    assert_eq!(fs::read_to_string(&old).unwrap(), as_log_text(&first));
    assert_eq!(fs::read_to_string(&new).unwrap(), as_log_text(&second));
    for line in first.iter().chain(second.iter()) {
        assert_eq!(harness.ai.analyzed(line), 1, "analyzed once: {line}");
    }
    assert_eq!(harness.offset(&old_tailer.log_file_id), old_size);
    assert_eq!(harness.offset(&new_tailer.log_file_id), new_size);

    old_tailer.stop().await;
    new_tailer.stop().await;
}

#[tokio::test]
async fn size_rotation_reads_the_old_part_and_starts_the_new_one_at_zero() {
    let _serial = serial().await;
    // ~80 bytes for the first batch: the second one cannot fit in the part.
    let harness = Harness::new(LogSpoolRotate::Size, 120);
    let day = at("2026-11-17T10:00:00Z");

    let first = batch_lines(1, 2);
    harness.write("acme", "orders.log", "b1", &first);
    harness.drain(day);
    let part1 = harness.active("acme", "orders.log", "2026-11-17-0001.log");
    let part1_size = fs::metadata(&part1).unwrap().len() as i64;
    let part1_tailer = harness.spawn_tailer(&part1).await;
    assert_eq!(
        harness
            .wait_for_offset(&part1_tailer.log_file_id, part1_size)
            .await,
        part1_size
    );

    let second = batch_lines(2, 5);
    harness.write("acme", "orders.log", "b2", &second);
    harness.drain(day);
    let part2 = harness.active("acme", "orders.log", "2026-11-17-0002.log");
    let part2_size = fs::metadata(&part2).unwrap().len() as i64;
    assert!(part2_size > part1_size);

    let part2_tailer = harness.spawn_tailer(&part2).await;
    assert_ne!(part1_tailer.log_file_id, part2_tailer.log_file_id);
    assert_eq!(
        harness
            .wait_for_offset(&part2_tailer.log_file_id, part2_size)
            .await,
        part2_size
    );

    assert_eq!(fs::read_to_string(&part1).unwrap(), as_log_text(&first));
    assert_eq!(fs::read_to_string(&part2).unwrap(), as_log_text(&second));
    for line in first.iter().chain(second.iter()) {
        assert_eq!(harness.ai.analyzed(line), 1, "analyzed once: {line}");
    }

    part1_tailer.stop().await;
    part2_tailer.stop().await;
}

// ---------------------------------------------------------------------------
// 4. Replay: a crash before the drain, and the documented append→`.done` window.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn crash_replay_before_drain_analyzes_each_line_once() {
    let _serial = serial().await;
    let harness = Harness::new(LogSpoolRotate::Off, 0);
    let first = batch_lines(1, 2);
    let second = batch_lines(2, 3);

    // The writer acked both batches (`.ready`) and died before any drain: no
    // active log exists yet.
    harness.write("acme", "orders.log", "b1", &first);
    harness.write("acme", "orders.log", "b2", &second);
    let active = harness.active("acme", "orders.log", "active.log");
    assert!(!active.exists(), "nothing was appended before the crash");
    assert!(harness.spool.pending_bytes() > 0);

    // Restart: a fresh spool replays the `.ready` backlog in sequence order.
    let restarted = harness.restarted();
    let outcome = restarted.drain_once(Utc::now()).expect("replay");
    assert_eq!(outcome.batches, 2);
    assert_eq!(outcome.lines, 5);
    assert_eq!(restarted.pending_bytes(), 0);
    assert_eq!(
        fs::read_to_string(&active).unwrap(),
        as_log_text(&[first.clone(), second.clone()].concat())
    );

    let tailer = harness.spawn_tailer(&active).await;
    let size = fs::metadata(&active).unwrap().len() as i64;
    assert_eq!(
        harness.wait_for_offset(&tailer.log_file_id, size).await,
        size
    );
    for line in first.iter().chain(second.iter()) {
        assert_eq!(
            harness.ai.analyzed(line),
            1,
            "a replayed batch is analyzed once: {line}"
        );
    }
    tailer.stop().await;
}

/// Pins the at-least-once window that `T1.4` has to close: the drainer appends
/// the batch, fsyncs and only then renames `.ready` → `.done`. A crash between
/// the append and the rename replays the batch, so the same bytes reach the
/// tailer twice. The `.done` file keeps the batch id (`b1`), which is what the
/// `log_ingest_batch` dedupe will key on.
#[tokio::test]
async fn crash_between_append_and_done_is_the_documented_duplicate_window() {
    let _serial = serial().await;
    let harness = Harness::new(LogSpoolRotate::Off, 0);
    let lines = batch_lines(1, 2);
    harness.write("acme", "orders.log", "b1", &lines);
    harness.drain(Utc::now());

    let active = harness.active("acme", "orders.log", "active.log");
    let spool_dir = harness.spool.spool_root().join("acme").join("orders.log");
    let done: Vec<PathBuf> = fs::read_dir(&spool_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(".ndjson.done"))
        .collect();
    assert_eq!(done.len(), 1);
    assert!(
        done[0].to_string_lossy().contains("b1"),
        "the consumed batch keeps its id for T1.4: {:?}",
        done[0]
    );

    // Crash window: the append happened, the rename did not.
    let ready = PathBuf::from(done[0].to_string_lossy().replace(".done", ".ready"));
    fs::rename(&done[0], &ready).unwrap();

    let outcome = harness.drain(Utc::now());
    assert_eq!(outcome.batches, 1, "the pending batch is replayed");

    let content = fs::read_to_string(&active).unwrap();
    for line in &lines {
        assert_eq!(
            content.matches(line.as_str()).count(),
            2,
            "the window duplicates the line in the log (T1.4 dedupes): {line}"
        );
    }

    let tailer = harness.spawn_tailer(&active).await;
    let size = fs::metadata(&active).unwrap().len() as i64;
    assert_eq!(
        harness.wait_for_offset(&tailer.log_file_id, size).await,
        size
    );
    for line in &lines {
        assert_eq!(
            harness.ai.analyzed(line),
            2,
            "and the tailer analyzes both copies: {line}"
        );
    }
    tailer.stop().await;
}

// ---------------------------------------------------------------------------
// 5. Identity: two sources, same day, independent offsets and projects.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn two_sources_in_one_project_keep_independent_offsets() {
    let _serial = serial().await;
    let harness = Harness::new(LogSpoolRotate::Daily, 0);
    let day = at("2026-11-17T10:00:00Z");

    let orders = batch_lines(1, 4);
    let billing = batch_lines(2, 1);
    harness.write("acme", "orders.log", "o1", &orders);
    harness.write("acme", "billing.log", "b1", &billing);
    harness.drain(day);

    // Both active logs share the basename `2026-11-17.log`.
    let orders_log = harness.active("acme", "orders.log", "2026-11-17.log");
    let billing_log = harness.active("acme", "billing.log", "2026-11-17.log");
    assert_eq!(orders_log.file_name(), billing_log.file_name());

    let orders_tailer = harness.spawn_tailer(&orders_log).await;
    let billing_tailer = harness.spawn_tailer(&billing_log).await;
    assert_ne!(
        orders_tailer.log_file_id, billing_tailer.log_file_id,
        "the per-source directory is part of the log_file identity"
    );
    assert_eq!(orders_tailer.project, "acme");
    assert_eq!(
        billing_tailer.project, "acme",
        "the project comes from `_ingest/<project>/…`, not from the source dir"
    );

    let orders_size = fs::metadata(&orders_log).unwrap().len() as i64;
    let billing_size = fs::metadata(&billing_log).unwrap().len() as i64;
    assert_eq!(
        harness
            .wait_for_offset(&orders_tailer.log_file_id, orders_size)
            .await,
        orders_size
    );
    assert_eq!(
        harness
            .wait_for_offset(&billing_tailer.log_file_id, billing_size)
            .await,
        billing_size
    );

    assert_eq!(harness.offset(&orders_tailer.log_file_id), orders_size);
    assert_eq!(harness.offset(&billing_tailer.log_file_id), billing_size);
    for line in orders.iter().chain(billing.iter()) {
        assert_eq!(harness.ai.analyzed(line), 1, "analyzed once: {line}");
    }

    orders_tailer.stop().await;
    billing_tailer.stop().await;
}

// ---------------------------------------------------------------------------
// 6. Ownership: `_ingest` is Ibis-owned; app logs under `logs_root` are not.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drainer_never_touches_app_owned_logs() {
    let _serial = serial().await;
    let harness = Harness::new(LogSpoolRotate::Off, 0);
    let app_log = harness.logs_root().join("acme").join("app.log");
    fs::create_dir_all(app_log.parent().unwrap()).unwrap();
    fs::write(&app_log, "ERROR app owned line\n").unwrap();
    let before = fs::read(&app_log).unwrap();
    let before_modified = fs::metadata(&app_log).unwrap().modified().unwrap();

    let lines = batch_lines(1, 2);
    harness.write("acme", "orders.log", "b1", &lines);
    harness.drain(Utc::now());

    assert_eq!(
        fs::read(&app_log).unwrap(),
        before,
        "the drainer must not write an app-owned log"
    );
    assert_eq!(
        fs::metadata(&app_log).unwrap().modified().unwrap(),
        before_modified,
        "not even its mtime"
    );

    let active = harness.active("acme", "orders.log", "active.log");
    assert!(
        active.starts_with(harness.logs_root().join("_ingest")),
        "Ibis-owned files live under `_ingest` only: {}",
        active.display()
    );
    assert!(!active.starts_with(app_log.parent().unwrap()));
}

// ---------------------------------------------------------------------------
// 7. Bounded load (H1, file-first leg): 1000 lines, no loss, no duplicates.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bounded_load_1000_lines_has_no_loss_and_no_duplicates() {
    let _serial = serial().await;
    let harness = Harness::new(LogSpoolRotate::Off, 0);
    let active = harness.active("acme", "orders.log", "active.log");

    // The watcher would have started the tailer before the first append; a
    // missing file is the `Gone`/reopen path, not an error.
    let tailer = harness.spawn_tailer(&active).await;

    const BATCHES_PER_PHASE: usize = 20;
    const PER_BATCH: usize = 25;
    let started = Instant::now();

    // Two equal phases: the second one measures the heap high-water mark
    // again, so a per-batch leak would show up as a growing peak.
    let mut all = Vec::with_capacity(2 * BATCHES_PER_PHASE * PER_BATCH);
    let mut peaks = Vec::new();
    for phase in 0..2 {
        let baseline = ALLOCATED.load(Ordering::SeqCst);
        PEAK.store(baseline, Ordering::SeqCst);
        for batch in 0..BATCHES_PER_PHASE {
            let batch = phase * BATCHES_PER_PHASE + batch;
            let lines = batch_lines(batch, PER_BATCH);
            harness.write("acme", "orders.log", &format!("b{batch:03}"), &lines);
            harness.drain(Utc::now());
            all.extend(lines);
        }
        let expected = fs::metadata(&active).unwrap().len() as i64;
        harness.wait_for_offset(&tailer.log_file_id, expected).await;
        peaks.push(PEAK.load(Ordering::SeqCst).saturating_sub(baseline));
    }

    let total_bytes = fs::metadata(&active).unwrap().len() as i64;
    let offset = harness
        .wait_for_offset(&tailer.log_file_id, total_bytes)
        .await;
    let elapsed = started.elapsed();

    let missing: Vec<&String> = all
        .iter()
        .filter(|line| harness.ai.analyzed(line) == 0)
        .collect();
    let duplicated: Vec<(&String, usize)> = all
        .iter()
        .map(|line| (line, harness.ai.analyzed(line)))
        .filter(|(_, count)| *count > 1)
        .collect();

    println!(
        "H1 file-first bounded load: {} lines / {} batches in {:?} ({:.0} lines/s), \
         peak heap phase1 +{} KiB phase2 +{} KiB, {} analysis batches ({} discovery), \
         {} SQL statements, missing {}, duplicated {}",
        all.len(),
        2 * BATCHES_PER_PHASE,
        elapsed,
        all.len() as f64 / elapsed.as_secs_f64().max(f64::EPSILON),
        peaks[0] / 1024,
        peaks[1] / 1024,
        harness.ai.calls(),
        harness.ai.discovery_calls(),
        harness.db.sql_count(),
        missing.len(),
        duplicated.len(),
    );

    assert_eq!(offset, total_bytes, "the tailer consumed the whole log");
    assert!(missing.is_empty(), "lost lines: {missing:?}");
    assert!(
        duplicated.is_empty(),
        "duplicated lines: {:?}",
        duplicated
            .iter()
            .take(5)
            .map(|(line, count)| (*line, *count))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        count_suffix(
            &harness.spool.spool_root().join("acme").join("orders.log"),
            ".ndjson.ready"
        ),
        0,
        "every batch was drained"
    );
    assert!(
        peaks.iter().all(|peak| *peak < 16 * 1024 * 1024),
        "1k lines must not cost more than 16 MiB of heap per phase, got {:?} KiB",
        peaks.iter().map(|peak| peak / 1024).collect::<Vec<_>>()
    );
    assert!(
        peaks[1] <= peaks[0] + 2 * 1024 * 1024,
        "the heap high-water mark must not grow with the batch count: {:?} KiB",
        peaks.iter().map(|peak| peak / 1024).collect::<Vec<_>>()
    );

    tailer.stop().await;
}
