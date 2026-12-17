//! Recursive log-folder watcher: fsnotify replaced by the
//! `notify` crate (D4/D12). The watcher owns one tailer task per watchable
//! file, keyed by canonical path; each task runs against its own shutdown
//! `watch` channel and is joined on stop. spawned detached goroutines and
//! never waited for them — Rust tasks join on stop
//! (finding G-A09).
//!
//! Watch semantics preserved: `.log`/`.txt` files not starting with `report_`
//! are watchable; created directories are walked and added; the initial walk
//! seeds tailers for existing files. The root is watched recursively (native
//! on Windows; the directory-create re-walk covers backends that do not
//! auto-add new subtrees).
//!
//! WQ-11 `T1.3` additions (file-first):
//! - A **reconciliation walk** every [`DEFAULT_RESCAN_INTERVAL`] re-registers
//!   watchable files that a dropped `notify` event (buffer overflow under
//!   load, a backend that misses a new subtree) never announced. A missed
//!   event must cost analysis *latency*, never the file: `logs_root/_ingest`
//!   is written by the spool drainer and a silently untailed file would be a
//!   silent loss.
//! - The spool tree (`<logs_root>/_spool`) is never watched, whatever its
//!   file names: its `.ndjson.tmp/.ready/.done/.bad` batches are transient
//!   spool state, not logs (the name filter already excludes them; the
//!   directory guard also covers a planted `*.log`).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

use crate::tailer::Tailer;

/// Grace period for tailer tasks to flush and exit on stop.
const STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Safety-net interval for the reconciliation walk (WQ-11 `T1.3`).
pub const DEFAULT_RESCAN_INTERVAL: Duration = Duration::from_secs(30);

/// Default spool directory, directly under `logs_root`
/// (`log_ingestion.spool.dir` empty). It is never watched.
pub const SPOOL_DIR: &str = "_spool";

/// Shared registry between the watcher and its event loop.
struct WatcherState {
    tailers: Mutex<HashMap<String, TailerHandle>>,
    cfg: Option<Arc<ibis_core::config::Config>>,
    db: Option<Arc<dyn ibis_db::executor::Executor>>,
    ai: Option<Arc<ibis_ai::Client>>,
}

struct TailerHandle {
    shutdown_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

pub struct Watcher {
    pub cfg: Option<Arc<ibis_core::config::Config>>,
    pub db: Option<Arc<dyn ibis_db::executor::Executor>>,
    pub ai: Option<Arc<ibis_ai::Client>>,
    /// Test seam: reconciliation-walk interval
    /// (default [`DEFAULT_RESCAN_INTERVAL`]).
    pub rescan_interval: Duration,
    state: Arc<WatcherState>,
    event_task: Option<tokio::task::JoinHandle<()>>,
    /// Keeps the notify watcher alive (watching stops when dropped).
    _notifier: Option<notify::RecommendedWatcher>,
}

/// True for `.log`/`.txt` files that are not generated reports
///
pub fn is_watchable_log(name: &str) -> bool {
    if name.starts_with("report_") {
        return false;
    }
    name.ends_with(".txt") || name.ends_with(".log")
}

/// True when `path` is inside the spool tree. Spool batches are transient
/// state (`.ndjson.tmp/.ready/.done/.bad`), never logs; a name that happens to
/// end in `.log` must not be tailed either.
fn is_in_spool_dir(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == OsStr::new(SPOOL_DIR))
}

/// Watchable and not spool state.
fn is_watchable_path(path: &Path) -> bool {
    if is_in_spool_dir(path) {
        return false;
    }
    path.file_name()
        .map(|name| is_watchable_log(&name.to_string_lossy()))
        .unwrap_or(false)
}

impl Watcher {
    pub fn new(
        cfg: Option<Arc<ibis_core::config::Config>>,
        db: Option<Arc<dyn ibis_db::executor::Executor>>,
        ai: Option<Arc<ibis_ai::Client>>,
    ) -> Self {
        Watcher {
            cfg: cfg.clone(),
            db: db.clone(),
            ai: ai.clone(),
            rescan_interval: DEFAULT_RESCAN_INTERVAL,
            state: Arc::new(WatcherState {
                tailers: Mutex::new(HashMap::new()),
                cfg,
                db,
                ai,
            }),
            event_task: None,
            _notifier: None,
        }
    }

    /// Starts recursive monitoring of `logs_root`.
    pub fn start(&mut self) -> Result<(), crate::error::LogsError> {
        let logs_root = self
            .cfg
            .as_ref()
            .map(|c| c.logs_root.clone())
            .unwrap_or_else(|| "./logs".to_string());
        std::fs::create_dir_all(&logs_root)?;

        // Event pump: notify's callback thread pushes into an unbounded tokio
        // channel (`send` is sync-safe).
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::unbounded_channel::<notify::Result<notify::Event>>();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = event_tx.send(res);
        })
        .map_err(|e| crate::error::LogsError::other(format!("notify watcher init failed: {e}")))?;

        notify::Watcher::watch(
            &mut watcher,
            Path::new(&logs_root),
            notify::RecursiveMode::Recursive,
        )
        .map_err(|e| crate::error::LogsError::other(format!("watch {logs_root} failed: {e}")))?;

        // Initial walk: add tailers for existing watchable files.
        let state = self.state.clone();
        walk_and_watch(Path::new(&logs_root), &state);

        // Event pump + reconciliation walk. A dropped `notify` event (buffer
        // overflow under load, a backend that misses a new subtree) must cost
        // latency, never the file: the ticker re-walks `logs_root` and
        // `add_tailer` is idempotent (canonical-path key).
        let event_state = self.state.clone();
        let rescan_root = logs_root.clone();
        let rescan_interval = self.rescan_interval.max(Duration::from_millis(50));
        let event_task = tokio::spawn(async move {
            let mut rescan = tokio::time::interval(rescan_interval);
            rescan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick is immediate; the initial walk already ran.
            rescan.tick().await;
            loop {
                tokio::select! {
                    event = event_rx.recv() => {
                        let Some(event) = event else {
                            break;
                        };
                        let Ok(event) = event else {
                            tracing::error!("Watcher error: {:?}", event.unwrap_err());
                            continue;
                        };
                        match event.kind {
                            notify::EventKind::Create(_) | notify::EventKind::Modify(_) => {}
                            _ => continue,
                        }
                        for path in event.paths {
                            if is_in_spool_dir(&path) {
                                continue;
                            }
                            let Ok(meta) = tokio::fs::metadata(&path).await else {
                                continue;
                            };
                            if meta.is_dir() {
                                if matches!(event.kind, notify::EventKind::Create(_)) {
                                    walk_and_watch(&path, &event_state);
                                }
                                continue;
                            }
                            if is_watchable_path(&path) {
                                add_tailer(&event_state, &path.display().to_string());
                            }
                        }
                    }
                    _ = rescan.tick() => {
                        walk_and_watch(Path::new(&rescan_root), &event_state);
                    }
                }
            }
        });

        self.event_task = Some(event_task);
        self._notifier = Some(watcher);

        tracing::info!("Live monitoring log folder (recursive): {logs_root}");
        Ok(())
    }

    /// Cancels the event loop and every tailer task, joining with a timeout
    ///
    pub async fn stop(&mut self) {
        let handles: Vec<TailerHandle> = {
            let mut map = self.state.tailers.lock().unwrap();
            map.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            let _ = handle.shutdown_tx.send(true);
            let _ = tokio::time::timeout(STOP_JOIN_TIMEOUT, handle.join).await;
        }
        if let Some(task) = self.event_task.take() {
            task.abort();
        }
        self._notifier = None;
    }
}

/// Walks a directory tree adding tailers for watchable files
/// walk errors are logged and skipped (parity).
fn walk_and_watch(dir: &Path, state: &Arc<WatcherState>) {
    for entry in walkdir::WalkDir::new(dir).follow_links(false) {
        match entry {
            Ok(entry) => {
                if entry.file_type().is_file() && is_watchable_path(entry.path()) {
                    add_tailer(state, &entry.path().display().to_string());
                }
            }
            Err(err) => {
                tracing::warn!("Log watch walk error: {err}");
            }
        }
    }
}

/// Registers a tailer task for `path` unless one already exists
///
fn add_tailer(state: &Arc<WatcherState>, path: &str) {
    let abs = std::fs::canonicalize(path)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.to_string());
    if state.tailers.lock().unwrap().contains_key(&abs) {
        return;
    }

    let state = state.clone();
    let path_owned = path.to_string();
    tokio::spawn(async move {
        // Re-check after the async constructor window (two events may race).
        {
            let abs = std::fs::canonicalize(&path_owned)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| path_owned.clone());
            if state.tailers.lock().unwrap().contains_key(&abs) {
                return;
            }
        }
        let tailer = Tailer::new(
            &path_owned,
            "",
            state.cfg.clone(),
            state.db.clone(),
            state.ai.clone(),
        )
        .await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let abs = std::fs::canonicalize(&path_owned)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| path_owned.clone());
        let mut tailers = state.tailers.lock().unwrap();
        if tailers.contains_key(&abs) {
            return; // Lost the race; the loser drops out silently.
        }
        let tailer = Arc::new(tailer);
        let join = tokio::spawn(async move { tailer.run(shutdown_rx).await });
        tailers.insert(abs, TailerHandle { shutdown_tx, join });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_watchable_log_pins_report_exclusion() {
        assert!(is_watchable_log("app.log"));
        assert!(is_watchable_log("trace.txt"));
        assert!(!is_watchable_log("report_app_20260918120000.md"));
        assert!(!is_watchable_log("notes.md"));
        assert!(!is_watchable_log("data.bin"));
        // Spool batch files are transient state, never logs.
        for suffix in [
            ".ndjson.tmp",
            ".ndjson.ready",
            ".ndjson.done",
            ".ndjson.bad",
        ] {
            assert!(
                !is_watchable_log(&format!("00000000000000000001-batch{suffix}")),
                "{suffix} must not be watchable"
            );
        }
    }

    /// WQ-11 T1.3: `_ingest` files are watchable; the spool tree is not, even
    /// when a planted file inside it is named like a log.
    #[test]
    fn ingest_files_are_watchable_and_the_spool_tree_is_not() {
        let root = Path::new("C:/logs");
        assert!(is_watchable_path(
            &root
                .join("_ingest")
                .join("acme_api")
                .join("orders.log")
                .join("2026-11-17.log")
        ));
        assert!(is_watchable_path(&root.join("acme").join("app.log")));
        assert!(!is_watchable_path(
            &root
                .join("_spool")
                .join("acme")
                .join("app.log")
                .join("0001-b.ndjson.ready")
        ));
        assert!(!is_watchable_path(
            &root
                .join("_spool")
                .join("acme")
                .join("app.log")
                .join("planted.log")
        ));
        // A source directory that merely contains the name is not the spool.
        assert!(is_watchable_path(
            &root.join("_spool_archive").join("app.log")
        ));
    }

    fn ingest_fixture(
        tmp: &tempfile::TempDir,
    ) -> (std::path::PathBuf, Arc<ibis_core::config::Config>) {
        let logs_root = tmp.path().join("logs");
        std::fs::create_dir_all(
            logs_root
                .join("_ingest")
                .join("acme_api")
                .join("orders.log"),
        )
        .unwrap();
        std::fs::create_dir_all(logs_root.join("_spool").join("acme_api").join("orders.log"))
            .unwrap();
        std::fs::create_dir_all(logs_root.join("acme")).unwrap();
        // Ibis-owned file (the drainer's target) — must be tailed.
        std::fs::write(
            logs_root
                .join("_ingest")
                .join("acme_api")
                .join("orders.log")
                .join("2026-11-17.log"),
            "INFO idle\n",
        )
        .unwrap();
        // App-owned file — must be tailed.
        std::fs::write(logs_root.join("acme").join("app.log"), "INFO idle\n").unwrap();
        // Spool state — must never be tailed.
        for suffix in [
            ".ndjson.tmp",
            ".ndjson.ready",
            ".ndjson.done",
            ".ndjson.bad",
        ] {
            std::fs::write(
                logs_root
                    .join("_spool")
                    .join("acme_api")
                    .join("orders.log")
                    .join(format!("00000000000000000001-b{suffix}")),
                "INFO idle\n",
            )
            .unwrap();
        }
        std::fs::write(
            logs_root
                .join("_spool")
                .join("acme_api")
                .join("orders.log")
                .join("planted.log"),
            "INFO idle\n",
        )
        .unwrap();
        let cfg = Arc::new(ibis_core::config::Config {
            logs_root: logs_root.display().to_string(),
            ..Default::default()
        });
        (logs_root, cfg)
    }

    fn watched_names(watcher: &Watcher) -> Vec<String> {
        let mut names: Vec<String> = watcher
            .state
            .tailers
            .lock()
            .unwrap()
            .keys()
            .map(|key| key.replace('\\', "/"))
            .collect();
        names.sort();
        names
    }

    /// Registration is asynchronous (`add_tailer` spawns the tailer task).
    async fn wait_for_watched(watcher: &Watcher, count: usize) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let names = watched_names(watcher);
            if names.len() >= count || tokio::time::Instant::now() > deadline {
                return names;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// WQ-11 T1.3: the reconciliation walk registers the `_ingest` file and
    /// the app log exactly once, and never the spool state. Running it twice
    /// (the rescan ticker) adds nothing.
    #[tokio::test]
    async fn walk_registers_ingest_files_once_and_skips_the_spool() {
        let tmp = tempfile::tempdir().unwrap();
        let (logs_root, cfg) = ingest_fixture(&tmp);
        let mut watcher = Watcher::new(Some(cfg), None, None);

        walk_and_watch(&logs_root, &watcher.state);
        let first = wait_for_watched(&watcher, 2).await;
        walk_and_watch(&logs_root, &watcher.state);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let second = watched_names(&watcher);

        assert_eq!(first, second, "the reconciliation walk is idempotent");
        assert_eq!(
            first.len(),
            2,
            "exactly the `_ingest` file and the app log: {first:?}"
        );
        assert!(
            first
                .iter()
                .any(|key| key.contains("/_ingest/acme_api/orders.log/2026-11-17.log")),
            "the Ibis-owned file must be tailed: {first:?}"
        );
        assert!(
            first.iter().any(|key| key.ends_with("/acme/app.log")),
            "the app log must be tailed: {first:?}"
        );
        assert!(
            first.iter().all(|key| !key.contains("/_spool/")),
            "spool state must never be tailed: {first:?}"
        );

        watcher.stop().await;
    }

    /// WQ-11 T1.3: an `_ingest` file created after start (the drainer's real
    /// case: a new source directory and its active log) is picked up. The
    /// short rescan interval makes the assertion independent of whether the
    /// platform delivered the directory-create event.
    #[tokio::test]
    async fn watcher_picks_up_ingest_files_created_after_start() {
        let tmp = tempfile::tempdir().unwrap();
        let logs_root = tmp.path().join("logs");
        std::fs::create_dir_all(&logs_root).unwrap();
        let cfg = Arc::new(ibis_core::config::Config {
            logs_root: logs_root.display().to_string(),
            ..Default::default()
        });

        let mut watcher = Watcher::new(Some(cfg), None, None);
        watcher.rescan_interval = Duration::from_millis(100);
        watcher.start().expect("watcher start");

        // The drainer creates `<logs_root>/_ingest/<project>/<source>/` and
        // appends the batch in one pass.
        let source_dir = logs_root
            .join("_ingest")
            .join("acme_api")
            .join("orders.log");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("2026-11-17.log"), "INFO idle\n").unwrap();

        let mut registered = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if watched_names(&watcher)
                .iter()
                .any(|key| key.ends_with("/_ingest/acme_api/orders.log/2026-11-17.log"))
            {
                registered = true;
                break;
            }
        }
        watcher.stop().await;
        assert!(
            registered,
            "an `_ingest` file created after start must be tailed"
        );
    }

    #[tokio::test]
    async fn watcher_start_stop_joins_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let logs_root = tmp.path().join("logs");
        std::fs::create_dir_all(&logs_root).unwrap();
        std::fs::write(logs_root.join("seed.log"), "ERROR seed\n").unwrap();

        let cfg = Arc::new(ibis_core::config::Config {
            logs_root: logs_root.display().to_string(),
            ..Default::default()
        });

        let mut watcher = Watcher::new(Some(cfg), None, None);
        watcher.start().expect("watcher start");

        // Allow the initial walk to register the tailer.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !watcher.state.tailers.lock().unwrap().is_empty(),
            "existing watchable files must get tailers"
        );

        watcher.stop().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Registry drained by stop.
        assert!(watcher.state.tailers.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn watcher_picks_up_new_log_files() {
        let tmp = tempfile::tempdir().unwrap();
        let logs_root = tmp.path().join("logs");
        std::fs::create_dir_all(&logs_root).unwrap();

        let cfg = Arc::new(ibis_core::config::Config {
            logs_root: logs_root.display().to_string(),
            ..Default::default()
        });

        let mut watcher = Watcher::new(Some(cfg), None, None);
        watcher.start().expect("watcher start");

        // Create a new log file after start.
        std::fs::write(logs_root.join("new.log"), "ERROR x\n").unwrap();

        let mut registered = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let map = watcher.state.tailers.lock().unwrap();
            if map
                .keys()
                .any(|k| k.replace('\\', "/").ends_with("new.log"))
            {
                registered = true;
                break;
            }
        }
        watcher.stop().await;
        assert!(registered, "new log file must be picked up by the watcher");
    }
}
