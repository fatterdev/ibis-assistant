//! WQ-11 T1.4 live evidence: idempotent batch ledger + notification claim.
//!
//! Run against SurrealDB 4.0.0:
//! ```text
//! $env:IBIS_SPIKE_SURREAL_URL='ws://127.0.0.1:38000'
//! $env:IBIS_LIVE_REQUIRED='1'
//! cargo test -p ibis-ingest-logs --test idempotency_live -- --nocapture --test-threads=1
//! ```
//! Each test uses a scratch database and removes it at the end. With
//! `IBIS_LIVE_REQUIRED=1` an unreachable server fails instead of skipping.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ibis_db::executor::{Executor, SurrealDbExecutor};
use ibis_db::schema;
use ibis_ingest_logs::{BatchStore, DedupeBegin, LogIngestDedupe, Notifier};
use surrealdb::types::SurrealValue;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Barrier;

const DEFAULT_URL: &str = "ws://127.0.0.1:38000";
const NS: &str = "ibis_db_tests";

async fn connect_scratch() -> Option<(Arc<dyn Executor>, String)> {
    let url = std::env::var("IBIS_SPIKE_SURREAL_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let db_name = format!("wq11_t14_{}", uuid::Uuid::new_v4().simple());
    match SurrealDbExecutor::connect(&url, NS, &db_name, "root", "root").await {
        Ok(exec) => {
            let exec = Arc::new(exec) as Arc<dyn Executor>;
            schema::init_schema(exec.as_ref()).await.expect("schema");
            Some((exec, db_name))
        }
        Err(err) => {
            if std::env::var("IBIS_LIVE_REQUIRED").as_deref() == Ok("1") {
                panic!("IBIS_LIVE_REQUIRED=1 but SurrealDB is unreachable: {err}");
            }
            eprintln!("live: SurrealDB not reachable ({err}), skipping");
            None
        }
    }
}

async fn cleanup(exec: &Arc<dyn Executor>, db_name: &str) {
    let _ = exec
        .execute(&format!("REMOVE DATABASE IF EXISTS {db_name};"))
        .await;
}

async fn count(exec: &Arc<dyn Executor>, table: &str) -> i64 {
    #[derive(Debug, surrealdb::types::SurrealValue)]
    struct CountRow {
        count: Option<i64>,
    }
    let sql = format!("SELECT count() FROM {table} GROUP ALL;");
    let rows: Vec<CountRow> = exec
        .smart_query(&sql, ibis_db::executor::Vars::new())
        .await
        .expect("count")
        .rows(&sql)
        .expect("decode count");
    rows.first().and_then(|row| row.count).unwrap_or(0)
}

/// Minimal SMTP sink: accepts one message per connection, counts completed
/// DATA blocks.
async fn fake_smtp() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let messages = Arc::new(AtomicUsize::new(0));
    let counter = messages.clone();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let counter = counter.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = tokio::io::split(socket);
                let mut reader = BufReader::new(read_half);
                if write_half
                    .write_all(b"220 fake-smtp ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut in_data = false;
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if in_data {
                        if line == ".\r\n" || line == ".\n" {
                            in_data = false;
                            counter.fetch_add(1, Ordering::SeqCst);
                            let _ = write_half.write_all(b"250 2.0.0 queued\r\n").await;
                        }
                        continue;
                    }
                    let cmd = line.trim_end().to_uppercase();
                    let reply: &[u8] = if cmd.starts_with("EHLO") || cmd.starts_with("HELO") {
                        b"250-fake-smtp\r\n250 OK\r\n"
                    } else if cmd.starts_with("MAIL FROM") || cmd.starts_with("RCPT TO") {
                        b"250 OK\r\n"
                    } else if cmd == "DATA" {
                        in_data = true;
                        b"354 End data with <CR><LF>.<CR><LF>\r\n"
                    } else if cmd.starts_with("AUTH") {
                        b"235 2.7.0 authentication successful\r\n"
                    } else if cmd == "QUIT" {
                        let _ = write_half.write_all(b"221 Bye\r\n").await;
                        break;
                    } else {
                        b"250 OK\r\n"
                    };
                    if write_half.write_all(reply).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, messages)
}

fn smtp_cfg(port: u16) -> Arc<ibis_core::config::Config> {
    let mut cfg = ibis_core::config::Config::default();
    cfg.smtp.enabled = true;
    cfg.smtp.host = "127.0.0.1".into();
    cfg.smtp.port = i64::from(port);
    cfg.smtp.encryption = "none".into();
    cfg.smtp.from = "test-sender@example.com".into();
    cfg.smtp.to = "test-receiver@example.com".into();
    cfg.smtp.aggregation_window = "1h".into();
    cfg.smtp.emergency_severity_threshold = 9;
    Arc::new(cfg)
}

#[tokio::test]
async fn batch_ledger_replays_completed_and_reclaims_failed_or_expired() {
    let Some((db, db_name)) = connect_scratch().await else {
        return;
    };
    let store = BatchStore::new(db.clone(), 60);

    assert_eq!(
        store.begin("b1", "acme/api", "orders.log").await.unwrap(),
        DedupeBegin::New
    );
    store.complete("b1", 3, 1).await.unwrap();
    assert_eq!(
        store.begin("b1", "acme/api", "orders.log").await.unwrap(),
        DedupeBegin::Duplicate(ibis_ingest_logs::StoredBatch {
            accepted: 3,
            dropped: 1
        })
    );

    assert_eq!(
        store.begin("b2", "acme/api", "orders.log").await.unwrap(),
        DedupeBegin::New
    );
    store.fail("b2").await.unwrap();
    assert_eq!(
        store.begin("b2", "acme/api", "orders.log").await.unwrap(),
        DedupeBegin::New,
        "a failed batch is retryable"
    );

    assert_eq!(
        store.begin("b3", "acme/api", "orders.log").await.unwrap(),
        DedupeBegin::New
    );
    // Force the TTL into the past: the next begin reclaims it.
    let id = ibis_ingest_logs::batch_record_id("b3");
    db.execute(&format!("UPDATE {id} SET expires_at = time::now() - 1s;"))
        .await
        .expect("expire row");
    assert_eq!(
        store.begin("b3", "acme/api", "orders.log").await.unwrap(),
        DedupeBegin::New,
        "an expired row is reclaimable"
    );

    // Two concurrent first writers: exactly one owns the batch.
    let store_a = BatchStore::new(db.clone(), 60);
    let store_b = BatchStore::new(db.clone(), 60);
    let barrier = Arc::new(Barrier::new(2));
    let a = {
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            store_a.begin("race", "acme/api", "orders.log").await
        })
    };
    let b = {
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            store_b.begin("race", "acme/api", "orders.log").await
        })
    };
    let (a, b) = tokio::join!(a, b);
    let outcomes = [a.unwrap().unwrap(), b.unwrap().unwrap()];
    assert_eq!(
        outcomes.iter().filter(|o| **o == DedupeBegin::New).count(),
        1,
        "exactly one writer wins the batch: {outcomes:?}"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| **o == DedupeBegin::InProgress)
            .count(),
        1,
        "the loser sees an in-flight batch: {outcomes:?}"
    );

    cleanup(&db, &db_name).await;
}

#[tokio::test]
async fn two_notifiers_send_one_digest() {
    let Some((db, db_name)) = connect_scratch().await else {
        return;
    };
    let (port, messages) = fake_smtp().await;
    let cfg = smtp_cfg(port);
    let notifier = Notifier::new(cfg.clone(), Some(db.clone()));

    const ROWS: usize = 80;
    for index in 0..ROWS {
        notifier
            .queue_notification(
                "acme/api",
                "orders.log",
                1 + (index % 3),
                5,
                &format!("race row {index}"),
            )
            .await
            .expect("queue row");
    }
    assert_eq!(count(&db, "log_pending_notification").await, ROWS as i64);

    let barrier = Arc::new(Barrier::new(2));
    let reader_a = Notifier::with_owner(cfg.clone(), Some(db.clone()), "owner-a");
    let reader_b = Notifier::with_owner(cfg.clone(), Some(db.clone()), "owner-b");
    let a = {
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            reader_a.process_pending_notifications().await
        })
    };
    let b = {
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            reader_b.process_pending_notifications().await
        })
    };
    let (a, b) = tokio::join!(a, b);
    a.expect("reader a task").expect("reader a");
    b.expect("reader b task").expect("reader b");

    assert_eq!(
        messages.load(Ordering::SeqCst),
        1,
        "two clients must send exactly one digest"
    );
    assert_eq!(
        count(&db, "log_pending_notification").await,
        0,
        "the claimed rows are deleted after the digest"
    );

    cleanup(&db, &db_name).await;
}

#[tokio::test]
async fn expired_claim_is_taken_over_by_the_next_client() {
    let Some((db, db_name)) = connect_scratch().await else {
        return;
    };
    let (port, messages) = fake_smtp().await;
    let cfg = smtp_cfg(port);
    let notifier = Notifier::new(cfg.clone(), Some(db.clone()));
    notifier
        .queue_notification("acme/api", "orders.log", 1, 5, "orphaned claim")
        .await
        .expect("queue row");
    // Simulate a sender that crashed after claiming (lease in the past).
    db.execute(
        "UPDATE log_pending_notification SET claimed_by = 'dead-client', claim_expires_at = time::now() - 1s;",
    )
    .await
    .expect("seed expired claim");

    let reader = Notifier::with_owner(cfg, Some(db.clone()), "owner-next");
    reader
        .process_pending_notifications()
        .await
        .expect("takeover");
    assert_eq!(messages.load(Ordering::SeqCst), 1, "takeover sends once");
    assert_eq!(count(&db, "log_pending_notification").await, 0);

    cleanup(&db, &db_name).await;
}
