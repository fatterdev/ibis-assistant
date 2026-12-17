//! Read-only probes for `ibis doctor` / `ibis status` (WQ-14 T0.2).
//!
//! Every query is a `SELECT`/`RETURN`; the module never issues `CREATE`,
//! `UPDATE`, `UPSERT`, `DELETE` or DDL. Failures are warnings in the snapshot.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ibis_core::config::Config;
use ibis_core::health::{
    HealthScope, HealthSection, HealthSnapshot, HealthStatus, MetricLabelKey, MetricName,
    MetricSample,
};
use ibis_db::executor::{Executor, SurrealDbExecutor, Vars};
use ibis_search::rows;

/// Connection target shared by the CLI commands.
#[derive(Debug, Clone)]
pub struct ProbeTarget {
    pub url: String,
    pub ns: String,
    pub db: String,
    pub user: String,
    pub pass: String,
    pub timeout_ms: u64,
}

impl ProbeTarget {
    pub fn from_config(cfg: &Config) -> Self {
        ProbeTarget {
            url: cfg.db_url.clone(),
            ns: cfg.db_namespace.clone(),
            db: cfg.db_database.clone(),
            user: cfg.db_user.clone(),
            pass: cfg.db_password.clone(),
            timeout_ms: cfg.health.query_timeout_ms,
        }
    }
}

pub async fn connect(target: &ProbeTarget) -> Result<Arc<dyn Executor>, String> {
    let mut executor = SurrealDbExecutor::connect(
        &target.url,
        &target.ns,
        &target.db,
        &target.user,
        &target.pass,
    )
    .await
    .map_err(|error| {
        format!(
            "db connect failed: {}",
            ibis_core::health::sanitize_text(&error.to_string(), 200)
        )
    })?;
    executor.set_timeout(Duration::from_millis(target.timeout_ms.max(250)));
    Ok(Arc::new(executor))
}

pub(crate) async fn scalar(db: &dyn Executor, sql: &str) -> Result<f64, String> {
    let outcome = db
        .smart_query(sql, Vars::new())
        .await
        .map_err(|error| error.to_string())?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    let value = rows::object_rows(&rows)
        .first()
        .map(|row| rows::numeric_float(rows::field(row, "value")))
        .unwrap_or(0.0);
    // `math::max` over an empty set is `-inf` on SurrealDB 4.0; a metric is a
    // finite number, so an empty aggregate is reported as zero.
    Ok(if value.is_finite() { value } else { 0.0 })
}

pub(crate) async fn scalar_string(db: &dyn Executor, sql: &str) -> Result<String, String> {
    let outcome = db
        .smart_query(sql, Vars::new())
        .await
        .map_err(|error| error.to_string())?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .first()
        .map(|row| rows::scalar_string(rows::field(row, "value")))
        .unwrap_or_default())
}

pub(crate) async fn grouped(db: &dyn Executor, sql: &str) -> Result<Vec<(String, f64)>, String> {
    let outcome = db
        .smart_query(sql, Vars::new())
        .await
        .map_err(|error| error.to_string())?;
    let rows = rows::normalize_rows(&outcome).unwrap_or_default();
    Ok(rows::object_rows(&rows)
        .into_iter()
        .map(|row| {
            (
                rows::scalar_string(rows::field(row, "key")),
                rows::numeric_float(rows::field(row, "value")),
            )
        })
        .filter(|(key, _)| !key.is_empty())
        .collect())
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn sample(name: MetricName, value: f64, project: Option<&str>) -> MetricSample {
    let mut sample = MetricSample::new(name, value, now_rfc3339());
    if name.scope() == HealthScope::Project {
        if let Some(project) = project {
            sample = sample.with_project(project);
        }
    }
    sample
}

/// Resolves the optional `--project` argument to a normalized key and a
/// SurrealQL filter. An unsafe id never reaches the query.
fn project_filter(cfg: &Config, project: Option<&str>) -> (Option<String>, String) {
    let Some(raw) = project else {
        return (None, "true".to_string());
    };
    let key = cfg.project_key(raw);
    let id = ibis_db::ids::format_record_id("repo", &key);
    if ibis_db::ids::is_safe_record_id(&id) {
        (Some(key), format!("project = {id}"))
    } else {
        (Some(key), "true".to_string())
    }
}

/// Bounded recursive size of a directory. Returns `(total, journal)`; the
/// journal bytes are the `.wal`/`.journal` files only.
fn dir_size_bounded(root: &Path, max_entries: usize) -> (u64, u64) {
    let mut total = 0u64;
    let mut journal = 0u64;
    let mut seen = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if seen >= max_entries {
                return (total, journal);
            }
            seen += 1;
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            total = total.saturating_add(metadata.len());
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if extension == "wal" || extension == "journal" {
                journal = journal.saturating_add(metadata.len());
            }
        }
    }
    (total, journal)
}

fn file_bytes(path: &str) -> u64 {
    std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn claims_count(cfg: &Config) -> u64 {
    let root = if cfg.workspace.trim().is_empty() {
        std::path::PathBuf::from(".")
    } else {
        std::path::PathBuf::from(cfg.workspace.trim())
    };
    let claims = root.join(".ibis").join("claims");
    let Ok(entries) = std::fs::read_dir(claims) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .count() as u64
}

fn git_output(repo: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|text| text.trim().to_string())
}

async fn git_lag(db: &dyn Executor, cfg: &Config, snapshot: &mut HealthSnapshot) {
    for configured in cfg.projects.iter().take(5) {
        let path = configured.working_repo_path.trim();
        if path.is_empty() {
            continue;
        }
        let key = cfg.project_key(&configured.name);
        if git_output(path, &["rev-parse", "--verify", "HEAD"]).is_none() {
            snapshot.warn(format!("git: project {key} is not a readable repository"));
            continue;
        }
        let repo_id = ibis_db::ids::format_record_id("repo", &key);
        if !ibis_db::ids::is_safe_record_id(&repo_id) {
            snapshot.warn(format!("git: project {key} has an unsafe repo id"));
            continue;
        }
        let latest = scalar_string(
            db,
            &format!(
                "SELECT hash AS value FROM commit WHERE repo = {repo_id} ORDER BY date DESC LIMIT 1;"
            ),
        )
        .await
        .unwrap_or_default();
        let lag_commits = if latest.is_empty() {
            git_output(path, &["rev-list", "--count", "HEAD"])
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.0)
        } else {
            git_output(path, &["rev-list", "--count", &format!("{latest}..HEAD")])
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.0)
        };
        let db_ts = scalar(
            db,
            &format!(
                "SELECT time::unix(date) AS value FROM commit WHERE repo = {repo_id} ORDER BY date DESC LIMIT 1;"
            ),
        )
        .await
        .unwrap_or(0.0);
        let head_ts = git_output(path, &["log", "-1", "--format=%ct"])
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(0.0);
        let lag_hours = if db_ts > 0.0 && head_ts > 0.0 {
            ((head_ts - db_ts) / 3_600.0).max(0.0)
        } else {
            0.0
        };
        let label = key.as_str();
        snapshot.push(
            HealthSection::Git,
            sample(MetricName::GitIngestLagCommits, lag_commits, Some(label)),
        );
        snapshot.push(
            HealthSection::Git,
            sample(MetricName::GitIngestLagHours, lag_hours, Some(label)),
        );
    }
}

/// Collects the cheap light snapshot (WQ-14 §7.1): DB ping, sidecar, task
/// counts, oldest queued, log size. No table counts, no git, no filesystem
/// walk.
pub async fn collect_light(
    cfg: &Config,
    target: &ProbeTarget,
    existing: Option<&dyn Executor>,
) -> HealthSnapshot {
    let mut snapshot = HealthSnapshot::new(
        HealthScope::Global,
        None,
        HealthStatus::Ok,
        crate::mcp_server::VERSION,
        cfg.runtime.role.clone(),
        0,
    );
    snapshot.push(
        HealthSection::Storage,
        sample(
            MetricName::StorageLogBytes,
            file_bytes(&cfg.log_file) as f64,
            None,
        ),
    );
    if !cfg.health.enabled {
        snapshot.status = HealthStatus::Disabled;
        snapshot.warn("health.enabled=false: collector and probes are disabled");
        return snapshot;
    }
    let owned = if existing.is_none() {
        match connect(target).await {
            Ok(db) => Some(db),
            Err(error) => {
                tracing::debug!(
                    "[HEALTH] db connect failed: {}",
                    crate::health::safe_error(&error)
                );
                snapshot.status = HealthStatus::Error;
                snapshot.warn("db connect failed");
                return snapshot;
            }
        }
    } else {
        None
    };
    let db = existing.or(owned.as_deref()).expect("db handle");
    let ping_start = Instant::now();
    if let Err(error) = db.smart_query("RETURN 1;", Vars::new()).await {
        tracing::debug!(
            "[HEALTH] db ping failed: {}",
            crate::health::safe_error(&error)
        );
        snapshot.status = HealthStatus::Error;
        snapshot.warn("db ping failed");
        return snapshot;
    }
    let ping_ms = ping_start.elapsed().as_secs_f64() * 1_000.0;
    snapshot.push(
        HealthSection::Runtime,
        sample(MetricName::RuntimeDbLatencyMs, ping_ms, None),
    );
    snapshot.push(
        HealthSection::Runtime,
        sample(MetricName::RuntimeSidecarUp, 1.0, None),
    );
    match grouped(
        db,
        "SELECT status AS key, count() AS value FROM task GROUP BY status;",
    )
    .await
    {
        Ok(groups) => {
            for (status, value) in groups {
                let metric = match status.as_str() {
                    "queued" => Some(MetricName::RuntimeTasksQueued),
                    "running" => Some(MetricName::RuntimeTasksRunning),
                    "failed" => Some(MetricName::RuntimeTasksFailed),
                    _ => None,
                };
                if let Some(metric) = metric {
                    snapshot.push(HealthSection::Runtime, sample(metric, value, None));
                }
            }
        }
        Err(error) => {
            tracing::debug!(
                "[HEALTH] runtime.tasks query failed: {}",
                crate::health::safe_error(&error)
            );
            snapshot.warn("runtime.tasks: query failed");
        }
    }
    match scalar(
        db,
        "SELECT math::max(time::unix(time::now()) - time::unix(created_at)) AS value FROM task WHERE status = 'queued' GROUP ALL;",
    )
    .await
    {
        Ok(value) => snapshot.push(
            HealthSection::Runtime,
            sample(MetricName::RuntimeTasksOldestQueuedSecs, value, None),
        ),
        Err(error) => {
            tracing::debug!(
                "[HEALTH] runtime.tasks.oldest_queued_secs query failed: {}",
                crate::health::safe_error(&error)
            );
            snapshot.warn("runtime.tasks.oldest_queued_secs: query failed");
        }
    }
    if !snapshot.warnings.is_empty() {
        snapshot.status = HealthStatus::Degraded;
    }
    snapshot
}

/// Collects one read-only snapshot. The function never fails: a connection or
/// query error becomes `status=error`/`degraded` plus a warning.
pub async fn collect_snapshot(
    cfg: &Config,
    target: &ProbeTarget,
    project_arg: Option<&str>,
    existing: Option<&dyn Executor>,
) -> HealthSnapshot {
    let (project, filter) = project_filter(cfg, project_arg);
    let scope = if project.is_some() {
        HealthScope::Project
    } else {
        HealthScope::Global
    };
    let mut snapshot = HealthSnapshot::new(
        scope,
        project.clone(),
        HealthStatus::Ok,
        crate::mcp_server::VERSION,
        cfg.runtime.role.clone(),
        0,
    );

    // Filesystem probes run even when the DB is down.
    let (db_bytes, journal_bytes) = dir_size_bounded(Path::new(&cfg.db_data_path), 50_000);
    snapshot.push(
        HealthSection::Storage,
        sample(MetricName::StorageDbBytes, db_bytes as f64, None),
    );
    snapshot.push(
        HealthSection::Storage,
        sample(
            MetricName::StorageDbJournalBytes,
            journal_bytes as f64,
            None,
        ),
    );
    snapshot.push(
        HealthSection::Storage,
        sample(
            MetricName::StorageLogBytes,
            file_bytes(&cfg.log_file) as f64,
            None,
        ),
    );
    snapshot.push(
        HealthSection::Memory,
        sample(
            MetricName::MemoryClaimsGitCount,
            claims_count(cfg) as f64,
            project.as_deref(),
        ),
    );

    if !cfg.health.enabled {
        snapshot.status = HealthStatus::Disabled;
        snapshot.warn("health.enabled=false: collector and probes are disabled");
        return snapshot;
    }

    let owned = if existing.is_none() {
        match connect(target).await {
            Ok(db) => Some(db),
            Err(error) => {
                tracing::debug!(
                    "[HEALTH] db connect failed: {}",
                    crate::health::safe_error(&error)
                );
                snapshot.status = HealthStatus::Error;
                snapshot.warn("db connect failed");
                return snapshot;
            }
        }
    } else {
        None
    };
    let db = existing.or(owned.as_deref()).expect("db handle");

    let ping_start = Instant::now();
    if let Err(error) = db.smart_query("RETURN 1;", Vars::new()).await {
        tracing::debug!(
            "[HEALTH] db ping failed: {}",
            crate::health::safe_error(&error)
        );
        snapshot.status = HealthStatus::Error;
        snapshot.warn("db ping failed");
        return snapshot;
    }
    let ping_ms = ping_start.elapsed().as_secs_f64() * 1_000.0;
    snapshot.push(
        HealthSection::Runtime,
        sample(MetricName::RuntimeDbLatencyMs, ping_ms, None),
    );
    snapshot.push(
        HealthSection::Runtime,
        sample(MetricName::RuntimeSidecarUp, 1.0, None),
    );

    macro_rules! probe {
        ($section:expr, $name:expr, $sql:expr) => {{
            match scalar(db, $sql).await {
                Ok(value) => snapshot.push($section, sample($name, value, project.as_deref())),
                Err(error) => {
                    tracing::debug!(
                        "[HEALTH] {} query failed: {}",
                        $name.as_str(),
                        crate::health::safe_error(&error)
                    );
                    snapshot.warn(format!("{}: query failed", $name.as_str()));
                }
            }
        }};
    }

    probe!(
        HealthSection::Memory,
        MetricName::MemoryCurrentCount,
        &format!(
            "SELECT count() AS value FROM memory WHERE {filter} AND status = 'current' GROUP ALL;"
        )
    );
    probe!(
        HealthSection::Memory,
        MetricName::MemoryNew30d,
        &format!("SELECT count() AS value FROM memory WHERE {filter} AND created_at > time::now() - 30d GROUP ALL;")
    );
    probe!(
        HealthSection::Memory,
        MetricName::MemoryPendingReviewCount,
        &format!("SELECT count() AS value FROM memory WHERE {filter} AND details.review = 'pending' GROUP ALL;")
    );
    probe!(
        HealthSection::Memory,
        MetricName::MemoryPendingReviewOldestDays,
        &format!("SELECT math::max((time::unix(time::now()) - time::unix(created_at)) / 86400) AS value FROM memory WHERE {filter} AND details.review = 'pending' GROUP ALL;")
    );
    probe!(
        HealthSection::Memory,
        MetricName::MemorySuperseded30d,
        &format!("SELECT count() AS value FROM memory WHERE {filter} AND status = 'superseded' AND updated_at > time::now() - 30d GROUP ALL;")
    );
    probe!(
        HealthSection::Memory,
        MetricName::MemoryArchived30d,
        &format!("SELECT count() AS value FROM memory WHERE {filter} AND status = 'archived' AND updated_at > time::now() - 30d GROUP ALL;")
    );
    probe!(
        HealthSection::Memory,
        MetricName::MemoryObservationsBacklog,
        "SELECT count() AS value FROM task WHERE kind = 'memory_reflect' AND status IN ['queued', 'running'] GROUP ALL;"
    );

    match grouped(
        db,
        &format!("SELECT kind AS key, count() AS value FROM memory WHERE {filter} GROUP BY kind;"),
    )
    .await
    {
        Ok(groups) => {
            for (kind, value) in groups {
                let mut sample = sample(MetricName::MemoryByKindCount, value, project.as_deref());
                sample.labels.insert(MetricLabelKey::Kind, kind);
                snapshot.push(HealthSection::Memory, sample);
            }
        }
        Err(error) => {
            tracing::debug!(
                "[HEALTH] memory.by_kind.count query failed: {}",
                crate::health::safe_error(&error)
            );
            snapshot.warn("memory.by_kind.count: query failed");
        }
    }

    for table in [
        "memory",
        "reasoning",
        "source_file",
        "file_chunk",
        "commit",
        "symbol",
        "task",
        "memory_access",
        "co_activated",
        "log_source",
        "log_file",
        "issue",
        "repo",
    ] {
        match scalar(
            db,
            &format!("SELECT count() AS value FROM {table} GROUP ALL;"),
        )
        .await
        {
            Ok(value) => {
                let mut sample = sample(MetricName::StorageTableRows, value, None);
                sample
                    .labels
                    .insert(MetricLabelKey::Table, table.to_string());
                snapshot.push(HealthSection::Storage, sample);
            }
            Err(error) => {
                tracing::debug!(
                    "[HEALTH] storage.table.rows query failed: {}",
                    crate::health::safe_error(&error)
                );
                snapshot.warn("storage.table.rows: query failed");
            }
        }
    }

    for (table, metric) in [
        ("repo", MetricName::GitReposCount),
        ("commit", MetricName::GitCommitsCount),
        ("source_file", MetricName::GitFilesCount),
        ("file_chunk", MetricName::GitChunksCount),
    ] {
        match scalar(
            db,
            &format!("SELECT count() AS value FROM {table} GROUP ALL;"),
        )
        .await
        {
            Ok(value) => snapshot.push(
                HealthSection::Git,
                sample(metric, value, project.as_deref()),
            ),
            Err(error) => {
                tracing::debug!(
                    "[HEALTH] {} query failed: {}",
                    metric.as_str(),
                    crate::health::safe_error(&error)
                );
                snapshot.warn(format!("{}: query failed", metric.as_str()));
            }
        }
    }

    match grouped(
        db,
        "SELECT status AS key, count() AS value FROM task GROUP BY status;",
    )
    .await
    {
        Ok(groups) => {
            for (status, value) in groups {
                let metric = match status.as_str() {
                    "queued" => Some(MetricName::RuntimeTasksQueued),
                    "running" => Some(MetricName::RuntimeTasksRunning),
                    "failed" => Some(MetricName::RuntimeTasksFailed),
                    _ => None,
                };
                if let Some(metric) = metric {
                    snapshot.push(HealthSection::Runtime, sample(metric, value, None));
                }
            }
        }
        Err(error) => {
            tracing::debug!(
                "[HEALTH] runtime.tasks query failed: {}",
                crate::health::safe_error(&error)
            );
            snapshot.warn("runtime.tasks: query failed");
        }
    }
    probe!(
        HealthSection::Runtime,
        MetricName::RuntimeTasksOldestQueuedSecs,
        "SELECT math::max(time::unix(time::now()) - time::unix(created_at)) AS value FROM task WHERE status = 'queued' GROUP ALL;"
    );
    probe!(
        HealthSection::Ai,
        MetricName::AiTokensCount,
        "SELECT math::sum(tokens_used) AS value FROM system WHERE tokens_used != NONE GROUP ALL;"
    );

    git_lag(db, cfg, &mut snapshot).await;

    if !snapshot.warnings.is_empty() && snapshot.status == HealthStatus::Ok {
        snapshot.status = HealthStatus::Degraded;
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_size_counts_files_and_journal_bytes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), b"abc").unwrap();
        std::fs::write(dir.path().join("b.wal"), b"12345").unwrap();
        let (total, journal) = dir_size_bounded(dir.path(), 100);
        assert_eq!(total, 8);
        assert_eq!(journal, 5);
    }

    #[test]
    fn dir_size_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..10 {
            std::fs::write(dir.path().join(format!("{index}.bin")), b"x").unwrap();
        }
        let (total, _) = dir_size_bounded(dir.path(), 3);
        assert!(total <= 3, "cap must stop the walk, got {total}");
    }
}
