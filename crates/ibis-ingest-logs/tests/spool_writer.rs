//! Integration coverage for the WQ-11 `T1.2` spool through the public API
//! only: durable `.ready` batches, crash replay through a fresh [`Spool`],
//! rotation and quota. Unit-level details (atomic rename, sequence seeding,
//! retention) live in `src/spool.rs`.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use ibis_core::config::{Config, LogSpoolRotate};
use ibis_ingest_logs::spool::{Spool, SpoolError, SpoolOptions};

fn options(root: &Path) -> SpoolOptions {
    SpoolOptions {
        spool_root: root.join("_spool"),
        ingest_root: root.join("_ingest"),
        quota_bytes: 0,
        fsync: true,
        rotate: LogSpoolRotate::Daily,
        rotate_max_bytes: 64 * 1024 * 1024,
    }
}

fn lines(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn count_with_suffix(dir: &Path, suffix: &str) -> usize {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(suffix))
                .count()
        })
        .unwrap_or(0)
}

#[test]
fn crash_replay_preserves_every_line_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let batches: [(&str, Vec<String>); 3] = [
        ("b1", lines(&["api started", "listening on :8080"])),
        ("b2", lines(&["GET /health 200"])),
        ("b3", lines(&["ERROR db timeout", "retrying"])),
    ];

    {
        let spool = Spool::open(options(tmp.path())).unwrap();
        for (batch_id, payload) in &batches {
            let ready = spool
                .write_batch("acme/api", "orders.log", batch_id, payload)
                .unwrap();
            assert!(ready.exists(), "the batch must be durable before 202");
            assert!(spool.pending_bytes() > 0);
        }
    } // writer dropped with three pending `.ready` files (the crash window)

    let spool = Spool::open(options(tmp.path())).unwrap();
    let outcome = spool.drain_now().unwrap();
    assert!(!outcome.skipped);
    assert_eq!(outcome.batches, 3);
    assert_eq!(outcome.lines, 5);
    assert_eq!(outcome.corrupt, 0);
    assert_eq!(spool.pending_bytes(), 0);

    let source_dir = spool.spool_root().join("acme_api").join("orders.log");
    assert_eq!(count_with_suffix(&source_dir, ".ndjson.ready"), 0);
    assert_eq!(count_with_suffix(&source_dir, ".ndjson.done"), 3);

    let active = spool
        .ingest_root()
        .join("acme_api")
        .join("orders.log")
        .join(format!("{}.log", Utc::now().format("%Y-%m-%d")));
    let expected = batches
        .iter()
        .flat_map(|(_, payload)| payload.iter())
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    assert_eq!(fs::read_to_string(active).unwrap(), expected);
}

#[test]
fn quota_rejects_without_leaving_a_partial_batch() {
    let tmp = tempfile::tempdir().unwrap();
    let mut opts = options(tmp.path());
    opts.quota_bytes = 32;
    let spool = Spool::open(opts).unwrap();

    let mut accepted = 0;
    let mut rejected = 0;
    for index in 0..10 {
        match spool.write_batch(
            "acme",
            "app.log",
            &format!("batch-{index}"),
            &lines(&["0123456789"]),
        ) {
            Ok(_) => accepted += 1,
            Err(SpoolError::QuotaExceeded { .. }) => rejected += 1,
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(accepted > 0, "the first batches must fit");
    assert!(rejected > 0, "the quota must eventually reject");

    let source_dir = spool.spool_root().join("acme").join("app.log");
    assert_eq!(count_with_suffix(&source_dir, ".ndjson.tmp"), 0);
    assert_eq!(count_with_suffix(&source_dir, ".ndjson.ready"), accepted);
    assert!(spool.pending_bytes() <= 32);
}

#[test]
fn size_rotation_spans_multiple_active_logs() {
    let tmp = tempfile::tempdir().unwrap();
    let spool = Spool::open(SpoolOptions {
        rotate: LogSpoolRotate::Size,
        rotate_max_bytes: 16,
        ..options(tmp.path())
    })
    .unwrap();

    for index in 0..4 {
        spool
            .write_batch(
                "acme",
                "app.log",
                &format!("b{index}"),
                &lines(&["0123456789"]),
            )
            .unwrap();
        spool.drain_now().unwrap();
    }

    let dir = spool.ingest_root().join("acme").join("app.log");
    let day = Utc::now().format("%Y-%m-%d").to_string();
    let mut parts: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
        .collect();
    parts.sort();
    assert!(parts.len() >= 2, "16-byte parts must rotate: {parts:?}");
    let total: String = parts
        .iter()
        .map(|path| fs::read_to_string(path).unwrap())
        .collect();
    assert_eq!(total.lines().count(), 4);
    assert!(dir.join(format!("{day}-0001.log")).exists());
}

#[test]
fn options_default_to_the_logs_root() {
    let mut cfg = Config {
        logs_root: "/tmp/ibis-logs".to_string(),
        ..Config::default()
    };
    let opts = SpoolOptions::from_config(&cfg);
    assert_eq!(opts.spool_root, PathBuf::from("/tmp/ibis-logs/_spool"));
    assert_eq!(opts.ingest_root, PathBuf::from("/tmp/ibis-logs/_ingest"));

    cfg.log_ingestion.spool.mode = "spool".into();
    cfg.log_ingestion.spool.dir = "/var/lib/ibis/spool".into();
    let opts = SpoolOptions::from_config(&cfg);
    assert_eq!(opts.spool_root, PathBuf::from("/var/lib/ibis/spool"));
}
