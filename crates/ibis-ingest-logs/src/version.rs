//! Deterministic `version_ref` acquisition (WQ-11 `T2.2`).
//!
//! Spec §3.5 layers, highest confidence first:
//!
//! | # | Layer | Source | Confidence |
//! |---|---|---|---|
//! | 1 | explicit | API/sink/config `version_ref` | 1.00 (exact) |
//! | 2 | build metadata | `GIT_COMMIT`, `GIT_BRANCH`, `APP_VERSION`, `IMAGE_TAG`, `BUILD_ID`, `K_REVISION` | 0.90 |
//! | 3 | log header | regex over the first [`HEADER_SCAN_LINES`] lines | 0.80 / 0.70 |
//! | 4 | naming template | `{project}/{env}/{service}@{branch}-{date}.log` | 0.60 |
//! | 5 | data + branch | opt-in, branch only until T2.3 resolves a commit | 0.30 |
//! | 6 | project baseline | today's behavior | 0.20 |
//! | 7 | AI assist | T2.5 seam (proposal, never auto-confirmed) | 0.10 |
//!
//! The function is deterministic and side-effect free: the caller supplies
//! the environment, the header lines, the naming templates and the baseline.
//! Every result carries `version_source`, `confidence`, `resolved_commit`,
//! `branch`, `env`, `host` and `warnings`; a low-confidence result never stops
//! the analysis (it is marked as a provisional baseline).
//!
//! `project_key` stays the sanitized project name until WQ-10 T2.3 replaces
//! it; this module only fills `version_ref`.

use std::sync::OnceLock;

use regex::Regex;

/// Header lines scanned for a version banner.
pub const HEADER_SCAN_LINES: usize = 20;
/// Maximum bytes read from a log for the header scan.
pub const HEADER_SCAN_BYTES: usize = 64 * 1024;
/// Maximum length of one header line considered (a pathological line cannot
/// blow up the regex work).
pub const MAX_HEADER_LINE_BYTES: usize = 4 * 1024;

/// The deterministic layers, in priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSource {
    Explicit,
    BuildMetadata,
    LogHeader,
    NamingTemplate,
    DataBranch,
    ProjectBaseline,
    AiAssist,
}

impl VersionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            VersionSource::Explicit => "explicit",
            VersionSource::BuildMetadata => "build_metadata",
            VersionSource::LogHeader => "log_header",
            VersionSource::NamingTemplate => "naming_template",
            VersionSource::DataBranch => "data_branch",
            VersionSource::ProjectBaseline => "project_baseline",
            VersionSource::AiAssist => "ai_assist",
        }
    }

    /// Confidence of a result from this layer (spec §3.5).
    pub fn confidence(self) -> f64 {
        match self {
            VersionSource::Explicit => 1.0,
            VersionSource::BuildMetadata => 0.90,
            VersionSource::LogHeader => 0.80,
            VersionSource::NamingTemplate => 0.60,
            VersionSource::DataBranch => 0.30,
            VersionSource::ProjectBaseline => 0.20,
            VersionSource::AiAssist => 0.10,
        }
    }
}

/// Everything the acquisition may read. All slices are borrowed: the module
/// performs no I/O and never mutates the input.
#[derive(Debug, Clone, Default)]
pub struct VersionInput<'a> {
    /// Layer 1: explicit `version_ref` from the API/sink/config.
    pub explicit_version: Option<&'a str>,
    /// Layer 2: `(key, value)` build metadata (already resolved from the env).
    pub build_metadata: &'a [(String, String)],
    /// Layer 3: the first log lines (already read and bounded by the caller).
    pub header_lines: &'a [String],
    /// Layer 4: `log_ingestion.naming.templates`.
    pub naming_templates: &'a [String],
    /// Layer 5: opt-in data+branch heuristic.
    pub allow_data_heuristic: bool,
    /// The project branch (config or `GIT_BRANCH`).
    pub branch: Option<&'a str>,
    /// Layer 6: the project's current baseline (provisional).
    pub project_baseline: Option<&'a str>,
    /// Layer 7: a validated AI proposal (T2.5); never auto-confirmed.
    pub ai_proposal: Option<&'a str>,
    /// The path used by the naming-template layer.
    pub path: &'a str,
}

/// One acquisition result.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionAcquisition {
    pub version_ref: Option<String>,
    pub version_source: String,
    pub confidence: f64,
    pub resolved_commit: Option<String>,
    pub branch: Option<String>,
    pub env: Option<String>,
    pub host: Option<String>,
    pub warnings: Vec<String>,
}

impl VersionAcquisition {
    /// `true` when the version came from a layer with exact/high confidence
    /// (>= 0.8); the review queue auto-confirms only these (T2.4).
    pub fn is_high_confidence(&self) -> bool {
        self.confidence >= 0.8
    }

    /// `true` when a version was acquired (a low-confidence baseline still
    /// counts as provisional, not unknown).
    pub fn has_version(&self) -> bool {
        self.version_ref
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
    }
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn is_commit_like(value: &str) -> bool {
    let value = value.trim();
    (7..=40).contains(&value.len()) && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn env_value(metadata: &[(String, String)], keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some((_, value)) = metadata
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
        {
            if let Some(value) = non_empty(Some(value.as_str())) {
                return Some(value);
            }
        }
    }
    None
}

/// Acquires the version following the spec priority. The first layer that
/// yields a version wins; layers that only yield a branch keep it for the
/// warning/provenance but do not stop the search.
pub fn acquire(input: &VersionInput<'_>) -> VersionAcquisition {
    let mut warnings = Vec::new();
    let mut branch = non_empty(input.branch);
    let mut env = None;
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|value| !value.trim().is_empty());

    // 1. Explicit wins over everything.
    if let Some(explicit) = non_empty(input.explicit_version) {
        let resolved_commit = is_commit_like(&explicit).then(|| explicit.clone());
        return VersionAcquisition {
            version_ref: Some(explicit),
            version_source: VersionSource::Explicit.as_str().to_string(),
            confidence: VersionSource::Explicit.confidence(),
            resolved_commit,
            branch,
            env,
            host,
            warnings,
        };
    }

    // 2. Build metadata.
    let build_commit = env_value(input.build_metadata, &["GIT_COMMIT", "BUILD_COMMIT"]);
    let build_branch = env_value(input.build_metadata, &["GIT_BRANCH", "BRANCH"]);
    let build_version = env_value(
        input.build_metadata,
        &["APP_VERSION", "IMAGE_TAG", "K_REVISION", "BUILD_ID"],
    );
    if build_branch.is_some() {
        branch = build_branch.clone();
    }
    if build_version.is_some() || build_commit.is_some() {
        let version_ref = build_version.clone().or_else(|| build_commit.clone());
        if build_version.is_none() {
            warnings.push("build metadata carries only a commit; using it as version_ref".into());
        }
        if build_branch.is_some() && build_version.is_none() && build_commit.is_none() {
            warnings.push("build metadata carries only a branch (mobile)".into());
        }
        return VersionAcquisition {
            version_ref,
            version_source: VersionSource::BuildMetadata.as_str().to_string(),
            confidence: VersionSource::BuildMetadata.confidence(),
            resolved_commit: build_commit,
            branch,
            env,
            host,
            warnings,
        };
    }
    if build_branch.is_some() {
        warnings.push("build metadata has a branch but no version/commit; continuing".into());
    }

    // 3. Log header/banner.
    if let Some(header) = parse_header(input.header_lines) {
        if header.branch.is_some() {
            branch = header.branch.clone();
        }
        if header.env.is_some() {
            env = header.env.clone();
        }
        let version_ref = header.version.clone().or_else(|| header.commit.clone());
        if version_ref.is_some() {
            // A commit is exact; a version tag may be mobile until T2.3
            // resolves it to a commit.
            let mut confidence = VersionSource::LogHeader.confidence();
            if header.version.is_some() && header.commit.is_none() {
                confidence = 0.70;
                warnings.push("log header version has no commit; resolution is T2.3".into());
            }
            if header.version.is_none() {
                warnings.push("log header carries only a commit; using it as version_ref".into());
            }
            return VersionAcquisition {
                version_ref,
                version_source: VersionSource::LogHeader.as_str().to_string(),
                confidence,
                resolved_commit: header.commit,
                branch,
                env,
                host,
                warnings,
            };
        }
    }

    // 4. Naming template.
    if let Some(named) = parse_naming(input.path, input.naming_templates) {
        if named.env.is_some() {
            env = named.env.clone();
        }
        if named.branch.is_some() {
            branch = named.branch.clone();
        }
        if let Some(version) = named.version.clone().or_else(|| named.branch.clone()) {
            if named.version.is_none() {
                warnings.push(
                    "naming template carries only a branch (mobile); resolved at enrichment (T2.3)"
                        .into(),
                );
            }
            return VersionAcquisition {
                version_ref: Some(version),
                version_source: VersionSource::NamingTemplate.as_str().to_string(),
                confidence: VersionSource::NamingTemplate.confidence(),
                resolved_commit: None,
                branch,
                env,
                host,
                warnings,
            };
        }
    }

    // 5. Data + branch (opt-in). The commit resolution by event time is T2.3;
    //    this layer records the branch so the enrichment has a provenance.
    if input.allow_data_heuristic {
        if let Some(branch_name) = branch.clone() {
            warnings.push(
                "data heuristic: branch only; commit-by-event-time resolution is T2.3".into(),
            );
            return VersionAcquisition {
                version_ref: Some(branch_name),
                version_source: VersionSource::DataBranch.as_str().to_string(),
                confidence: VersionSource::DataBranch.confidence(),
                resolved_commit: None,
                branch,
                env,
                host,
                warnings,
            };
        }
        warnings.push("data heuristic enabled but no branch is known".into());
    }

    // 6. Project baseline (today's behavior): provisional, never exact.
    if let Some(baseline) = non_empty(input.project_baseline) {
        warnings.push("project baseline is provisional; no version metadata found".into());
        return VersionAcquisition {
            version_ref: Some(baseline),
            version_source: VersionSource::ProjectBaseline.as_str().to_string(),
            confidence: VersionSource::ProjectBaseline.confidence(),
            resolved_commit: None,
            branch,
            env,
            host,
            warnings,
        };
    }

    // 7. AI proposal seam (T2.5): never auto-confirmed.
    if let Some(proposal) = non_empty(input.ai_proposal) {
        warnings.push("AI proposal is unvalidated; review required (T2.5)".into());
        return VersionAcquisition {
            version_ref: Some(proposal),
            version_source: VersionSource::AiAssist.as_str().to_string(),
            confidence: VersionSource::AiAssist.confidence(),
            resolved_commit: None,
            branch,
            env,
            host,
            warnings,
        };
    }

    warnings.push("no version metadata found; the project baseline stays provisional".into());
    VersionAcquisition {
        version_ref: None,
        version_source: VersionSource::ProjectBaseline.as_str().to_string(),
        confidence: 0.0,
        resolved_commit: None,
        branch,
        env,
        host,
        warnings,
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeaderFields {
    pub version: Option<String>,
    pub commit: Option<String>,
    pub branch: Option<String>,
    pub env: Option<String>,
}

/// One compiled header pattern: the regex, the "already set" predicate and
/// the field it fills.
type HeaderPattern = (Regex, fn(&HeaderFields) -> bool, &'static str);

fn header_patterns() -> &'static [HeaderPattern] {
    static PATTERNS: OnceLock<Vec<HeaderPattern>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let pattern = |raw: &str| Regex::new(raw).expect("static version regex");
        vec![
            (
                pattern(r"(?i)\b(?:app_)?version\s*[=:]\s*([A-Za-z0-9._+/-]+)"),
                |fields| fields.version.is_some(),
                "version",
            ),
            (
                pattern(r"(?i)\brelease\s*[=:]\s*([A-Za-z0-9._+/-]+)"),
                |fields| fields.version.is_some(),
                "release",
            ),
            (
                pattern(r"(?i)\bimage_tag\s*[=:]\s*([A-Za-z0-9._+/-]+)"),
                |fields| fields.version.is_some(),
                "image_tag",
            ),
            (
                pattern(r"(?i)\bbuild_id\s*[=:]\s*([A-Za-z0-9._+/-]+)"),
                |fields| fields.version.is_some(),
                "build_id",
            ),
            (
                pattern(r"(?i)\b(?:build_)?commit\s*[=:]\s*([0-9a-fA-F]{7,40})\b"),
                |fields| fields.commit.is_some(),
                "commit",
            ),
            (
                pattern(r"(?i)\bbranch\s*[=:]\s*([A-Za-z0-9._/-]+)"),
                |fields| fields.branch.is_some(),
                "branch",
            ),
            (
                pattern(r"(?i)\benv(?:ironment)?\s*[=:]\s*([A-Za-z0-9._-]+)"),
                |fields| fields.env.is_some(),
                "env",
            ),
        ]
    })
}

/// Scans the first [`HEADER_SCAN_LINES`] lines for a version banner.
pub fn parse_header(lines: &[String]) -> Option<HeaderFields> {
    let mut fields = HeaderFields::default();
    let mut found = false;
    for line in lines.iter().take(HEADER_SCAN_LINES) {
        let line = if line.len() > MAX_HEADER_LINE_BYTES {
            &line[..MAX_HEADER_LINE_BYTES]
        } else {
            line.as_str()
        };
        for (regex, present, kind) in header_patterns() {
            if present(&fields) {
                continue;
            }
            let Some(captures) = regex.captures(line) else {
                continue;
            };
            let Some(value) = captures.get(1).map(|m| m.as_str().trim()) else {
                continue;
            };
            if value.is_empty() {
                continue;
            }
            match *kind {
                "version" | "release" | "image_tag" | "build_id" => {
                    fields.version = Some(value.to_string());
                }
                "commit" => fields.commit = Some(value.to_string()),
                "branch" => fields.branch = Some(value.to_string()),
                "env" => fields.env = Some(value.to_string()),
                _ => {}
            }
            found = true;
        }
    }
    found.then_some(fields)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NamedFields {
    pub version: Option<String>,
    pub branch: Option<String>,
    pub env: Option<String>,
}

/// Matches the path against the configured naming templates. The template
/// placeholders are `{project}`, `{env}`, `{service}`, `{branch}`, `{date}`
/// and `{version}`; unknown placeholders skip that template.
pub fn parse_naming(path: &str, templates: &[String]) -> Option<NamedFields> {
    let normalized = path.trim().replace('\\', "/");
    for template in templates {
        let template = template.trim();
        if template.is_empty() {
            continue;
        }
        let Some(regex) = template_regex(template) else {
            continue;
        };
        let Some(captures) = regex.captures(&normalized) else {
            continue;
        };
        let value = |name: &str| {
            captures
                .name(name)
                .map(|m| m.as_str().trim())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let fields = NamedFields {
            version: value("version"),
            branch: value("branch"),
            env: value("env"),
        };
        if fields.version.is_some() || fields.branch.is_some() || fields.env.is_some() {
            return Some(fields);
        }
    }
    None
}

fn template_regex(template: &str) -> Option<Regex> {
    let mut pattern = String::from("^");
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        pattern.push_str(&regex::escape(&rest[..start]));
        let end = rest[start..].find('}')? + start;
        let name = &rest[start + 1..end];
        let group = match name {
            "project" => r"(?P<project>[^/\\]+)",
            "env" => r"(?P<env>[A-Za-z0-9._-]+)",
            "service" => r"(?P<service>[^/\\@]+)",
            "branch" => r"(?P<branch>[A-Za-z0-9._/-]+)",
            "date" => r"(?P<date>\d{4}-?\d{2}-?\d{2})",
            "version" => r"(?P<version>[A-Za-z0-9._+-]+)",
            _ => return None,
        };
        pattern.push_str(group);
        rest = &rest[end + 1..];
    }
    pattern.push_str(&regex::escape(rest));
    pattern.push('$');
    Regex::new(&pattern).ok()
}

/// Reads up to `max_lines` header lines from `path`, capped at
/// [`HEADER_SCAN_BYTES`] and [`MAX_HEADER_LINE_BYTES`] per line. A missing or
/// unreadable file yields an empty list: the acquisition then falls back to
/// the lower layers instead of failing the analysis.
///
/// The read is byte-bounded **before** splitting, so a single pathological
/// line cannot pull an unbounded file into memory.
pub async fn read_header_lines(path: &str, max_lines: usize) -> Vec<String> {
    use tokio::io::AsyncReadExt as _;

    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return Vec::new();
    };
    let mut buffer = Vec::with_capacity(HEADER_SCAN_BYTES.min(8 * 1024));
    let mut chunk = [0u8; 8 * 1024];
    while buffer.len() < HEADER_SCAN_BYTES {
        let read = match file.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };
        let remaining = HEADER_SCAN_BYTES - buffer.len();
        buffer.extend_from_slice(&chunk[..read.min(remaining)]);
        if read >= remaining {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    text.lines()
        .take(max_lines.max(1))
        .map(|line| {
            let line = line.trim_end_matches(['\n', '\r']);
            if line.len() <= MAX_HEADER_LINE_BYTES {
                line.to_string()
            } else {
                let end = line
                    .char_indices()
                    .map(|(index, _)| index)
                    .take_while(|index| *index <= MAX_HEADER_LINE_BYTES)
                    .last()
                    .unwrap_or(0);
                line[..end].to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    fn input<'a>(metadata: &'a [(String, String)], header: &'a [String]) -> VersionInput<'a> {
        VersionInput {
            build_metadata: metadata,
            header_lines: header,
            path: "logs/monorepo/api/orders.log",
            ..Default::default()
        }
    }

    #[test]
    fn explicit_wins_with_exact_confidence() {
        let metadata = metadata(&[("APP_VERSION", "9.9.9")]);
        let result = acquire(&VersionInput {
            explicit_version: Some("  v1.2.3 "),
            ..input(&metadata, &[])
        });
        assert_eq!(result.version_ref.as_deref(), Some("v1.2.3"));
        assert_eq!(result.version_source, "explicit");
        assert_eq!(result.confidence, 1.0);
        assert!(result.is_high_confidence());
    }

    #[test]
    fn build_metadata_precedes_the_header() {
        let metadata = metadata(&[
            ("GIT_COMMIT", "4c1d9ab"),
            ("GIT_BRANCH", "release/1.4"),
            ("APP_VERSION", "1.4.2"),
        ]);
        let header = vec!["Starting version=0.0.1 commit=deadbee".to_string()];
        let result = acquire(&input(&metadata, &header));
        assert_eq!(result.version_ref.as_deref(), Some("1.4.2"));
        assert_eq!(result.version_source, "build_metadata");
        assert_eq!(result.resolved_commit.as_deref(), Some("4c1d9ab"));
        assert_eq!(result.branch.as_deref(), Some("release/1.4"));
        assert_eq!(result.confidence, 0.90);
    }

    #[test]
    fn header_banner_is_parsed_from_the_fixtures() {
        let header = vec![
            "2026-11-16T09:00:00.000Z INFO orders-api Starting orders-api version=1.4.2 \
             commit=4c1d9ab branch=release/1.4 env=prod"
                .to_string(),
            "2026-11-16T09:00:00.001Z INFO orders-api Build metadata version=1.4.2 \
             commit=4c1d9ab build_id=20261116.1 image_tag=orders-api:1.4.2"
                .to_string(),
        ];
        let result = acquire(&input(&[], &header));
        assert_eq!(result.version_ref.as_deref(), Some("1.4.2"));
        assert_eq!(result.version_source, "log_header");
        assert_eq!(result.resolved_commit.as_deref(), Some("4c1d9ab"));
        assert_eq!(result.branch.as_deref(), Some("release/1.4"));
        assert_eq!(result.env.as_deref(), Some("prod"));
        assert_eq!(result.confidence, 0.80);
    }

    #[test]
    fn header_without_commit_is_medium_confidence() {
        let header = vec!["Starting build version=2.0.0".to_string()];
        let result = acquire(&input(&[], &header));
        assert_eq!(result.version_ref.as_deref(), Some("2.0.0"));
        assert_eq!(result.confidence, 0.70);
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.contains("no commit")));
    }

    #[test]
    fn legacy_header_without_metadata_falls_back_to_the_baseline() {
        let header = vec![
            "2026-11-14T08:00:01.112Z INFO legacy-orders Application starting \
             (legacy build, version metadata not emitted)"
                .to_string(),
        ];
        let result = acquire(&VersionInput {
            project_baseline: Some("baseline-2026-11-01"),
            ..input(&[], &header)
        });
        assert_eq!(result.version_ref.as_deref(), Some("baseline-2026-11-01"));
        assert_eq!(result.version_source, "project_baseline");
        assert_eq!(result.confidence, 0.20);
        assert!(!result.is_high_confidence());

        let none = acquire(&input(&[], &header));
        assert_eq!(none.version_ref, None);
        assert_eq!(none.confidence, 0.0);
        assert!(none
            .warnings
            .iter()
            .any(|w| w.contains("no version metadata")));
    }

    #[test]
    fn naming_template_can_supply_a_version_or_branch() {
        let templates = vec!["{project}/{env}/{service}@{branch}-{date}.log".to_string()];
        let named = acquire(&VersionInput {
            naming_templates: &templates,
            path: "acme/prod/orders@release/1.4-2026-11-17.log",
            ..Default::default()
        });
        assert_eq!(named.version_ref.as_deref(), Some("release/1.4"));
        assert_eq!(named.version_source, "naming_template");
        assert_eq!(named.env.as_deref(), Some("prod"));
        assert_eq!(named.confidence, 0.60);

        let versioned = vec!["{project}/{service}-{version}.log".to_string()];
        let named = acquire(&VersionInput {
            naming_templates: &versioned,
            path: "acme/orders-1.5.0.log",
            ..Default::default()
        });
        assert_eq!(named.version_ref.as_deref(), Some("1.5.0"));
        assert_eq!(named.version_source, "naming_template");
    }

    #[test]
    fn data_heuristic_is_opt_in_and_low_confidence() {
        let off = acquire(&VersionInput {
            branch: Some("release/1.4"),
            ..Default::default()
        });
        assert_eq!(off.version_ref, None);

        let on = acquire(&VersionInput {
            branch: Some("release/1.4"),
            allow_data_heuristic: true,
            ..Default::default()
        });
        assert_eq!(on.version_ref.as_deref(), Some("release/1.4"));
        assert_eq!(on.version_source, "data_branch");
        assert_eq!(on.confidence, 0.30);
        assert!(on.warnings.iter().any(|w| w.contains("T2.3")));
    }

    #[test]
    fn explicit_commit_is_resolved_but_a_tag_is_not() {
        let commit = acquire(&VersionInput {
            explicit_version: Some("4c1d9ab"),
            ..Default::default()
        });
        assert_eq!(commit.resolved_commit.as_deref(), Some("4c1d9ab"));

        let tag = acquire(&VersionInput {
            explicit_version: Some("v1.4.2"),
            ..Default::default()
        });
        assert_eq!(tag.resolved_commit, None);
        assert_eq!(tag.version_ref.as_deref(), Some("v1.4.2"));
    }

    #[test]
    fn ai_proposal_is_the_last_resort_and_never_exact() {
        let result = acquire(&VersionInput {
            ai_proposal: Some("1.6.0"),
            ..Default::default()
        });
        assert_eq!(result.version_ref.as_deref(), Some("1.6.0"));
        assert_eq!(result.version_source, "ai_assist");
        assert_eq!(result.confidence, 0.10);
        assert!(!result.is_high_confidence());
    }

    #[test]
    fn header_scan_is_bounded() {
        let mut lines: Vec<String> = (0..HEADER_SCAN_LINES)
            .map(|index| format!("line {index}"))
            .collect();
        lines.push("Starting version=9.9.9".to_string());
        let result = acquire(&input(&[], &lines));
        assert_eq!(
            result.version_ref, None,
            "the banner is beyond the scan window"
        );

        let huge = format!(
            "Starting version=1.0.0 {}",
            "x".repeat(MAX_HEADER_LINE_BYTES * 2)
        );
        let result = acquire(&input(&[], &[huge]));
        assert_eq!(result.version_ref.as_deref(), Some("1.0.0"));
    }
}
