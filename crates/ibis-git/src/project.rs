//! Semantic project identity (WQ-10 `T2.3`).
//!
//! A project has a display `name` and a stable semantic `key`. The key is
//! derived, highest confidence first, from:
//!
//! 1. an explicit `projects[].key`;
//! 2. the configured `projects[].url`;
//! 3. the repository's `origin` remote URL;
//! 4. the folder name (legacy fallback, with a warning).
//!
//! Remote URLs are normalized to `host/org/repo`: credentials, the scheme, a
//! leading `git@`/`user@`, a trailing `.git` and a trailing slash are dropped,
//! the host is lowercased and the path keeps its case. Two clones of the same
//! repository therefore share one key, while two same-named repositories with
//! different remotes do not.
//!
//! This module is pure apart from [`read_origin_url`], which shells out to the
//! local git CLI for the boot preflight. The identity helper that turns a key
//! into a record id lives in [`ibis_db::ids`], so every lane (search, ingest,
//! logs) uses the same mapping.

use std::path::Path;
use std::process::Stdio;

use sha2::{Digest, Sha256};

/// Where a resolved key came from (spec §3.5 priority).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectKeySource {
    /// `projects[].key` (explicit override).
    Explicit,
    /// `projects[].url`.
    Url,
    /// `git remote get-url origin`.
    Remote,
    /// Folder name fallback (legacy behavior, warning).
    Folder,
}

impl ProjectKeySource {
    /// Stable lowercase name used in logs and evidence.
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectKeySource::Explicit => "explicit",
            ProjectKeySource::Url => "url",
            ProjectKeySource::Remote => "remote",
            ProjectKeySource::Folder => "folder",
        }
    }

    /// True when the key identifies the repository semantically (the
    /// record-id helper adds the `_<hash8>` suffix for these keys).
    pub fn is_semantic(self) -> bool {
        !matches!(self, ProjectKeySource::Folder)
    }
}

/// One resolved project identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectKey {
    /// The semantic key (`host/org/repo`, an explicit key, or the legacy
    /// folder/name fallback).
    pub key: String,
    pub source: ProjectKeySource,
    /// Set when the resolver had to degrade (missing URL/remote, empty key).
    pub warning: Option<String>,
}

impl ProjectKey {
    /// True when the key is semantic (URL/remote/explicit), i.e. two clones of
    /// the same repository share it.
    pub fn is_semantic(&self) -> bool {
        self.source.is_semantic()
    }
}

/// Normalizes a git remote URL to `host/org/repo`.
///
/// Accepted shapes: `https://host/org/repo.git`, `http://user:pass@host/org/repo`,
/// `ssh://git@host:2222/org/repo.git`, `git://host/org/repo`, `git@host:org/repo.git`
/// and the scp-like `host:org/repo`. Local paths and URLs without a host are
/// rejected (`None`) so the caller can fall back.
pub fn normalize_remote_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // Reject local paths early: they have no host and must not become keys.
    if raw.starts_with('/') || raw.starts_with('.') || raw.starts_with('~') {
        return None;
    }
    if raw.len() >= 3 && raw.as_bytes()[1] == b':' && raw.as_bytes()[2] == b'\\' {
        return None; // Windows drive path
    }

    // Split the scp-like form `[user@]host:path` before scheme handling: it
    // has no `://` but the colon is the host/path separator.
    let (host, path) = if let Some((scheme, rest)) = raw.split_once("://") {
        let scheme = scheme.trim().to_lowercase();
        if !matches!(
            scheme.as_str(),
            "http" | "https" | "ssh" | "git" | "git+ssh" | "ssh+git"
        ) {
            return None;
        }
        let rest = strip_credentials(rest);
        // `ssh://host:2222/org/repo` — drop the port, keep the path.
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority);
        let host = host.split_once(':').map(|(h, _)| h).unwrap_or(host);
        (host, path)
    } else {
        let rest = strip_credentials(raw);
        let (authority, path) = rest.split_once(':')?;
        let host = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority);
        (host, path)
    };

    let host = host.trim().to_lowercase();
    if host.is_empty() || !host.contains('.') && host != "localhost" {
        return None;
    }

    let path = path
        .trim()
        .trim_start_matches('/')
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/');
    if path.is_empty() {
        return None;
    }
    // A repository path needs at least a namespace and a name. Keep the path
    // case (spec §3.5: host lowercase, path case preserved).
    if !path.contains('/') {
        return None;
    }
    Some(format!("{host}/{path}"))
}

/// Drops `user:pass@` / `user@` from an authority/path string.
fn strip_credentials(value: &str) -> &str {
    // Only the part before the first `/` can carry credentials in a URL; in
    // the scp-like form the whole prefix is `[user@]host`.
    match value.split_once('/') {
        Some((authority, _rest)) => match authority.rsplit_once('@') {
            Some((_, host)) => {
                // `host` is the suffix of `authority`; the authority starts at
                // the beginning of `value`.
                let offset = authority.len() - host.len();
                &value[offset..]
            }
            None => value,
        },
        None => value.rsplit_once('@').map(|(_, h)| h).unwrap_or(value),
    }
}

/// Basename of a local path (`C:\work\repo` → `repo`, `repo/` → `repo`).
fn folder_name(folder: &str) -> String {
    let trimmed = folder.trim().trim_end_matches(['/', '\\']);
    Path::new(trimmed)
        .file_name()
        .map(|name| name.to_string_lossy().trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_default()
}

/// Resolves the key with the spec §3.5 priority.
///
/// `explicit` wins even when it equals the display name; `url` and `remote`
/// are normalized; the folder fallback keeps the legacy name identity and
/// records a warning so the boot can surface it.
pub fn resolve_project_key(
    name: &str,
    explicit: &str,
    url: &str,
    remote_url: &str,
    folder: &str,
) -> ProjectKey {
    let explicit = explicit.trim();
    if !explicit.is_empty() {
        return ProjectKey {
            key: explicit.to_string(),
            source: ProjectKeySource::Explicit,
            warning: None,
        };
    }
    for (value, source) in [
        (url, ProjectKeySource::Url),
        (remote_url, ProjectKeySource::Remote),
    ] {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if let Some(key) = normalize_remote_url(value) {
            return ProjectKey {
                key,
                source,
                warning: None,
            };
        }
        return ProjectKey {
            key: fallback_key(name, folder),
            source: ProjectKeySource::Folder,
            warning: Some(format!(
                "project `{name}`: {} {value:?} is not a normalizable git remote; \
                 using the folder name as the key",
                source.as_str()
            )),
        };
    }
    ProjectKey {
        key: fallback_key(name, folder),
        source: ProjectKeySource::Folder,
        warning: Some(format!(
            "project `{name}`: no key/url/remote configured; using the folder name as the key \
             (legacy identity)"
        )),
    }
}

/// The legacy fallback: display name, then folder basename.
fn fallback_key(name: &str, folder: &str) -> String {
    let name = name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    folder_name(folder)
}

/// Reads `git remote get-url origin` synchronously for the boot preflight.
///
/// Best effort: a missing git, a non-repository path or a command failure is
/// `None` (the caller falls back). This is the only process call in this
/// module; the runtime's async [`ibis_git::GitRunner`] is not used because the
/// preflight runs before the tokio runtime exists.
pub fn read_origin_url(folder: &str) -> Option<String> {
    let folder = folder.trim();
    if folder.is_empty() || !Path::new(folder).exists() {
        return None;
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(["remote", "get-url", "origin"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!url.is_empty()).then_some(url)
}

/// WQ-13 B5: one tracked file's real content hash (SHA-256, the same value
/// code ingest stores in `source_file.hash`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFileEvidence {
    pub path: String,
    pub sha256: String,
}

/// WQ-13 B5: the real git evidence of one working tree.
///
/// The collector is deliberately bounded: a sighting is rare, but a monorepo
/// must not turn an unmatched remote into an unbounded scan. Absence of git
/// (or a git failure) is an observation (`error`), never a verdict.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitEvidence {
    /// `git rev-list --all` OIDs (bounded by `max_files`).
    pub oids: Vec<String>,
    /// Tracked files with their content SHA-256.
    pub files: Vec<GitFileEvidence>,
    /// Top-level directories (`"."` for root files), sorted.
    pub top_dirs: Vec<String>,
    /// Lowercased file extensions, sorted and deduplicated.
    pub extensions: Vec<String>,
    /// Why git evidence is unavailable; `None` when the tree was read.
    pub error: Option<String>,
}

impl GitEvidence {
    /// The content hashes of the tracked files, sorted.
    pub fn hashes(&self) -> Vec<String> {
        let mut hashes: Vec<String> = self.files.iter().map(|file| file.sha256.clone()).collect();
        hashes.sort();
        hashes.dedup();
        hashes
    }

    /// A stable digest of the sorted content hashes (the tree fingerprint).
    pub fn fingerprint(&self) -> String {
        let mut digest = Sha256::new();
        for hash in self.hashes() {
            digest.update(hash.as_bytes());
            digest.update(b"\n");
        }
        hex(&digest.finalize())
    }
}

/// Collects the real git evidence for `folder` (bounded).
///
/// `git rev-list --all` supplies the ancestry OIDs; `git ls-files -z`
/// supplies the tracked paths, which are read from disk and hashed with
/// SHA-256 (the same value `ibis-ingest-code` stores in `source_file.hash`).
/// Files larger than `max_file_bytes` are skipped; at most `max_files` files
/// and OIDs are kept.
pub async fn collect_git_evidence(
    folder: &str,
    max_files: usize,
    max_file_bytes: u64,
) -> GitEvidence {
    let folder = folder.trim();
    if folder.is_empty() {
        return GitEvidence {
            error: Some("empty folder".to_string()),
            ..Default::default()
        };
    }
    let runner = crate::runner::GitRunner::anonymous();
    let oids = match runner.run(folder, &["rev-list", "--all"]).await {
        Ok(out) => String::from_utf8_lossy(&out)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(max_files)
            .map(str::to_string)
            .collect(),
        Err(error) => {
            return GitEvidence {
                error: Some(format!("git rev-list: {error}")),
                ..Default::default()
            }
        }
    };
    let paths = match runner.run(folder, &["ls-files", "-z"]).await {
        Ok(out) => String::from_utf8_lossy(&out)
            .split('\0')
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .take(max_files)
            .map(str::to_string)
            .collect::<Vec<_>>(),
        Err(error) => {
            return GitEvidence {
                oids,
                error: Some(format!("git ls-files: {error}")),
                ..Default::default()
            }
        }
    };

    let root = Path::new(folder);
    let mut files = Vec::with_capacity(paths.len());
    for path in &paths {
        let full = root.join(path);
        let Ok(metadata) = std::fs::metadata(&full) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > max_file_bytes {
            continue;
        }
        let Ok(content) = std::fs::read(&full) else {
            continue;
        };
        let mut digest = Sha256::new();
        digest.update(&content);
        files.push(GitFileEvidence {
            path: path.clone(),
            sha256: hex(&digest.finalize()),
        });
    }
    let (top_dirs, extensions) = layout_from_paths(&paths);
    GitEvidence {
        oids,
        files,
        top_dirs,
        extensions,
        error: None,
    }
}

/// WQ-13 B5: the module layout of a set of repo-relative paths.
///
/// Returns the sorted top-level directories (`"."` for root files) and the
/// sorted, deduplicated lowercased extensions. Both the local `git ls-files`
/// set and the stored `source_file.path` set go through this function, so the
/// comparison is apples-to-apples.
pub fn layout_from_paths(paths: &[String]) -> (Vec<String>, Vec<String>) {
    let mut top_dirs = Vec::new();
    let mut extensions = Vec::new();
    for path in paths {
        let top = path
            .split(['/', '\\'])
            .next()
            .filter(|component| *component != path.as_str())
            .unwrap_or(".");
        top_dirs.push(top.to_string());
        if let Some(ext) = Path::new(path).extension() {
            let ext = ext.to_string_lossy().trim().to_lowercase();
            if !ext.is_empty() {
                extensions.push(ext);
            }
        }
    }
    top_dirs.sort();
    top_dirs.dedup();
    extensions.sort();
    extensions.dedup();
    (top_dirs, extensions)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// WQ-13 D1: the repo-local identity declaration.
///
/// A repository without a remote declares its assigned key here, so a clone
/// or a move keeps the same `repo:<ulid>` without deriving it from a mutable
/// folder name. The file is committed and excluded from code ingest (the
/// `.ibis/` dot-directory rule already skips it).
pub const IDENTITY_FILE: &str = ".ibis/identity.json";

/// The `local://<ulid>` declaration stored in [`IDENTITY_FILE`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LocalIdentity {
    /// Schema version; only `1` is accepted.
    pub version: u32,
    /// The declared key, `local://<ulid>`.
    pub key: String,
    /// The assigned repo ULID (without the `repo:` table prefix).
    pub repo: String,
}

impl LocalIdentity {
    /// Builds the canonical declaration for an assigned repo ULID.
    pub fn new(ulid: &str) -> Self {
        Self {
            version: 1,
            key: format!("local://{ulid}"),
            repo: ulid.to_string(),
        }
    }

    /// Validates the version, the `local://` key and the ULID.
    pub fn is_valid(&self) -> bool {
        if self.version != 1 {
            return false;
        }
        let Some(suffix) = self.key.strip_prefix("local://") else {
            return false;
        };
        suffix == self.repo && self.repo.len() == 26 && ulid::Ulid::from_string(&self.repo).is_ok()
    }

    /// The bare assigned ULID when the declaration is valid.
    pub fn repo_ulid(&self) -> Option<String> {
        self.is_valid().then(|| self.repo.clone())
    }

    /// The assigned record id (`repo:<ulid>`) when the declaration is valid.
    pub fn repo_id(&self) -> Option<String> {
        self.repo_ulid().map(|ulid| format!("repo:⟨{ulid}⟩"))
    }
}

/// Reads `.ibis/identity.json` from `folder`; `None` when absent or invalid.
pub fn read_local_identity(folder: &str) -> Option<LocalIdentity> {
    let folder = folder.trim();
    if folder.is_empty() {
        return None;
    }
    let text = std::fs::read_to_string(Path::new(folder).join(IDENTITY_FILE)).ok()?;
    let identity: LocalIdentity = serde_json::from_str(&text).ok()?;
    identity.is_valid().then_some(identity)
}

/// Writes `.ibis/identity.json` atomically (best effort).
///
/// The write is a temp file + rename; on Windows the existing target is
/// removed first because `rename` refuses to replace it. A read-only repo
/// returns the I/O error and the caller logs the exact content to add.
pub fn write_local_identity(folder: &str, identity: &LocalIdentity) -> std::io::Result<()> {
    let folder = Path::new(folder.trim());
    let dir = folder.join(".ibis");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("identity.json");
    let tmp = dir.join("identity.json.tmp");
    let text = serde_json::to_string_pretty(identity)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    std::fs::write(&tmp, format!("{text}\n"))?;
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    std::fs::rename(&tmp, &path)
}

/// A preflight collision between two configured projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectKeyConflict {
    /// The same key maps to different remotes: refusing to merge is the only
    /// safe action (spec H3).
    SameKeyDifferentRemote {
        key: String,
        first: String,
        second: String,
    },
    /// Two projects share a display name but resolve to different keys.
    DuplicateName {
        name: String,
        first: String,
        second: String,
    },
    /// The same remote resolves to two keys (a split, not a silent merge).
    SameRemoteDifferentKey {
        remote: String,
        first: String,
        second: String,
    },
}

impl std::fmt::Display for ProjectKeyConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProjectKeyConflict::SameKeyDifferentRemote { key, first, second } => write!(
                f,
                "project key `{key}` is claimed by both `{first}` and `{second}` with different \
                 remotes; refusing the silent merge"
            ),
            ProjectKeyConflict::DuplicateName {
                name,
                first,
                second,
            } => write!(
                f,
                "two projects are named `{name}` but resolve to different keys (`{first}`, \
                 `{second}`); the second one needs an explicit key"
            ),
            ProjectKeyConflict::SameRemoteDifferentKey {
                remote,
                first,
                second,
            } => write!(
                f,
                "remote `{remote}` resolves to two keys (`{first}`, `{second}`); the clones will \
                 not share memory until one key is aligned"
            ),
        }
    }
}

/// One preflight input: display name, resolved key, normalized remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIdentityEntry {
    pub name: String,
    pub key: String,
    pub remote: String,
}

/// Pure preflight over the resolved identities.
///
/// The first entry wins on a collision; the caller must re-key or disable the
/// later one. This function never rewrites a key: it reports, and the boot
/// applies the documented fallback.
pub fn preflight(entries: &[ProjectIdentityEntry]) -> Vec<ProjectKeyConflict> {
    preflight_with_indices(entries)
        .into_iter()
        .map(|(_, conflict)| conflict)
        .collect()
}

/// As [`preflight`], but pairs every conflict with the index of the entry that
/// produced it (the later entry of the pair).
///
/// The order and the content of the conflicts are identical to [`preflight`];
/// the index lets a caller record a warning against the exact entry without
/// changing which entry the hard-conflict fallback rewrites.
pub fn preflight_with_indices(
    entries: &[ProjectIdentityEntry],
) -> Vec<(usize, ProjectKeyConflict)> {
    let mut conflicts = Vec::new();
    for (index, current) in entries.iter().enumerate() {
        for previous in entries.iter().take(index) {
            if previous.key == current.key && previous.remote != current.remote {
                conflicts.push((
                    index,
                    ProjectKeyConflict::SameKeyDifferentRemote {
                        key: current.key.clone(),
                        first: previous.name.clone(),
                        second: current.name.clone(),
                    },
                ));
            }
            if previous.name.eq_ignore_ascii_case(&current.name) && previous.key != current.key {
                conflicts.push((
                    index,
                    ProjectKeyConflict::DuplicateName {
                        name: current.name.clone(),
                        first: previous.key.clone(),
                        second: current.key.clone(),
                    },
                ));
            }
            if !previous.remote.is_empty()
                && previous.remote == current.remote
                && previous.key != current.key
            {
                conflicts.push((
                    index,
                    ProjectKeyConflict::SameRemoteDifferentKey {
                        remote: current.remote.clone(),
                        first: previous.key.clone(),
                        second: current.key.clone(),
                    },
                ));
            }
        }
    }
    conflicts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_identity_round_trips_and_validates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().to_string_lossy().to_string();
        let ulid = ulid::Ulid::new().to_string();
        let identity = LocalIdentity::new(&ulid);

        assert_eq!(identity.key, format!("local://{ulid}"));
        assert_eq!(identity.repo_ulid().as_deref(), Some(ulid.as_str()));
        let expected = format!("repo:⟨{ulid}⟩");
        assert_eq!(identity.repo_id().as_deref(), Some(expected.as_str()));

        write_local_identity(&folder, &identity).expect("write");
        let read = read_local_identity(&folder).expect("read");
        assert_eq!(read, identity);

        let invalid = LocalIdentity {
            version: 2,
            ..identity
        };
        assert!(invalid.repo_ulid().is_none());
        write_local_identity(&folder, &invalid).expect("write invalid");
        assert!(read_local_identity(&folder).is_none());
    }

    #[test]
    fn normalizes_https_ssh_and_scp_urls_to_host_path() {
        assert_eq!(
            normalize_remote_url("https://github.com/Acme/Widget.git"),
            Some("github.com/Acme/Widget".into())
        );
        assert_eq!(
            normalize_remote_url("https://user:token@GitHub.com/Acme/Widget.git/"),
            Some("github.com/Acme/Widget".into())
        );
        assert_eq!(
            normalize_remote_url("ssh://git@github.com:2222/Acme/Widget.git"),
            Some("github.com/Acme/Widget".into())
        );
        assert_eq!(
            normalize_remote_url("git@github.com:Acme/Widget.git"),
            Some("github.com/Acme/Widget".into())
        );
        assert_eq!(
            normalize_remote_url("git://gitlab.com/group/sub/repo"),
            Some("gitlab.com/group/sub/repo".into())
        );
    }

    #[test]
    fn rejects_local_paths_and_hostless_urls() {
        assert_eq!(normalize_remote_url(""), None);
        assert_eq!(normalize_remote_url("/home/me/repo"), None);
        assert_eq!(normalize_remote_url("C:\\work\\repo"), None);
        assert_eq!(normalize_remote_url("file:///tmp/repo"), None);
        assert_eq!(normalize_remote_url("repo"), None);
        assert_eq!(normalize_remote_url("https://github.com/single"), None);
    }

    #[test]
    fn explicit_key_wins_and_marks_the_identity_semantic() {
        let resolved = resolve_project_key(
            "Widget",
            "acme/widget",
            "https://github.com/other/repo.git",
            "",
            "C:\\work\\Widget",
        );
        assert_eq!(resolved.key, "acme/widget");
        assert_eq!(resolved.source, ProjectKeySource::Explicit);
        assert!(resolved.is_semantic());
        assert!(resolved.warning.is_none());
    }

    #[test]
    fn url_beats_remote_and_folder() {
        let resolved = resolve_project_key(
            "Widget",
            "",
            "https://github.com/Acme/Widget.git",
            "git@github.com:other/repo.git",
            "C:\\work\\Widget",
        );
        assert_eq!(resolved.key, "github.com/Acme/Widget");
        assert_eq!(resolved.source, ProjectKeySource::Url);
        assert!(resolved.is_semantic());
    }

    #[test]
    fn folder_fallback_is_legacy_and_warns() {
        let resolved = resolve_project_key("Widget", "", "", "", "C:\\work\\Widget");
        assert_eq!(resolved.key, "Widget");
        assert_eq!(resolved.source, ProjectKeySource::Folder);
        assert!(!resolved.is_semantic());
        assert!(resolved.warning.is_some());
    }

    #[test]
    fn two_clones_of_the_same_repo_share_the_key() {
        let one = resolve_project_key(
            "Widget",
            "",
            "https://github.com/acme/widget.git",
            "",
            "C:\\work\\one",
        );
        let two = resolve_project_key(
            "Widget",
            "",
            "git@github.com:acme/widget.git",
            "",
            "C:\\work\\two",
        );
        assert_eq!(one.key, two.key);
        assert_eq!(one.key, "github.com/acme/widget");
    }

    #[test]
    fn two_repos_with_the_same_name_have_different_keys() {
        let one = resolve_project_key(
            "Widget",
            "",
            "https://github.com/acme/widget.git",
            "",
            "C:\\work\\one",
        );
        let two = resolve_project_key(
            "Widget",
            "",
            "https://github.com/other/widget.git",
            "",
            "C:\\work\\two",
        );
        assert_ne!(one.key, two.key);
    }

    #[test]
    fn preflight_reports_same_key_with_different_remotes() {
        let entries = vec![
            ProjectIdentityEntry {
                name: "a".into(),
                key: "github.com/acme/widget".into(),
                remote: "github.com/acme/widget".into(),
            },
            ProjectIdentityEntry {
                name: "b".into(),
                key: "github.com/acme/widget".into(),
                remote: "github.com/other/widget".into(),
            },
        ];
        let conflicts = preflight(&entries);
        assert!(conflicts
            .iter()
            .any(|c| matches!(c, ProjectKeyConflict::SameKeyDifferentRemote { .. })));
    }

    #[test]
    fn preflight_reports_duplicate_names_and_remote_splits() {
        let entries = vec![
            ProjectIdentityEntry {
                name: "Widget".into(),
                key: "github.com/acme/widget".into(),
                remote: "github.com/acme/widget".into(),
            },
            ProjectIdentityEntry {
                name: "Widget".into(),
                key: "github.com/other/widget".into(),
                remote: "github.com/other/widget".into(),
            },
            ProjectIdentityEntry {
                name: "third".into(),
                key: "github.com/other/widget-v2".into(),
                remote: "github.com/other/widget".into(),
            },
        ];
        let conflicts = preflight(&entries);
        assert!(conflicts
            .iter()
            .any(|c| matches!(c, ProjectKeyConflict::DuplicateName { .. })));
        assert!(conflicts
            .iter()
            .any(|c| matches!(c, ProjectKeyConflict::SameRemoteDifferentKey { .. })));
    }

    fn test_git(repo: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// WQ-13 B5: the collector reads real OIDs, real file hashes and the
    /// module layout from a real temp repository.
    #[tokio::test]
    async fn git_evidence_collects_real_oids_files_and_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        test_git(root, &["init", "-q"]);
        test_git(root, &["config", "user.email", "wq13@example.com"]);
        test_git(root, &["config", "user.name", "WQ-13"]);
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::write(root.join("src/lib.rs"), "pub fn ibis() {}\n").expect("lib");
        std::fs::write(root.join("README.md"), "# Ibis\n").expect("readme");
        test_git(root, &["add", "."]);
        test_git(root, &["commit", "-q", "-m", "first"]);

        let folder = root.to_string_lossy().to_string();
        let evidence = collect_git_evidence(&folder, 100, 1_048_576).await;
        assert!(evidence.error.is_none(), "{:?}", evidence.error);
        assert_eq!(evidence.oids.len(), 1, "one commit");
        assert_eq!(evidence.files.len(), 2, "two tracked files");
        assert!(evidence.files.iter().all(|file| file.sha256.len() == 64));
        assert_eq!(evidence.top_dirs, vec![".".to_string(), "src".to_string()]);
        assert_eq!(
            evidence.extensions,
            vec!["md".to_string(), "rs".to_string()]
        );
        assert_eq!(evidence.fingerprint().len(), 64);
        assert_eq!(evidence.hashes().len(), 2);

        let (dirs, extensions) =
            layout_from_paths(&["src/lib.rs".to_string(), "README.md".to_string()]);
        assert_eq!(dirs, vec![".".to_string(), "src".to_string()]);
        assert_eq!(extensions, vec!["md".to_string(), "rs".to_string()]);
    }

    #[test]
    fn preflight_with_indices_attributes_each_conflict_to_the_later_entry() {
        let entries = vec![
            ProjectIdentityEntry {
                name: "Widget".into(),
                key: "github.com/acme/widget".into(),
                remote: "github.com/acme/widget".into(),
            },
            ProjectIdentityEntry {
                name: "Widget".into(),
                key: "github.com/other/widget".into(),
                remote: "github.com/other/widget".into(),
            },
            ProjectIdentityEntry {
                name: "third".into(),
                key: "github.com/other/widget-v2".into(),
                remote: "github.com/other/widget".into(),
            },
        ];
        let indexed = preflight_with_indices(&entries);
        assert_eq!(
            preflight(&entries),
            indexed
                .iter()
                .map(|(_, conflict)| conflict.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(indexed.len(), 2);
        assert_eq!(indexed[0].0, 1);
        assert!(matches!(
            &indexed[0].1,
            ProjectKeyConflict::DuplicateName { .. }
        ));
        assert_eq!(indexed[1].0, 2);
        assert!(matches!(
            &indexed[1].1,
            ProjectKeyConflict::SameRemoteDifferentKey { .. }
        ));
    }
}
