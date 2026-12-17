//! WQ-12 T0.1 — deterministic secret redaction contract for session digests.
//!
//! The capture path never stores a raw transcript: the harness reader
//! normalizes it into a bounded digest, and this module removes high-confidence
//! credentials before the digest reaches the database or an LLM prompt.
//!
//! Design rules:
//!
//! - **Deterministic and dependency-free at the call site**: compiled regexes
//!   in [`std::sync::LazyLock`], no network, no model.
//! - **Conservative**: over-redaction is acceptable, a leak is not. The
//!   patterns cover the common provider prefixes, auth headers, key/value
//!   assignments, URL credentials and PEM private keys.
//! - **Idempotent**: running the redactor twice leaves the text unchanged and
//!   the second pass reports zero redactions. The replacement markers contain
//!   `[`, which the remaining patterns exclude.
//! - **Observable**: [`RedactionOutcome`] carries the redaction count and the
//!   kinds, so the caller can log/metrics without inspecting the text.
//!
//! The contract is versioned by `memory.capture.policy_version`
//! (`capture_policy.v1`); changing a pattern is a policy change.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

/// Marker prefix. The `[` is deliberate: it keeps the marker out of the
/// key/value and URL-credential patterns on a second pass.
pub const REDACTED_PREFIX: &str = "[REDACTED";

/// Result of one redaction pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RedactionOutcome {
    /// The redacted text. Equal to the input when nothing matched.
    pub text: String,
    /// Number of matches replaced (not the number of characters).
    pub redactions: usize,
    /// Stable kind names (one per rule that fired).
    pub kinds: BTreeSet<&'static str>,
}

impl RedactionOutcome {
    /// `true` when the input contained at least one recognized secret.
    pub fn leaked(&self) -> bool {
        self.redactions > 0
    }
}

/// Redacts high-confidence secrets from `input`.
pub fn redact_secrets(input: &str) -> RedactionOutcome {
    let mut outcome = RedactionOutcome {
        text: input.to_string(),
        redactions: 0,
        kinds: BTreeSet::new(),
    };
    if input.is_empty() {
        return outcome;
    }

    // Order matters: block-level and header-level forms first, then provider
    // prefixes, then the generic assignments. Each rule's marker is excluded
    // from the later patterns.
    apply(
        &mut outcome,
        "private_key",
        &PEM_PRIVATE_KEY,
        "[REDACTED:private_key]",
    );
    apply(
        &mut outcome,
        "url_password",
        &URL_CREDENTIALS,
        "$1$2:[REDACTED:url_password]@",
    );
    apply(
        &mut outcome,
        "auth_header",
        &AUTHORIZATION_HEADER,
        "$1$2 [REDACTED:auth_header]",
    );
    apply(
        &mut outcome,
        "bearer",
        &BEARER_TOKEN,
        "$1 [REDACTED:bearer]",
    );
    apply(&mut outcome, "api_key", &OPENAI_KEY, "[REDACTED:api_key]");
    apply(
        &mut outcome,
        "github_token",
        &GITHUB_TOKEN,
        "[REDACTED:github_token]",
    );
    apply(
        &mut outcome,
        "slack_token",
        &SLACK_TOKEN,
        "[REDACTED:slack_token]",
    );
    apply(
        &mut outcome,
        "aws_access_key",
        &AWS_ACCESS_KEY,
        "[REDACTED:aws_access_key]",
    );
    apply(
        &mut outcome,
        "google_api_key",
        &GOOGLE_API_KEY,
        "[REDACTED:google_api_key]",
    );
    apply(
        &mut outcome,
        "gitlab_token",
        &GITLAB_TOKEN,
        "[REDACTED:gitlab_token]",
    );
    apply(
        &mut outcome,
        "npm_token",
        &NPM_TOKEN,
        "[REDACTED:npm_token]",
    );
    apply(
        &mut outcome,
        "pypi_token",
        &PYPI_TOKEN,
        "[REDACTED:pypi_token]",
    );
    apply(
        &mut outcome,
        "stripe_key",
        &STRIPE_KEY,
        "[REDACTED:stripe_key]",
    );
    apply(
        &mut outcome,
        "sendgrid_key",
        &SENDGRID_KEY,
        "[REDACTED:sendgrid_key]",
    );
    apply(&mut outcome, "jwt", &JWT, "[REDACTED:jwt]");
    apply(
        &mut outcome,
        "credential",
        &QUOTED_ASSIGNMENT,
        "$1$2$3$4[REDACTED:credential]$6",
    );
    apply(
        &mut outcome,
        "credential",
        &UNQUOTED_ASSIGNMENT,
        "$1$2[REDACTED:credential]$4",
    );

    outcome
}

/// Convenience guard for tests and for callers that only need a boolean.
pub fn contains_secret(input: &str) -> bool {
    redact_secrets(input).leaked()
}

fn apply(outcome: &mut RedactionOutcome, kind: &'static str, re: &Regex, replacement: &str) {
    let matches = re.find_iter(&outcome.text).count();
    if matches == 0 {
        return;
    }
    outcome.text = re.replace_all(&outcome.text, replacement).into_owned();
    outcome.redactions += matches;
    outcome.kinds.insert(kind);
}

/// `-----BEGIN … PRIVATE KEY----- … -----END … PRIVATE KEY-----` (RSA, EC,
/// OpenSSH, PKCS#8, PGP). Multiline and lazy.
static PEM_PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
    )
    .expect("PEM private-key regex")
});

/// `scheme://user:password@host`. The password class excludes `[` so the
/// replacement marker never rematches.
static URL_CREDENTIALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)([^/\s:@]{1,64}):([^/\s@\[]{1,128})@")
        .expect("URL-credentials regex")
});

/// `Authorization: Bearer …` / `Basic …` / `Token …`.
static AUTHORIZATION_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(authorization\s*[:=]\s*)(bearer|basic|token)\s+[A-Za-z0-9._~+/=-]{8,}")
        .expect("authorization-header regex")
});

/// A standalone `Bearer <token>` (e.g. inside a curl command).
static BEARER_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(bearer)\s+[A-Za-z0-9._~+/=-]{16,}").expect("bearer-token regex")
});

/// OpenAI/Anthropic-style `sk-…` and `rk-…` keys.
static OPENAI_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:sk|rk)-[A-Za-z0-9_-]{20,}\b").expect("sk-/rk- regex"));

/// GitHub PATs (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`) and fine-grained PATs.
static GITHUB_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b")
        .expect("github-token regex")
});

/// Slack bot/user/app/refresh tokens.
static SLACK_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bxox[abprs]-[A-Za-z0-9-]{10,}\b").expect("slack-token regex"));

/// AWS access-key ids.
static AWS_ACCESS_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").expect("aws-key regex"));

/// Google API keys.
static GOOGLE_API_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").expect("google-key regex"));

/// GitLab personal/project/group access tokens.
static GITLAB_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bglpat-[A-Za-z0-9_-]{20,}\b").expect("gitlab-token regex"));

/// npm automation/publish tokens.
static NPM_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bnpm_[A-Za-z0-9]{36}\b").expect("npm-token regex"));

/// PyPI upload tokens.
static PYPI_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bpypi-[A-Za-z0-9_-]{20,}\b").expect("pypi-token regex"));

/// Stripe live/test secret and restricted keys.
static STRIPE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}\b").expect("stripe-key regex")
});

/// SendGrid API keys.
static SENDGRID_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bSG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}\b").expect("sendgrid-key regex")
});

/// JWTs (`header.payload.signature`, all base64url).
static JWT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b")
        .expect("jwt regex")
});

/// The credential-ish key names accepted by the generic assignment rules.
/// The optional prefix/suffix keep `OPENAI_API_KEY` and `access_token_v2`
/// while avoiding a bare `tokenizer`.
const SECRET_KEY: &str = r"(?:[A-Za-z0-9._-]{0,64})?(?:api[_-]?key|apikey|secret|token|password|passwd|pwd|private[_-]?key|access[_-]?key|client[_-]?secret|auth[_-]?token|account[_-]?key)(?:_[A-Za-z0-9]{1,16})?";

/// Quoted assignment: `api_key = "…"`, `"password": '…'`. The value class
/// excludes `[` so a previous marker never rematches.
static QUOTED_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)\b({SECRET_KEY})(["']?)(\s*[:=]\s*)(["'])([^"'\r\n\[]{{6,}})(["'])"#
    ))
    .expect("quoted-assignment regex")
});

/// Unquoted assignment: `TOKEN=…`, `password: …`. The value class excludes
/// code expressions (`.`, `/`, `(`, `)`, `$`), statement punctuation and `[`,
/// so `token = compute()` is not a false positive and a previous marker never
/// rematches. The trailing delimiter is captured and re-emitted so a value
/// cannot be silently truncated.
static UNQUOTED_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)\b({SECRET_KEY})(\s*[:=]\s*)([^\s"'`,;\[\]().$/]{{6,}})([\s,;\)\]]|$)"#
    ))
    .expect("unquoted-assignment regex")
});

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_redacts(input: &str, kind: &str) {
        let outcome = redact_secrets(input);
        assert!(outcome.leaked(), "expected a redaction for {input:?}");
        assert!(
            outcome.kinds.contains(kind),
            "expected kind {kind:?} for {input:?}, got {:?}",
            outcome.kinds
        );
        assert!(
            !outcome.text.contains(input.trim()),
            "the secret must not survive: {}",
            outcome.text
        );
        assert!(outcome.text.contains(REDACTED_PREFIX), "{}", outcome.text);
    }

    #[test]
    fn redacts_provider_tokens() {
        assert_redacts("sk-proj-1234567890abcdefghijklmnop", "api_key");
        assert_redacts("sk-ant-api03-1234567890abcdefghijklmnop", "api_key");
        assert_redacts("ghp_1234567890abcdefghijklmnopqrstuvwxyz", "github_token");
        assert_redacts(
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
            "github_token",
        );
        assert_redacts("xoxb-1234567890-abcdefghijkl", "slack_token");
        assert_redacts("AKIAIOSFODNN7EXAMPLE", "aws_access_key");
        assert_redacts("AIzaSyD-1234567890abcdefghijklmnopqrstu", "google_api_key");
        assert_redacts("glpat-1234567890abcdefghij", "gitlab_token");
        assert_redacts("npm_1234567890abcdefghijklmnopqrstuvwxyz", "npm_token");
        assert_redacts("pypi-1234567890abcdefghijklmnop", "pypi_token");
        assert_redacts("sk_live_1234567890abcdefghij", "stripe_key");
        assert_redacts(
            "SG.1234567890abcdefghij.1234567890abcdefghij",
            "sendgrid_key",
        );
        assert_redacts(
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghijklmnop",
            "jwt",
        );
    }

    #[test]
    fn redacts_auth_headers_and_bearers() {
        assert_redacts(
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz",
            "auth_header",
        );
        assert_redacts("authorization=Basic dXNlcjpwYXNzd29yZA==", "auth_header");
        assert_redacts("curl -H 'Bearer abcdefghijklmnopqrstuvwxyz'", "bearer");
    }

    #[test]
    fn redacts_key_value_assignments() {
        assert_redacts("OPENAI_API_KEY=abcdef123456", "credential");
        assert_redacts("password = \"hunter2hunter2\"", "credential");
        assert_redacts(r#"{"api_key": "abcdef123456"}"#, "credential");
        assert_redacts("access_token_v2: abcdef123456", "credential");
        assert_redacts("client_secret=abcdef123456", "credential");
        assert_redacts("AWS_SECRET_ACCESS_KEY=abcdef123456", "credential");
    }

    #[test]
    fn redacts_url_credentials_and_pem_blocks() {
        assert_redacts(
            "postgres://ibis:s3cret-password@db.internal:5432/analysis",
            "url_password",
        );
        assert_redacts(
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
            "private_key",
        );
        assert_redacts(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\n-----END OPENSSH PRIVATE KEY-----",
            "private_key",
        );
    }

    #[test]
    fn keeps_ordinary_text() {
        let text = "fn main() { let token = compute(); println!(\"ok\"); }";
        let outcome = redact_secrets(text);
        assert_eq!(outcome.text, text);
        assert_eq!(outcome.redactions, 0);
        assert!(outcome.kinds.is_empty());
    }

    #[test]
    fn is_idempotent() {
        let text = "OPENAI_API_KEY=sk-1234567890abcdefghijkl and postgres://u:p4ssw0rd@h/db";
        let first = redact_secrets(text);
        assert!(first.leaked());
        let second = redact_secrets(&first.text);
        assert_eq!(
            second.text, first.text,
            "the marker must not be re-redacted"
        );
        assert_eq!(second.redactions, 0, "{:?}", second.kinds);
    }

    #[test]
    fn handles_multibyte_text() {
        let outcome = redact_secrets("密码 password=\"hunter2hunter2\" 終わり");
        assert!(outcome.leaked());
        assert!(outcome.text.starts_with("密码 password="));
        assert!(outcome.text.ends_with(" 終わり"));
    }

    #[test]
    fn empty_input_is_clean() {
        let outcome = redact_secrets("");
        assert_eq!(outcome.text, "");
        assert!(!outcome.leaked());
    }

    #[test]
    fn contains_secret_is_a_guard() {
        assert!(contains_secret("token=abcdef123456"));
        assert!(!contains_secret("no credentials here"));
    }
}
