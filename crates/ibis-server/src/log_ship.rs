//! `ibis logs ship` - stdin -> NDJSON batches to the WQ-11 async endpoint.
//!
//! The command is a thin wrapper over `ibis-log-sink`: the same batching,
//! gzip, idempotency, retry and version-header behaviour used by Rust
//! producers, with stdin as the source. It never reads or writes a log file;
//! the producer owns the bytes.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::time::Duration;

use ibis_core::config::Config;
use ibis_log_sink::{ship_reader, LogSink, LogSinkConfig};

pub fn run_log_ship(args: &[String]) -> i32 {
    let cfg = Config::load();
    let (flags, switches) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("logs ship: {error}");
            usage();
            return 2;
        }
    };
    if switches.contains("--help") || switches.contains("-h") {
        usage();
        return 0;
    }

    let endpoint = flags
        .get("--url")
        .cloned()
        .unwrap_or_else(|| default_base_url(&cfg));
    let project = flags
        .get("--project")
        .cloned()
        .unwrap_or_else(|| "HTTPIngest".to_string());
    let source = flags
        .get("--source")
        .cloned()
        .unwrap_or_else(|| "stdin.log".to_string());
    let api_key = flags
        .get("--api-key")
        .cloned()
        .unwrap_or_else(|| cfg.log_ingestion.http.api_key.clone());
    let timeout_ms = flags
        .get("--timeout-ms")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(cfg.log_ingestion.sink.timeout_ms.max(1));
    let batch_size = flags
        .get("--batch-size")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(200);
    let flush_ms = flags
        .get("--flush-ms")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1000);
    let queue = flags
        .get("--queue")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(4096);

    let config = LogSinkConfig {
        endpoint,
        api_key,
        project,
        source,
        version_ref: flags.get("--version").cloned(),
        batch_size,
        flush_interval: Duration::from_millis(flush_ms.max(1)),
        queue_capacity: queue,
        timeout: Duration::from_millis(timeout_ms.max(1)),
        gzip: !switches.contains("--no-gzip"),
        drop_oldest: !switches.contains("--no-drop-oldest"),
        retries: 3,
    };

    let sink = match LogSink::new(config) {
        Ok(sink) => sink,
        Err(error) => {
            eprintln!("logs ship: {error}");
            return 2;
        }
    };

    let stdin = std::io::stdin();
    let report = match ship_reader(&sink, stdin.lock()) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("logs ship: cannot read stdin: {error}");
            let _ = sink.shutdown();
            return 1;
        }
    };
    let stats = sink.shutdown();

    if switches.contains("--json") {
        let payload = serde_json::json!({
            "lines": report.lines,
            "queued": stats.queued,
            "sent": stats.sent,
            "dropped": stats.dropped,
            "batches": stats.batches,
            "errors": stats.errors,
        });
        println!("{payload}");
    } else {
        println!(
            "logs ship: lines={} queued={} sent={} dropped={} batches={} errors={}",
            report.lines, stats.queued, stats.sent, stats.dropped, stats.batches, stats.errors
        );
    }
    let _ = std::io::stdout().flush();
    if stats.errors > 0 {
        1
    } else {
        0
    }
}

fn default_base_url(cfg: &Config) -> String {
    let mut host = cfg.bind_address.trim().to_string();
    if host.is_empty() || host == "0.0.0.0" {
        host = "127.0.0.1".to_string();
    } else if host == "::" {
        host = "[::1]".to_string();
    } else if host.contains(':') && !host.starts_with('[') {
        host = format!("[{host}]");
    }
    format!("http://{host}:{}", cfg.port)
}

fn parse_args(args: &[String]) -> Result<(HashMap<String, String>, HashSet<String>), String> {
    let value_flags: HashSet<&str> = [
        "--url",
        "--api-key",
        "--project",
        "--source",
        "--version",
        "--batch-size",
        "--flush-ms",
        "--timeout-ms",
        "--queue",
    ]
    .into_iter()
    .collect();
    let switch_flags: HashSet<&str> = ["--no-gzip", "--no-drop-oldest", "--json", "--help", "-h"]
        .into_iter()
        .collect();
    let mut flags = HashMap::new();
    let mut switches = HashSet::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if let Some((flag, value)) = arg.split_once('=') {
            if !value_flags.contains(flag) {
                return Err(format!("unknown flag {flag}"));
            }
            flags.insert(flag.to_string(), value.to_string());
            index += 1;
            continue;
        }
        if value_flags.contains(arg) {
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("{arg} needs a value"))?;
            flags.insert(arg.to_string(), value.clone());
            index += 2;
            continue;
        }
        if switch_flags.contains(arg) {
            switches.insert(arg.to_string());
            index += 1;
            continue;
        }
        return Err(format!("unknown argument {arg}"));
    }
    Ok((flags, switches))
}

fn usage() {
    eprintln!(
        "Usage: ibis logs ship [--url <base|endpoint>] [--api-key <key>] \
         [--project <project>] [--source <source>] [--version <version_ref>] \
         [--batch-size <n>] [--flush-ms <n>] [--timeout-ms <n>] [--queue <n>] \
         [--no-gzip] [--no-drop-oldest] [--json]\n\
         \n\
         Reads NDJSON lines from stdin and posts batches to the Ibis async\n\
         ingest endpoint. The endpoint must be mounted with\n\
         log_ingestion.http.mode=async and log_ingestion.http.enabled=true.\n\
         The producer never writes a log file; the file/spool remains the\n\
         durable channel."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_value_and_switch_flags() {
        let args = vec![
            "--project".to_string(),
            "acme".to_string(),
            "--batch-size=50".to_string(),
            "--no-gzip".to_string(),
        ];
        let (flags, switches) = parse_args(&args).unwrap();
        assert_eq!(flags.get("--project").map(String::as_str), Some("acme"));
        assert_eq!(flags.get("--batch-size").map(String::as_str), Some("50"));
        assert!(switches.contains("--no-gzip"));
    }

    #[test]
    fn rejects_unknown_flags() {
        assert!(parse_args(&["--bogus".to_string()]).is_err());
        assert!(parse_args(&["--project".to_string()]).is_err());
    }
}
