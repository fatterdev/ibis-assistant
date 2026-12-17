//! WQ-9 P3 item 3 — hot reload of `memory.dynamics`.
//!
//! The daemon used to resolve `memory.dynamics` (and the maintenance cadence)
//! once at boot, so an external edit of `<store>/config.json` needed a restart.
//! This module watches the **loaded** config file (`cfg.config_path`) with
//! `notify`, debounces editor write storms (500 ms), re-resolves the block with
//! the existing clamp/warn resolver ([`DynamicsSettings::from_config`]) and
//! swaps a service copy built by [`SearchService::with_dynamics`] under the
//! existing `AppState::search` lock. Readers therefore see either the old or
//! the new settings — never a half-applied service.
//!
//! Semantics:
//!
//! - the process-local write-back buffer is **shared** (a reload never drops
//!   buffered accesses); only the derived ancestor cache starts fresh;
//! - invalid JSON / unreadable file keeps the old settings and logs a WARN —
//!   the watcher never crashes and never clears the store;
//! - only the `memory.dynamics` block is written back into `state.cfg`. The
//!   file also carries boot-only settings (AI stack, DB, resolved project
//!   keys, plugin isolation, CLI/env overrides) that this watcher does not
//!   apply; copying them into the live snapshot would make `state.config()`
//!   lie about the running stack. The watched block therefore matches the
//!   file, which is this module's contract;
//! - the dynamics maintenance loop re-reads `state.search().dynamics` on every
//!   tick, so an `off`/`shadow` → `enforce` reload starts decay/promotion
//!   without a restart.
//!
//! Runtime gate: like the maintenance loop, client surfaces (stdio/plugin)
//! never start the watcher; they are short-lived and receive their config at
//! spawn. The watcher only reads the config file — it never watches secrets.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ibis_core::config::Config;
use ibis_search::memory::dynamics::{DynamicsMode, DynamicsSettings};
use notify::Watcher as _;
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

/// Debounce window after the first relevant event. Editors write through a
/// temp+rename sequence and may emit several events for one save; the window
/// is fixed (it is not extended by later events) so a reload is bounded.
pub const DEBOUNCE: Duration = Duration::from_millis(500);

/// The applied outcome of one config reload (returned by the pure apply path
/// so tests and evidence can assert it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedReload {
    /// `false` when the resolved settings equal the live ones; the search cell
    /// is then left untouched so unrelated edits do not drop the ancestor
    /// cache.
    pub changed: bool,
    /// Resolved rollout mode (`off` | `shadow` | `enforce`).
    pub mode: DynamicsMode,
    /// Comma-separated enabled subsystems (`none` when every switch is off).
    pub subsystems: String,
    /// Parse + swap time of this reload.
    pub elapsed_ms: u64,
}

/// Starts the config watcher when the runtime can hot-reload (daemon only).
///
/// The parent directory is watched non-recursively and events are filtered to
/// the exact canonical config path, because editors replace files instead of
/// writing them in place. The task stops on `shutdown`.
pub fn start(
    state: &Arc<AppState>,
    shutdown: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let cfg = state.config();
    if cfg.mode == "stdio" || cfg.is_plugin() {
        return None;
    }
    let configured = cfg.config_path.trim();
    if configured.is_empty() {
        tracing::info!(
            "Config watcher: no config file was loaded; memory.dynamics hot reload is off"
        );
        return None;
    }
    let target = std::fs::canonicalize(configured).unwrap_or_else(|_| PathBuf::from(configured));
    let Some(dir) = target.parent().map(Path::to_path_buf) else {
        tracing::warn!(
            "Config watcher: {} has no parent directory; memory.dynamics hot reload is off",
            target.display()
        );
        return None;
    };

    // notify's callback runs on its own thread; the sync `send` is safe.
    let (event_tx, mut event_rx) =
        tokio::sync::mpsc::unbounded_channel::<notify::Result<notify::Event>>();
    let mut watcher = match notify::recommended_watcher(move |res| {
        let _ = event_tx.send(res);
    }) {
        Ok(watcher) => watcher,
        Err(err) => {
            tracing::warn!(
                "Config watcher: init failed ({err}); memory.dynamics hot reload is off"
            );
            return None;
        }
    };
    if let Err(err) = watcher.watch(&dir, notify::RecursiveMode::NonRecursive) {
        tracing::warn!(
            "Config watcher: cannot watch {} ({err}); memory.dynamics hot reload is off",
            dir.display()
        );
        return None;
    }
    tracing::info!(
        "Config watcher started (path={}, debounce_ms={})",
        target.display(),
        DEBOUNCE.as_millis()
    );

    let state = state.clone();
    Some(tokio::spawn(async move {
        // Dropping the watcher stops delivery: keep it alive for the task.
        let _watcher = watcher;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                event = event_rx.recv() => {
                    let Some(event) = event else { break };
                    let Ok(event) = event else {
                        tracing::debug!("Config watcher: backend error ignored");
                        continue;
                    };
                    if !event_matches(&event, &target) {
                        continue;
                    }
                    debounce(&mut event_rx).await;
                    if let Err(err) = reload_from_path(&state, &target) {
                        tracing::warn!(
                            "Config watcher: reload failed, keeping the current memory.dynamics settings: {err}"
                        );
                    }
                }
            }
        }
        tracing::info!("Config watcher stopped");
    }))
}

/// Reads the file and applies it. Missing/unreadable/invalid files return an
/// error and leave the live settings untouched.
pub fn reload_from_path(state: &Arc<AppState>, path: &Path) -> Result<AppliedReload, String> {
    let text =
        std::fs::read_to_string(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    apply_config_text(state, path, &text)
}

/// Pure apply path (no watcher): parse `text` as a full [`Config`], resolve
/// `memory.dynamics` and swap it into the live service and config snapshot.
///
/// The search cell is only swapped when the resolved settings changed; the
/// write-back buffer is shared by [`SearchService::with_dynamics`].
pub fn apply_config_text(
    state: &Arc<AppState>,
    path: &Path,
    text: &str,
) -> Result<AppliedReload, String> {
    let started = Instant::now();
    let parsed: Config =
        serde_json::from_str(text).map_err(|err| format!("invalid config JSON: {err}"))?;
    let settings = DynamicsSettings::from_config(&parsed.memory.dynamics);
    let mode = settings.mode;
    let subsystems = enabled_subsystems(&settings);

    // Both cells move together under the two locks: a reader sees the new
    // settings and the matching config block, or neither. Lock order
    // (cfg → search) matches `rebuild_search`, which reads cfg before taking
    // the search lock.
    let mut cfg = state.cfg.write().unwrap();
    let mut search = state.search.write().unwrap();
    let changed = search.dynamics != settings;
    if changed {
        *search = Arc::new(search.with_dynamics(settings));
    }
    // Only the watched block is written back (see the module docs): boot-only
    // fields must keep the values the process actually assembled.
    cfg.memory.dynamics = parsed.memory.dynamics;
    drop(search);
    drop(cfg);

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if changed {
        tracing::info!(
            path = %path.display(),
            mode = mode.as_str(),
            subsystems = %subsystems,
            elapsed_ms,
            "memory.dynamics reloaded"
        );
    } else {
        tracing::debug!(
            path = %path.display(),
            mode = mode.as_str(),
            "memory.dynamics reload: settings unchanged"
        );
    }
    Ok(AppliedReload {
        changed,
        mode,
        subsystems,
        elapsed_ms,
    })
}

/// Bounded, fixed-window debounce: drain events until 500 ms after the first
/// relevant one, then let the caller read the file exactly once.
async fn debounce(rx: &mut tokio::sync::mpsc::UnboundedReceiver<notify::Result<notify::Event>>) {
    let deadline = tokio::time::Instant::now() + DEBOUNCE;
    // `Err` = deadline reached; `Ok(None)` = channel closed. Both end the drain.
    while let Ok(Some(_)) = tokio::time::timeout_at(deadline, rx.recv()).await {}
}

/// Exact-path filter: the watcher is attached to the parent directory (editors
/// replace files), so unrelated siblings must not trigger a reload.
fn event_matches(event: &notify::Event, target: &Path) -> bool {
    event.paths.iter().any(|path| paths_equal(path, target))
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// One bounded log label: the four subsystem switches, `none` when all off.
fn enabled_subsystems(settings: &DynamicsSettings) -> String {
    let mut enabled: Vec<&str> = Vec::new();
    for (name, on) in [
        ("ingest", settings.ingest),
        ("retrieval", settings.retrieval),
        ("promotion", settings.promotion),
        ("decay_sweep", settings.decay_sweep),
    ] {
        if on {
            enabled.push(name);
        }
    }
    if enabled.is_empty() {
        "none".to_string()
    } else {
        enabled.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_text(mode: &str, retrieval: bool) -> String {
        let dynamics = ibis_core::config::MemoryDynamicsConfig {
            mode: mode.to_string(),
            retrieval: ibis_core::config::MemoryDynamicsSubsystemConfig { enabled: retrieval },
            ..Default::default()
        };
        let cfg = Config {
            memory: ibis_core::config::MemoryConfig {
                dynamics,
                ..Default::default()
            },
            ..Config::default()
        };
        serde_json::to_string_pretty(&cfg).expect("serialize config")
    }

    async fn state_with(cfg: Config) -> Arc<AppState> {
        Arc::new(crate::state::tests::test_state(cfg).await)
    }

    /// Gate: `mode=shadow` → `enforce` in the file is visible to the next
    /// `state.dynamics()` read, and the write-back buffer survives.
    #[tokio::test]
    async fn valid_config_swaps_shadow_to_enforce() {
        let state = state_with(Config::default()).await;
        let buffer = state.search().buffer.clone();
        assert!(state.dynamics().is_shadow());

        let outcome = apply_config_text(
            &state,
            Path::new("config.json"),
            &config_text("enforce", true),
        )
        .expect("valid config applies");

        assert!(outcome.changed);
        assert_eq!(outcome.mode, DynamicsMode::Enforce);
        assert_eq!(outcome.subsystems, "retrieval");
        assert!(state.dynamics().is_enforce());
        assert!(state.dynamics().retrieval);
        assert!(
            Arc::ptr_eq(&buffer, &state.search().buffer),
            "buffered accesses survive the reload"
        );
        assert_eq!(state.config().memory.dynamics.mode, "enforce");
    }

    /// Invalid JSON keeps the old settings and reports the parse error.
    #[tokio::test]
    async fn invalid_json_keeps_the_old_settings() {
        let state = state_with(Config::default()).await;
        let before = state.dynamics();

        let err = apply_config_text(&state, Path::new("config.json"), "{ not json")
            .expect_err("invalid JSON is rejected");

        assert!(err.contains("invalid config JSON"), "{err}");
        assert_eq!(state.dynamics(), before);
        assert!(state.dynamics().is_shadow());
    }

    /// A missing file (deleted/renamed config) keeps the old settings.
    #[tokio::test]
    async fn missing_file_keeps_the_old_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("config.json");
        let state = state_with(Config::default()).await;
        let before = state.dynamics();

        let err = reload_from_path(&state, &missing).expect_err("missing file is rejected");

        assert!(err.contains("read"), "{err}");
        assert_eq!(state.dynamics(), before);
    }

    /// Gate: a real file write through the watcher is observed within 2 s
    /// (bounded timeout), while an unrelated sibling file does not reload.
    #[tokio::test]
    async fn watcher_applies_a_file_write_within_two_seconds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir = std::fs::canonicalize(dir.path()).expect("canonicalize tempdir");
        let path = dir.join("config.json");
        std::fs::write(&path, config_text("shadow", false)).expect("seed config");

        let cfg = Config {
            config_path: path.display().to_string(),
            ..Config::default()
        };
        let state = state_with(cfg).await;
        let shutdown = CancellationToken::new();
        let handle = start(&state, shutdown.clone()).expect("watcher starts");

        // Exact-path filter: a sibling write must not reload.
        std::fs::write(dir.join("other.json"), "{}").expect("sibling write");
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(
            state.dynamics().is_shadow(),
            "only the loaded config path is watched"
        );

        std::fs::write(&path, config_text("enforce", true)).expect("edit config");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if state.dynamics().is_enforce() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("watcher applies the edit within 2s");
        assert!(state.dynamics().retrieval);

        shutdown.cancel();
        let joined = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("watcher stops on the shutdown token");
        assert!(joined.is_ok(), "watcher task joins cleanly: {joined:?}");
    }
}
