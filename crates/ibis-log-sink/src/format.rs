//! Line formatting shared by the tracing Layer, the `log` adapter and the
//! synthetic version header.

use std::fmt;

use chrono::SecondsFormat;
use tracing::field::{Field, Visit};

/// RFC3339 UTC timestamp with milliseconds.
pub fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// One tracing event as a single NDJSON-safe line.
pub fn format_tracing_event(event: &tracing::Event<'_>) -> String {
    let mut visitor = FieldVisitor::default();
    event.record(&mut visitor);
    let metadata = event.metadata();
    let mut line = format!("{} {} {}", timestamp(), metadata.level(), metadata.target());
    if !visitor.message.is_empty() {
        line.push(' ');
        line.push_str(&visitor.message);
    }
    for (key, value) in visitor.fields {
        line.push(' ');
        line.push_str(&key);
        line.push('=');
        line.push_str(&value);
    }
    line
}

/// One `log` record as a single NDJSON-safe line.
pub fn format_log_record(record: &log::Record<'_>) -> String {
    format!(
        "{} {} {} {}",
        timestamp(),
        record.level(),
        record.target(),
        record.args()
    )
}

/// The synthetic header line the analyzer's layer 3 reads. `version` falls
/// back to the commit when no explicit/build version exists.
pub fn version_header(
    version: Option<&str>,
    commit: Option<&str>,
    branch: Option<&str>,
    env: Option<&str>,
) -> Option<String> {
    let version = clean(version).or_else(|| clean(commit));
    let commit = clean(commit);
    let branch = clean(branch);
    let env = clean(env);
    if version.is_none() && commit.is_none() && branch.is_none() && env.is_none() {
        return None;
    }
    let mut fields = Vec::new();
    if let Some(value) = version {
        fields.push(format!("version={value}"));
    }
    if let Some(value) = commit {
        fields.push(format!("commit={value}"));
    }
    if let Some(value) = branch {
        fields.push(format!("branch={value}"));
    }
    if let Some(value) = env {
        fields.push(format!("env={value}"));
    }
    Some(format!(
        "{} INFO ibis-log-sink {}",
        timestamp(),
        fields.join(" ")
    ))
}

/// Resolves the version header from an explicit value plus the conventional
/// build-environment variables. Returns `None` when nothing is known.
pub fn resolve_version_header(explicit: Option<&str>) -> Option<String> {
    let version = clean(explicit).map(str::to_string).or_else(|| {
        env_first(&[
            "APP_VERSION",
            "IMAGE_TAG",
            "BUILD_ID",
            "K_REVISION",
            "GIT_COMMIT",
        ])
    });
    let commit = env_first(&["GIT_COMMIT", "BUILD_COMMIT"]);
    let branch = env_first(&["GIT_BRANCH"]);
    let env = env_first(&["APP_ENV", "ENVIRONMENT", "K_SERVICE"]);
    version_header(
        version.as_deref(),
        commit.as_deref(),
        branch.as_deref(),
        env.as_deref(),
    )
}

fn clean(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

#[derive(Default)]
struct FieldVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_header_includes_only_known_fields() {
        let header = version_header(Some("1.2.3"), Some("abc"), None, Some("prod")).unwrap();
        assert!(header.contains("version=1.2.3"));
        assert!(header.contains("commit=abc"));
        assert!(header.contains("env=prod"));
        assert!(!header.contains("branch="));
        assert!(header.contains("INFO ibis-log-sink"));
    }

    #[test]
    fn version_header_falls_back_to_commit() {
        let header = version_header(None, Some("abc"), None, None).unwrap();
        assert!(header.contains("version=abc"));
        assert!(header.contains("commit=abc"));
    }

    #[test]
    fn version_header_is_none_without_evidence() {
        assert!(version_header(None, None, None, None).is_none());
        assert!(version_header(Some("  "), None, None, None).is_none());
    }
}
