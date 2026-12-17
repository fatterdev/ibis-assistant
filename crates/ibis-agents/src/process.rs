//! Process lifecycle helpers: binary lookup, version probes, bounded command
//! execution. Kept small so the adapters stay thin.
//!
//! Child processes inherit the real environment on purpose: vendor credential
//! stores live in the user profile, and an isolated HOME would break auth.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::{AgentError, AgentVendor, Detection};

/// `--version` probes are bounded; a hung CLI must never hang the settings API.
pub(crate) const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// Captured output of a short-lived child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Resolve a configured binary name or path.
pub(crate) fn find_binary(name: &str) -> Result<PathBuf, AgentError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AgentError::NotFound(
            "binary name is empty; set `binary` in the backend settings".to_string(),
        ));
    }
    lookup_binary(name).ok_or_else(|| {
        AgentError::NotFound(format!(
            "binary `{name}` not found; install the vendor CLI or set a valid binary path"
        ))
    })
}

/// Path-or-PATH lookup without the error message.
fn lookup_binary(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() || name.contains('/') || name.contains('\\') {
        return path.is_file().then(|| path.to_path_buf());
    }
    which::which(name).ok()
}

/// Antigravity ships no CLI of its own: the runtime is the `localharness`
/// binary extracted from the `google-antigravity` wheel, and its location can
/// be pinned with `ANTIGRAVITY_HARNESS_PATH`.
///
/// The default configured name is `localharness`. Legacy configs may still
/// say `antigravity`, which on some machines is the Electron IDE, not the
/// agent runtime; that name is therefore ignored and only an explicit custom
/// binary is honored.
fn find_antigravity(configured: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ANTIGRAVITY_HARNESS_PATH") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(path) = which::which("localharness") {
        return Some(path);
    }
    let configured = configured.trim();
    if !configured.is_empty() && configured != "antigravity" && configured != "localharness" {
        return lookup_binary(configured);
    }
    None
}

/// Resolve the runtime binary for a vendor (antigravity is special-cased).
pub(crate) fn resolve_binary(vendor: AgentVendor, name: &str) -> Result<PathBuf, AgentError> {
    if vendor == AgentVendor::Antigravity {
        return find_antigravity(name).ok_or_else(|| {
            AgentError::NotFound(
                "antigravity harness not found; install the `google-antigravity` wheel (PyPI) \
                 or set ANTIGRAVITY_HARNESS_PATH to the extracted `localharness` binary"
                    .to_string(),
            )
        });
    }
    find_binary(name)
}

/// Run `--version` and build a [`Detection`]. Never panics, never installs.
pub(crate) async fn detect_vendor(vendor: AgentVendor, binary: &str) -> Detection {
    let expected = vendor.tested_version().to_string();
    tracing::debug!(vendor = vendor.key(), binary, "probing agent binary");

    if vendor == AgentVendor::Antigravity {
        return match find_antigravity(binary) {
            Some(path) => Detection {
                found: true,
                path: path.display().to_string(),
                version: expected.clone(),
                expected_version: expected,
                drift: false,
                detail: "localharness exposes no runtime version; the tested pin is the \
                         google-antigravity wheel version"
                    .to_string(),
            },
            None => Detection {
                found: false,
                path: String::new(),
                version: String::new(),
                expected_version: expected,
                drift: false,
                detail: match which::which("antigravity") {
                    Ok(path) => format!(
                        "found the Antigravity IDE at {} but not the `localharness` runtime; \
                         install the `google-antigravity` wheel (PyPI) or set \
                         ANTIGRAVITY_HARNESS_PATH",
                        path.display()
                    ),
                    Err(_) => "antigravity harness not found; install the `google-antigravity` \
                               wheel (PyPI) or set ANTIGRAVITY_HARNESS_PATH"
                        .to_string(),
                },
            },
        };
    }

    let path = match find_binary(binary) {
        Ok(path) => path,
        Err(error) => {
            return Detection {
                found: false,
                expected_version: expected,
                detail: error.to_string(),
                ..Detection::default()
            };
        }
    };

    let (version, detail) = probe_version(&path).await;
    let drift = !version.is_empty() && !version_matches(&version, &expected);
    Detection {
        found: true,
        path: path.display().to_string(),
        version,
        expected_version: expected,
        drift,
        detail,
    }
}

/// Probe `<binary> --version` with a hard timeout.
async fn probe_version(path: &Path) -> (String, String) {
    match run_capture(path, &["--version"], VERSION_TIMEOUT).await {
        Ok(output) => {
            let raw = if output.stdout.trim().is_empty() {
                output.stderr.trim()
            } else {
                output.stdout.trim()
            };
            let version = parse_version(raw).unwrap_or_default();
            let detail = if output.success {
                format!("`--version` reported `{}`", truncate(raw, 200))
            } else {
                format!(
                    "`--version` exited with {:?}: `{}`",
                    output.code,
                    truncate(raw, 200)
                )
            };
            (version, detail)
        }
        Err(error) => (String::new(), error.to_string()),
    }
}

/// Run a short-lived command with a timeout. `kill_on_drop` guarantees the
/// child is terminated when the timeout drops the future.
pub(crate) async fn run_capture(
    program: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<CommandOutput, AgentError> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_no_window(&mut cmd);

    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(output)) => Ok(CommandOutput {
            success: output.status.success(),
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
        Ok(Err(error)) => Err(AgentError::Io(format!(
            "failed to run `{}`: {error}",
            program.display()
        ))),
        Err(_) => Err(AgentError::Timeout(format!(
            "`{} {}` did not finish within {timeout:?}",
            program.display(),
            args.join(" ")
        ))),
    }
}

/// Extract the first dotted numeric version from arbitrary CLI output.
///
/// Handles `2.1.322 (Claude Code)`, `codex-cli 0.167.1`, `v1.19.5`,
/// `Muse Code 1.4.15 (1.4.15-R8339.1)`, and similar shapes.
pub(crate) fn parse_version(raw: &str) -> Option<String> {
    for token in raw.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        let token = token.trim_matches('.');
        if token.is_empty() {
            continue;
        }
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() >= 2
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        {
            return Some(token.to_string());
        }
    }
    None
}

/// Drift comparison: exact equality, or a semver prefix match with at least
/// two components (so a CLI reporting `2.1` does not look like drift against
/// `2.1.322`). Anything else is drift.
pub(crate) fn version_matches(parsed: &str, expected: &str) -> bool {
    fn components(version: &str) -> Vec<u64> {
        version
            .split('.')
            .filter_map(|part| part.parse::<u64>().ok())
            .collect()
    }
    let parsed = components(parsed);
    let expected = components(expected);
    if parsed.is_empty() || expected.is_empty() {
        return false;
    }
    let shared = parsed.iter().zip(expected.iter()).all(|(a, b)| a == b);
    if !shared {
        return false;
    }
    if parsed.len() == expected.len() {
        return true;
    }
    // Prefix match is only trusted with at least two components; `2` alone
    // against `2.1.322` would hide real drift.
    parsed.len().min(expected.len()) >= 2
}

pub(crate) fn truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[cfg(windows)]
pub(crate) fn configure_no_window(cmd: &mut tokio::process::Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.as_std_mut().creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(crate) fn configure_no_window(_cmd: &mut tokio::process::Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_version_shapes() {
        assert_eq!(
            parse_version("2.1.322 (Claude Code)").as_deref(),
            Some("2.1.322")
        );
        assert_eq!(
            parse_version("codex-cli 0.167.1").as_deref(),
            Some("0.167.1")
        );
        assert_eq!(parse_version("1.19.5").as_deref(), Some("1.19.5"));
        assert_eq!(
            parse_version("Muse Code 1.4.15 (1.4.15-R8339.1)").as_deref(),
            Some("1.4.15")
        );
        assert_eq!(parse_version("pi v1.5.2").as_deref(), Some("1.5.2"));
        assert_eq!(parse_version("no version here"), None);
        assert_eq!(parse_version("released 2026-11-10"), None);
    }

    #[test]
    fn drift_allows_prefix_but_not_patch_change() {
        assert!(version_matches("2.1.322", "2.1.322"));
        assert!(version_matches("2.1", "2.1.322"));
        assert!(version_matches("0.167", "0.167.1"));
        assert!(!version_matches("2.1.323", "2.1.322"));
        assert!(!version_matches("2.2", "2.1.322"));
        assert!(!version_matches("", "2.1.322"));
    }

    #[test]
    fn missing_binary_is_an_honest_error() {
        let error = find_binary("ibis-definitely-not-a-real-agent-binary-xyz")
            .expect_err("missing binary must be an error");
        assert!(matches!(error, AgentError::NotFound(_)));
    }

    #[tokio::test]
    async fn version_probe_of_missing_binary_is_not_found() {
        let detection = detect_vendor(
            AgentVendor::Claude,
            "ibis-definitely-not-a-real-agent-binary-xyz",
        )
        .await;
        assert!(!detection.found);
        assert!(detection.version.is_empty());
        assert!(!detection.drift);
        assert!(detection.detail.contains("not found"));
    }

    #[tokio::test]
    async fn run_capture_times_out_and_kills_the_child() {
        #[cfg(windows)]
        let (program, args) = ("cmd", ["/C", "ping -n 6 127.0.0.1 >nul"]);
        #[cfg(unix)]
        let (program, args) = ("sh", ["-c", "sleep 5"]);

        let error = run_capture(Path::new(program), &args, Duration::from_millis(100))
            .await
            .expect_err("long-running command must time out");
        assert!(matches!(error, AgentError::Timeout(_)));
    }
}
