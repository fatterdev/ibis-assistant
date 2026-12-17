//! CLI entry points for `ibis doctor`, `ibis status`,
//! `ibis dynamics report` (WQ-14 T0.2) and `ibis health advice ...` (T2.2).
//!
//! Exit codes:
//! - report commands: `0` ok, `1` degraded/disabled, `2` error or usage;
//! - `health advice list`: `0` at least one row, `1` no rows, `2` usage/DB;
//! - `health advice ack|dismiss|apply`: `0` changed, `1` unknown id/already
//!   terminal/no change, `2` usage/DB.

use ibis_core::config::Config;
use ibis_core::health::{
    AdviceRuleId, AdviceStatus, HealthAdvice, HealthAdviceMode, HealthSection, Severity,
};
use ibis_search::health::AdviceQuery;

use super::advice::{self, LifecycleAction};
use super::dynamics;
use super::probe::{self, ProbeTarget};
use super::report;

/// Connection overrides shared by every in-process CLI command.
#[derive(Debug, Default, Clone)]
struct Connection {
    url: Option<String>,
    ns: Option<String>,
    db: Option<String>,
    user: Option<String>,
    pass: Option<String>,
}

impl Connection {
    fn target(&self, cfg: &Config) -> ProbeTarget {
        let mut target = ProbeTarget::from_config(cfg);
        if let Some(url) = &self.url {
            target.url = url.clone();
        }
        if let Some(ns) = &self.ns {
            target.ns = ns.clone();
        }
        if let Some(db) = &self.db {
            target.db = db.clone();
        }
        if let Some(user) = &self.user {
            target.user = user.clone();
        }
        if let Some(pass) = &self.pass {
            target.pass = pass.clone();
        }
        target
    }

    /// Handles one connection flag; `false` means "not a connection flag".
    fn set(
        &mut self,
        arg: &str,
        value: impl FnOnce() -> Result<String, String>,
    ) -> Result<bool, String> {
        match arg {
            "--url" => self.url = Some(value()?),
            "--ns" => self.ns = Some(value()?),
            "--db" => self.db = Some(value()?),
            "--user" => self.user = Some(value()?),
            "--pass" => self.pass = Some(value()?),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn take_value(args: &[String], index: &mut usize, name: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{name} requires a value"))
}

#[derive(Debug, Default)]
struct Options {
    json: bool,
    project: Option<String>,
    section: Option<HealthSection>,
    since_days: u32,
    out: Option<String>,
    conn: Connection,
}

fn parse_report(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        since_days: 14,
        ..Options::default()
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let value = |index: &mut usize, name: &str| take_value(args, index, name);
        if options.conn.set(arg, || value(&mut index, arg))? {
            index += 1;
            continue;
        }
        match arg {
            "--json" => options.json = true,
            "--project" => options.project = Some(value(&mut index, "--project")?),
            "--section" => {
                let value = value(&mut index, "--section")?;
                options.section = Some(
                    report::section_from_str(&value)
                        .ok_or_else(|| format!("unknown section {value:?}"))?,
                );
            }
            "--since" => {
                let value = value(&mut index, "--since")?;
                options.since_days = parse_since(&value)?;
            }
            "--out" => options.out = Some(value(&mut index, "--out")?),
            "-h" | "--help" => return Err("help".to_string()),
            other => return Err(format!("unknown argument {other:?}")),
        }
        index += 1;
    }
    Ok(options)
}

fn parse_since(value: &str) -> Result<u32, String> {
    let trimmed = value.trim();
    let days = trimmed.strip_suffix('d').unwrap_or(trimmed);
    let days = days
        .parse::<u32>()
        .map_err(|_| format!("invalid --since {value:?} (use e.g. 14d)"))?;
    if days == 0 {
        return Err("--since must be at least 1d".to_string());
    }
    Ok(days.clamp(1, 365))
}

fn emit(text: &str, out: Option<&str>) -> Result<(), String> {
    if let Some(path) = out {
        std::fs::write(path, text).map_err(|error| format!("write {path}: {error}"))?;
        eprintln!("report written to {path}");
    } else {
        print!("{text}");
        if !text.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

fn json_or_text<T: serde::Serialize>(
    json: bool,
    value: &T,
    text: String,
) -> Result<String, String> {
    if json {
        serde_json::to_string_pretty(value).map_err(|error| format!("serialize report: {error}"))
    } else {
        Ok(text)
    }
}

fn run(args: &[String], command: Command) -> i32 {
    let cfg = Config::load();
    let options = match parse_report(args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    let target = options.conn.target(&cfg);
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tokio runtime: {error}");
            return 2;
        }
    };

    match command {
        Command::Doctor | Command::Status => {
            let snapshot = runtime.block_on(probe::collect_snapshot(
                &cfg,
                &target,
                options.project.as_deref(),
                None,
            ));
            let text = if command == Command::Status {
                format!("{}\n", report::status_line(&snapshot))
            } else {
                report::render_text(&snapshot, options.section)
            };
            let payload = match json_or_text(options.json, &snapshot, text) {
                Ok(payload) => payload,
                Err(error) => {
                    eprintln!("{error}");
                    return 2;
                }
            };
            if let Err(error) = emit(&payload, options.out.as_deref()) {
                eprintln!("{error}");
                return 2;
            }
            report::exit_code(&snapshot)
        }
        Command::DynamicsReport => {
            let db = match runtime.block_on(probe::connect(&target)) {
                Ok(db) => db,
                Err(error) => {
                    eprintln!("dynamics report: {error}");
                    return 2;
                }
            };
            let report = runtime.block_on(dynamics::collect(&*db, options.since_days));
            let text = report::render_dynamics_text(&report);
            let payload = match json_or_text(options.json, &report, text) {
                Ok(payload) => payload,
                Err(error) => {
                    eprintln!("{error}");
                    return 2;
                }
            };
            if let Err(error) = emit(&payload, options.out.as_deref()) {
                eprintln!("{error}");
                return 2;
            }
            if report.status == "ok" {
                0
            } else {
                1
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Doctor,
    Status,
    DynamicsReport,
}

pub fn run_doctor(args: &[String]) -> i32 {
    run(args, Command::Doctor)
}

pub fn run_status(args: &[String]) -> i32 {
    run(args, Command::Status)
}

pub fn run_dynamics_report(args: &[String]) -> i32 {
    run(args, Command::DynamicsReport)
}

// ---------------------------------------------------------------------------
// `ibis health advice ...` (T2.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdviceCommand {
    List,
    Ack,
    Dismiss,
    Apply,
}

impl AdviceCommand {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "list" => Some(AdviceCommand::List),
            "ack" => Some(AdviceCommand::Ack),
            "dismiss" => Some(AdviceCommand::Dismiss),
            "apply" => Some(AdviceCommand::Apply),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            AdviceCommand::List => "list",
            AdviceCommand::Ack => "ack",
            AdviceCommand::Dismiss => "dismiss",
            AdviceCommand::Apply => "apply",
        }
    }

    fn lifecycle(self) -> Option<LifecycleAction> {
        match self {
            AdviceCommand::List => None,
            AdviceCommand::Ack => Some(LifecycleAction::Acknowledge),
            AdviceCommand::Dismiss => Some(LifecycleAction::Dismiss),
            AdviceCommand::Apply => Some(LifecycleAction::Apply),
        }
    }
}

#[derive(Debug)]
struct AdviceOptions {
    command: AdviceCommand,
    id: Option<String>,
    json: bool,
    status: Option<AdviceStatus>,
    all_status: bool,
    severity: Option<Severity>,
    rule: Option<AdviceRuleId>,
    project: Option<String>,
    limit: usize,
    note: Option<String>,
    conn: Connection,
}

fn parse_advice(args: &[String]) -> Result<AdviceOptions, String> {
    let Some(command) = args.first().and_then(|value| AdviceCommand::parse(value)) else {
        return Err(format!(
            "expected a health advice subcommand (list|ack|dismiss|apply), got {:?}",
            args.first()
        ));
    };
    let mut options = AdviceOptions {
        command,
        id: None,
        json: false,
        status: Some(AdviceStatus::Open),
        all_status: false,
        severity: None,
        rule: None,
        project: None,
        limit: 50,
        note: None,
        conn: Connection::default(),
    };
    let mut index = 1;
    if command != AdviceCommand::List {
        let Some(raw) = args.get(index).filter(|value| !value.starts_with('-')) else {
            return Err(format!("{} requires an advice id", command.as_str()));
        };
        options.id = Some(parse_advice_id(raw)?);
        index += 1;
    }
    while index < args.len() {
        let arg = args[index].as_str();
        let value = |index: &mut usize, name: &str| take_value(args, index, name);
        if options.conn.set(arg, || value(&mut index, arg))? {
            index += 1;
            continue;
        }
        match arg {
            "--json" => options.json = true,
            "--status" if command == AdviceCommand::List => {
                let raw = value(&mut index, "--status")?;
                if raw.eq_ignore_ascii_case("all") {
                    options.all_status = true;
                    options.status = None;
                } else {
                    options.all_status = false;
                    options.status = Some(
                        AdviceStatus::parse(&raw)
                            .ok_or_else(|| format!("unknown advice status {raw:?}"))?,
                    );
                }
            }
            "--severity" if command == AdviceCommand::List => {
                let raw = value(&mut index, "--severity")?;
                options.severity = Some(
                    Severity::parse(&raw)
                        .ok_or_else(|| format!("unknown advice severity {raw:?}"))?,
                );
            }
            "--rule" if command == AdviceCommand::List => {
                let raw = value(&mut index, "--rule")?;
                options.rule = Some(
                    AdviceRuleId::parse(&raw)
                        .ok_or_else(|| format!("unknown advice rule {raw:?}"))?,
                );
            }
            "--project" if command == AdviceCommand::List => {
                options.project = Some(value(&mut index, "--project")?);
            }
            "--limit" if command == AdviceCommand::List => {
                let raw = value(&mut index, "--limit")?;
                let limit = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --limit {raw:?}"))?;
                if !(1..=200).contains(&limit) {
                    return Err("--limit must be between 1 and 200".to_string());
                }
                options.limit = limit;
            }
            "--note" if command != AdviceCommand::List => {
                options.note = Some(value(&mut index, "--note")?);
            }
            "-h" | "--help" => return Err("help".to_string()),
            other => return Err(format!("unknown argument {other:?}")),
        }
        index += 1;
    }
    options.note = advice::validate_note(options.note.as_deref())?;
    Ok(options)
}

/// Accepts the 32-hex `dedupe_key`, with or without the
/// `health_advice:` record prefix. Anything else is a usage error.
fn parse_advice_id(value: &str) -> Result<String, String> {
    advice::normalize_advice_key(value)
        .map_err(|_| format!("invalid advice id {value:?} (expected the 32-hex dedupe_key)"))
}

fn advice_filter_label(options: &AdviceOptions) -> String {
    let mut parts = Vec::new();
    if options.all_status {
        parts.push("status=all".to_string());
    } else if let Some(status) = options.status {
        parts.push(format!("status={}", status.as_str()));
    }
    if let Some(severity) = options.severity {
        parts.push(format!("severity={}", severity.as_str()));
    }
    if let Some(rule) = options.rule {
        parts.push(format!("rule={}", rule.as_str()));
    }
    if let Some(project) = &options.project {
        parts.push(format!("project={project}"));
    }
    if parts.is_empty() {
        "all".to_string()
    } else {
        parts.join(" ")
    }
}

fn action_label(action: &ibis_core::health::HealthAction) -> String {
    let mut label = action
        .tool
        .clone()
        .or_else(|| action.command.clone())
        .unwrap_or_else(|| action.kind.as_str().to_string());
    if !action.args.is_empty() {
        label.push('(');
        label.push_str(
            &action
                .args
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        label.push(')');
    }
    label
}

fn render_advice_list_text(advice: &[HealthAdvice], filter: &str) -> String {
    let mut out = format!("ADVICE {} ({filter})\n", advice.len());
    for item in advice {
        out.push_str(&format!(
            "  {}  {}  {}  key={}  {}\n",
            item.rule.as_str(),
            item.severity.as_str(),
            item.status.as_str(),
            item.dedupe_key,
            item.message
        ));
        if let Some(action) = &item.action {
            out.push_str(&format!("    -> {}\n", action_label(action)));
        }
        if let Some(note) = &item.note {
            out.push_str(&format!("    note: {note}\n"));
        }
    }
    out
}

fn render_advice_action_text(
    action: AdviceCommand,
    id: &str,
    changed: bool,
    status: Option<AdviceStatus>,
    note: Option<&str>,
) -> String {
    let mut out = if changed {
        format!("{} {id}: changed", action.as_str())
    } else {
        format!("{} {id}: no change", action.as_str())
    };
    if let Some(status) = status {
        out.push_str(&format!(" status={}", status.as_str()));
    }
    if let Some(note) = note {
        out.push_str(&format!(" note={note:?}"));
    }
    out.push('\n');
    out
}

fn emit_json(value: &serde_json::Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| format!("serialize advice output: {error}"))?;
    println!("{text}");
    Ok(())
}

fn advice_list_payload(
    options: &AdviceOptions,
    advice: &[HealthAdvice],
    warnings: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "filter": {
            "status": if options.all_status { None } else { options.status.map(|status| status.as_str()) },
            "severity": options.severity.map(|severity| severity.as_str()),
            "rule": options.rule.map(|rule| rule.as_str()),
            "project": options.project,
        },
        "advice": advice,
        "count": advice.len(),
        "warnings": warnings,
    })
}

fn advice_action_payload(
    action: AdviceCommand,
    id: &str,
    changed: bool,
    status: Option<AdviceStatus>,
    note: Option<&str>,
    warnings: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "action": action.as_str(),
        "changed": changed,
        "status": status.map(|status| status.as_str()),
        "note": note,
        "warnings": warnings,
    })
}

/// Kill-switch gate shared by every advice subcommand. The CLI is a surface:
/// `health.enabled=false` and `health.advice.mode=off` hide the rows and refuse
/// lifecycle writes, exactly like the HTTP/Settings surfaces.
fn advice_gate(cfg: &Config) -> Option<String> {
    if !cfg.health.enabled {
        return Some("health.enabled=false: collector and probes are disabled".to_string());
    }
    if cfg.health.advice.resolved_mode().0 == HealthAdviceMode::Off {
        return Some("health.advice.mode=off: advice is disabled".to_string());
    }
    None
}

fn advice_usage() {
    println!(
        "usage: ibis health advice list [--status open|acknowledged|applied|dismissed|expired|all]\n\
         \x20                              [--severity info|warn|error] [--rule <id>]\n\
         \x20                              [--project <name>] [--limit <1..200>] [--json]\n\
         \x20      ibis health advice ack|dismiss|apply <dedupe-key> [--note <text>] [--json]\n\
         \n\
         exit codes: 0 ok / 1 no rows or no change / 2 usage or DB error\n\
         list defaults to status=open; --status all includes terminal rows.\n\
         apply records the manual audit only; it does not execute the action (T2.1 owns auto_safe)."
    );
}

pub fn run_health_advice(args: &[String]) -> i32 {
    if args.is_empty() {
        advice_usage();
        return 2;
    }
    if matches!(args[0].as_str(), "-h" | "--help") {
        advice_usage();
        return 0;
    }
    let options = match parse_advice(args) {
        Ok(options) => options,
        Err(message) if message == "help" => {
            advice_usage();
            return 0;
        }
        Err(message) => {
            eprintln!("{message}");
            advice_usage();
            return 2;
        }
    };
    let cfg = Config::load();
    if let Some(reason) = advice_gate(&cfg) {
        let warnings = vec![reason.clone()];
        match options.command {
            AdviceCommand::List => {
                if options.json {
                    if let Err(error) = emit_json(&advice_list_payload(&options, &[], &warnings)) {
                        eprintln!("{error}");
                        return 2;
                    }
                } else {
                    println!("ADVICE 0 ({reason})");
                }
            }
            command => {
                let id = options.id.as_deref().unwrap_or_default();
                if options.json {
                    if let Err(error) = emit_json(&advice_action_payload(
                        command,
                        id,
                        false,
                        None,
                        options.note.as_deref(),
                        &warnings,
                    )) {
                        eprintln!("{error}");
                        return 2;
                    }
                } else {
                    eprintln!("health advice {} {id}: {reason}", command.as_str());
                }
            }
        }
        return 1;
    }
    let target = options.conn.target(&cfg);
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tokio runtime: {error}");
            return 2;
        }
    };
    let db = match runtime.block_on(probe::connect(&target)) {
        Ok(db) => db,
        Err(error) => {
            eprintln!("health advice: {error}");
            return 2;
        }
    };
    match options.command {
        AdviceCommand::List => {
            let query = AdviceQuery {
                status: options.status,
                severity: options.severity,
                rule: options.rule,
                project: options
                    .project
                    .as_deref()
                    .map(|project| cfg.project_key(project)),
                include_global: true,
                limit: options.limit,
            };
            let advice =
                match runtime.block_on(ibis_search::health::list_advice(db.as_ref(), &query)) {
                    Ok(advice) => advice,
                    Err(error) => {
                        eprintln!("health advice list: {error}");
                        return 2;
                    }
                };
            if options.json {
                if let Err(error) = emit_json(&advice_list_payload(&options, &advice, &[])) {
                    eprintln!("{error}");
                    return 2;
                }
            } else {
                print!(
                    "{}",
                    render_advice_list_text(&advice, &advice_filter_label(&options))
                );
            }
            if advice.is_empty() {
                1
            } else {
                0
            }
        }
        command => {
            let id = options.id.as_deref().expect("lifecycle id");
            let existing = match runtime.block_on(ibis_search::health::get_advice(db.as_ref(), id))
            {
                Ok(existing) => existing,
                Err(error) => {
                    eprintln!("health advice {id}: {error}");
                    return 2;
                }
            };
            let Some(existing) = existing else {
                if options.json {
                    if let Err(error) = emit_json(&advice_action_payload(
                        command,
                        id,
                        false,
                        None,
                        options.note.as_deref(),
                        &[],
                    )) {
                        eprintln!("{error}");
                        return 2;
                    }
                } else {
                    eprintln!("advice not found: {id}");
                }
                return 1;
            };
            let action = command.lifecycle().expect("lifecycle action");
            let predicted = advice::next_status(existing.status, action);
            let changed = match command {
                AdviceCommand::Ack => runtime.block_on(advice::acknowledge_with_note(
                    db.as_ref(),
                    id,
                    options.note.as_deref(),
                )),
                AdviceCommand::Dismiss => runtime.block_on(advice::dismiss_with_note(
                    db.as_ref(),
                    id,
                    options.note.as_deref(),
                )),
                AdviceCommand::Apply => runtime.block_on(advice::apply_with_note(
                    db.as_ref(),
                    id,
                    advice::manual_outcome(&existing),
                    options.note.as_deref(),
                )),
                AdviceCommand::List => unreachable!(),
            };
            let changed = match changed {
                Ok(changed) => changed,
                Err(error) => {
                    eprintln!("health advice {} {id}: {error}", command.as_str());
                    return 2;
                }
            };
            let status = if changed {
                predicted
            } else {
                Some(existing.status)
            };
            if options.json {
                if let Err(error) = emit_json(&advice_action_payload(
                    command,
                    id,
                    changed,
                    status,
                    options.note.as_deref(),
                    &[],
                )) {
                    eprintln!("{error}");
                    return 2;
                }
            } else {
                print!(
                    "{}",
                    render_advice_action_text(
                        command,
                        id,
                        changed,
                        status,
                        options.note.as_deref()
                    )
                );
            }
            if changed {
                0
            } else {
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibis_core::health::{
        AdviceRuleId, AdviceStatus, HealthAction, HealthActionKind, HealthAdvice, HealthScope,
        Severity,
    };

    #[test]
    fn since_accepts_days_and_clamps() {
        assert_eq!(parse_since("14d").unwrap(), 14);
        assert_eq!(parse_since("7").unwrap(), 7);
        assert_eq!(parse_since("9999d").unwrap(), 365);
        assert!(parse_since("0d").is_err());
        assert!(parse_since("nope").is_err());
    }

    #[test]
    fn parse_rejects_unknown_section() {
        let error = parse_report(&["--section".into(), "nope".into()]).unwrap_err();
        assert!(error.contains("unknown section"));
    }

    #[test]
    fn parse_accepts_the_documented_flags() {
        let options = parse_report(&[
            "--json".into(),
            "--project".into(),
            "ibis".into(),
            "--since".into(),
            "7d".into(),
            "--out".into(),
            "report.json".into(),
        ])
        .unwrap();
        assert!(options.json);
        assert_eq!(options.project.as_deref(), Some("ibis"));
        assert_eq!(options.since_days, 7);
        assert_eq!(options.out.as_deref(), Some("report.json"));
    }

    #[test]
    fn advice_list_defaults_to_open_and_parses_filters() {
        let options = parse_advice(&[
            "list".into(),
            "--status".into(),
            "all".into(),
            "--severity".into(),
            "warn".into(),
            "--rule".into(),
            "review_backlog".into(),
            "--project".into(),
            "ibis".into(),
            "--limit".into(),
            "7".into(),
            "--json".into(),
        ])
        .unwrap();
        assert_eq!(options.command, AdviceCommand::List);
        assert!(options.all_status);
        assert_eq!(options.status, None);
        assert_eq!(options.severity, Some(Severity::Warn));
        assert_eq!(options.rule, Some(AdviceRuleId::ReviewBacklog));
        assert_eq!(options.project.as_deref(), Some("ibis"));
        assert_eq!(options.limit, 7);
        assert!(options.json);

        let defaults = parse_advice(&["list".into()]).unwrap();
        assert_eq!(defaults.status, Some(AdviceStatus::Open));
        assert_eq!(defaults.limit, 50);
    }

    #[test]
    fn advice_lifecycle_parses_id_and_note() {
        let key = "0123456789abcdef0123456789abcdef";
        let options = parse_advice(&[
            "apply".into(),
            format!("health_advice:{key}"),
            "--note".into(),
            "checked with ops".into(),
            "--json".into(),
        ])
        .unwrap();
        assert_eq!(options.command, AdviceCommand::Apply);
        assert_eq!(options.id.as_deref(), Some(key));
        assert_eq!(options.note.as_deref(), Some("checked with ops"));
        assert!(options.json);

        let ack = parse_advice(&["ack".into(), key.into()]).unwrap();
        assert_eq!(ack.id.as_deref(), Some(key));
    }

    #[test]
    fn advice_rejects_invalid_ids_and_flags() {
        assert!(parse_advice(&["ack".into()]).is_err());
        assert!(parse_advice(&["ack".into(), "not-a-key".into()]).is_err());
        assert!(parse_advice(&["list".into(), "--status".into(), "nope".into()]).is_err());
        assert!(parse_advice(&["list".into(), "--rule".into(), "nope".into()]).is_err());
        assert!(parse_advice(&["list".into(), "--severity".into(), "nope".into()]).is_err());
        assert!(parse_advice(&["list".into(), "--limit".into(), "0".into()]).is_err());
        assert!(parse_advice(&["list".into(), "--note".into(), "x".into()]).is_err());
        assert!(parse_advice(&["apply".into(), "0".repeat(32)]).is_ok());
        assert!(parse_advice(&["nope".into()]).is_err());
    }

    #[test]
    fn advice_id_accepts_prefix_and_normalizes_case() {
        let key = "ABCDEF0123456789ABCDEF0123456789";
        assert_eq!(
            parse_advice_id(&format!("health_advice:{key}")).unwrap(),
            key.to_ascii_lowercase()
        );
        assert_eq!(parse_advice_id(key).unwrap(), key.to_ascii_lowercase());
    }

    #[test]
    fn advice_text_rendering_includes_key_status_and_action() {
        let mut action = HealthAction::new(HealthActionKind::Manual);
        action.tool = Some("memory_review".to_string());
        action.args.insert("action".to_string(), "list".to_string());
        let mut advice = HealthAdvice::new(
            AdviceRuleId::ReviewBacklog,
            Severity::Warn,
            HealthScope::Global,
            None,
            "0123456789abcdef0123456789abcdef",
            "63 pending, oldest 21d",
        );
        advice.action = Some(action);
        advice.note = Some("checked".to_string());
        let text = render_advice_list_text(&[advice.clone()], "status=open");
        assert!(text.contains("ADVICE 1 (status=open)"), "{text}");
        assert!(text.contains("review_backlog  warn  open"), "{text}");
        assert!(
            text.contains("key=0123456789abcdef0123456789abcdef"),
            "{text}"
        );
        assert!(text.contains("-> memory_review(action=list)"), "{text}");
        assert!(text.contains("note: checked"), "{text}");

        let action_text = render_advice_action_text(
            AdviceCommand::Ack,
            "0123456789abcdef0123456789abcdef",
            true,
            Some(AdviceStatus::Acknowledged),
            Some("checked"),
        );
        assert!(action_text.contains("ack 0123"));
        assert!(action_text.contains("changed status=acknowledged"));
        assert!(action_text.contains("note=\"checked\""));
    }

    #[test]
    fn advice_json_payloads_are_stable() {
        let mut advice = HealthAdvice::new(
            AdviceRuleId::TaskStuck,
            Severity::Error,
            HealthScope::Global,
            None,
            "0123456789abcdef0123456789abcdef",
            "task stuck",
        );
        advice.action = Some(HealthAction::new(HealthActionKind::RequeueExpiredTasks));
        let options = AdviceOptions {
            command: AdviceCommand::List,
            id: None,
            json: true,
            status: Some(AdviceStatus::Open),
            all_status: false,
            severity: None,
            rule: None,
            project: Some("ibis".to_string()),
            limit: 50,
            note: None,
            conn: Connection::default(),
        };
        let payload = advice_list_payload(&options, &[advice], &[]);
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["filter"]["status"], "open");
        assert_eq!(payload["filter"]["project"], "ibis");
        assert_eq!(payload["advice"][0]["rule"], "task_stuck");
        let action = advice_action_payload(
            AdviceCommand::Apply,
            "0123456789abcdef0123456789abcdef",
            true,
            Some(AdviceStatus::Applied),
            Some("manual"),
            &[],
        );
        assert_eq!(action["action"], "apply");
        assert_eq!(action["changed"], true);
        assert_eq!(action["status"], "applied");
    }

    #[test]
    fn advice_gate_respects_the_kill_switches() {
        let mut cfg = Config::default();
        assert!(advice_gate(&cfg).is_none());
        cfg.health.advice.mode = "off".to_string();
        assert!(advice_gate(&cfg).unwrap().contains("mode=off"));
        let mut cfg = Config::default();
        cfg.health.enabled = false;
        assert!(advice_gate(&cfg).unwrap().contains("enabled=false"));
    }
}
