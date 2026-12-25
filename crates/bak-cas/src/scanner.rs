//! Three-layer lightweight export secret scanner.
//!
//! Combines `bak-core` path classification, linear `aho-corasick` provider prefix
//! matching, and targeted `regex-lite` credential assignments gated by Shannon
//! entropy. Findings never retain or format matched secret values.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;

use aho_corasick::{AhoCorasick, MatchKind};
use bak_core::{CanonicalRelPath, SensitivityClass, classify_path};
use regex_lite::Regex;

const MIN_ENTROPY_LEN: usize = 20;
const MIN_ENTROPY_BITS_PER_CHAR: f64 = 4.2;
const MIN_PROVIDER_SUFFIX_LEN: usize = 4;

// More specific prefixes (`sk-ant-`, `sk-proj-`) precede shorter ones (`sk-`).
const PROVIDER_PREFIXES: &[(&str, &str, bool)] = &[
    ("github_pat_", "provider-token-github-fine-grained", false),
    ("ghp_", "provider-token-github-pat", false),
    ("gho_", "provider-token-github-oauth", false),
    ("ghu_", "provider-token-github-user", false),
    ("ghs_", "provider-token-github-app", false),
    ("ghr_", "provider-token-github-refresh", false),
    ("sk-ant-", "provider-token-anthropic", false),
    ("sk-proj-", "provider-token-openai-project", false),
    ("sk-", "provider-token-openai", false),
    ("AIza", "provider-token-google-api", false),
    ("AKIA", "provider-key-aws-access", false),
    ("ASIA", "provider-key-aws-session", false),
    ("xoxb-", "provider-token-slack-bot", false),
    ("xoxp-", "provider-token-slack-user", false),
    ("xoxa-", "provider-token-slack-app", false),
    ("xapp-", "provider-token-slack-app-level", false),
    ("glpat-", "provider-token-gitlab-pat", false),
    ("gldt-", "provider-token-gitlab-deploy", false),
    ("AGE-SECRET-KEY-", "age-secret-key", true),
    ("-----BEGIN ", "pem-header", true),
    ("npm_", "provider-token-npm", false),
    ("hf_", "provider-token-huggingface", false),
];

static PREFIX_MATCHER: LazyLock<Option<AhoCorasick>> = LazyLock::new(|| {
    let patterns = PROVIDER_PREFIXES.iter().map(|(prefix, _, _)| *prefix);
    AhoCorasick::builder()
        .match_kind(MatchKind::Standard)
        .build(patterns)
        .ok()
});

static ASSIGNMENT_REGEX: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:api[_-]?key|api[_-]?token|access[_-]?token|auth[_-]?token|client[_-]?secret|\btoken|secret|password)\s*(?:\\?["'])?\s*[:=]\s*(?:\\?["'])?([^\s"'\\,;}\]]+)"#,
    )
    .ok()
});

static BEARER_REGEX: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bbearer\s+([A-Za-z0-9._~+/=-]+)").ok());

/// Redacted finding emitted by [`LightweightScanner::scan_entries`].
///
/// Stores only the relative path, matched rule name, and sensitivity tier—never
/// the secret bytes or surrounding text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanFinding {
    /// Canonical relative path where a sensitive entry or secret pattern was found.
    pub path: CanonicalRelPath,
    /// Matched policy or content-scanner rule identifier.
    pub rule: Cow<'static, str>,
    /// Resulting sensitivity tier.
    pub sensitivity: SensitivityClass,
}

impl fmt::Display for ScanFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.as_str(), self.rule)
    }
}

/// Concrete three-layer secret scanner for export preflight checks.
#[derive(Debug, Clone, Default)]
pub struct LightweightScanner {
    extra_auth_rules: Vec<String>,
}

impl LightweightScanner {
    /// Creates a scanner with built-in path, prefix, and entropy rules.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            extra_auth_rules: Vec::new(),
        }
    }

    /// Creates a scanner configured with additional Layer-1 path rules.
    #[must_use]
    pub fn with_extra_auth_rules(extra_auth_rules: Vec<String>) -> Self {
        Self { extra_auth_rules }
    }

    /// Classifies a single entry across path rules, provider prefixes, and entropy checks.
    ///
    /// Layer-1 Tier-0 (`AlwaysExcluded`) and Tier-1 (`CredentialFile`) hits short-circuit
    /// immediately without inspecting `content`.
    #[must_use]
    pub fn scan_entry(&self, path: &CanonicalRelPath, content: Option<&[u8]>) -> SensitivityClass {
        let extra_refs: Vec<&str> = self.extra_auth_rules.iter().map(String::as_str).collect();
        let path_class = classify_path(path, &extra_refs);
        if !matches!(path_class, SensitivityClass::Clean) {
            return path_class;
        }

        let Some(bytes) = content else {
            return SensitivityClass::Clean;
        };

        if let Some(rule) = scan_provider_prefixes(bytes) {
            return SensitivityClass::DetectedSecret {
                rule: Cow::Borrowed(rule),
            };
        }

        if let Some(rule) = scan_high_entropy_assignments(bytes) {
            return SensitivityClass::DetectedSecret {
                rule: Cow::Borrowed(rule),
            };
        }

        SensitivityClass::Clean
    }

    /// Scans a slice of `(path, optional_bytes)` entries and returns only non-clean findings.
    #[must_use]
    pub fn scan_entries(&self, entries: &[(&CanonicalRelPath, Option<&[u8]>)]) -> Vec<ScanFinding> {
        let mut findings = Vec::new();
        for &(path, content) in entries {
            let sensitivity = self.scan_entry(path, content);
            if let Some(rule) = sensitivity_rule(&sensitivity) {
                findings.push(ScanFinding {
                    path: path.clone(),
                    rule,
                    sensitivity,
                });
            }
        }
        findings
    }
}

fn sensitivity_rule(class: &SensitivityClass) -> Option<Cow<'static, str>> {
    match class {
        SensitivityClass::Clean => None,
        SensitivityClass::CredentialFile { rule }
        | SensitivityClass::DetectedSecret { rule }
        | SensitivityClass::AlwaysExcluded { rule } => Some(rule.clone()),
    }
}

fn scan_provider_prefixes(bytes: &[u8]) -> Option<&'static str> {
    let matcher = PREFIX_MATCHER.as_ref()?;
    let mut best: Option<(usize, usize, &'static str)> = None;

    for matched in matcher.find_overlapping_iter(bytes) {
        let start = matched.start();
        let end = matched.end();
        let pattern_idx = matched.pattern().as_usize();
        let (_, rule, match_without_suffix) = PROVIDER_PREFIXES[pattern_idx];

        if !match_without_suffix {
            if start > 0 && is_word_byte(bytes[start - 1]) {
                continue;
            }
            if !has_token_suffix(&bytes[end..], MIN_PROVIDER_SUFFIX_LEN) {
                continue;
            }
        } else if start > 0 && rule == "age-secret-key" && is_word_byte(bytes[start - 1]) {
            continue;
        }

        let len = end - start;
        let is_better = match best {
            None => true,
            Some((best_start, best_len, _)) => {
                start < best_start || (start == best_start && len > best_len)
            }
        };
        if is_better {
            best = Some((start, len, rule));
        }
    }

    best.map(|(_, _, rule)| rule)
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn has_token_suffix(rest: &[u8], min_len: usize) -> bool {
    if rest.len() < min_len {
        return false;
    }
    rest.iter()
        .take(min_len)
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'='))
}

fn scan_high_entropy_assignments(bytes: &[u8]) -> Option<&'static str> {
    let text = match std::str::from_utf8(bytes) {
        Ok(valid) => Cow::Borrowed(valid),
        Err(_) => String::from_utf8_lossy(bytes),
    };

    if let Some(regex) = ASSIGNMENT_REGEX.as_ref() {
        for captures in regex.captures_iter(text.as_ref()) {
            if let Some(candidate) = captures.get(1)
                && is_high_entropy_secret(candidate.as_str())
            {
                return Some("high-entropy-assignment");
            }
        }
    }

    if let Some(regex) = BEARER_REGEX.as_ref() {
        for captures in regex.captures_iter(text.as_ref()) {
            if let Some(candidate) = captures.get(1)
                && is_high_entropy_secret(candidate.as_str())
            {
                return Some("high-entropy-bearer");
            }
        }
    }

    None
}

fn is_high_entropy_secret(raw: &str) -> bool {
    let trimmed = raw.trim_matches(|c: char| matches!(c, '"' | '\'' | '`'));
    if trimmed.chars().count() < MIN_ENTROPY_LEN {
        return false;
    }
    if is_placeholder_value(trimmed) {
        return false;
    }
    shannon_entropy(trimmed) >= MIN_ENTROPY_BITS_PER_CHAR
}

fn is_placeholder_value(value: &str) -> bool {
    const PLACEHOLDERS: &[&str] = &[
        "YOUR_",
        "EXAMPLE",
        "PLACEHOLDER",
        "CHANGEME",
        "REPLACE_ME",
        "INSERT_",
        "DUMMY",
        "REDACTED",
    ];
    if value.starts_with('$') {
        return true;
    }
    if value.contains('<') && value.contains('>') {
        return true;
    }
    let upper = value.to_ascii_uppercase();
    if PLACEHOLDERS.iter().any(|marker| upper.contains(marker)) {
        return true;
    }
    value.contains("xxxx")
        || value.contains("XXXX")
        || value.contains("0000")
        || value.contains("****")
}

fn shannon_entropy(value: &str) -> f64 {
    let mut counts: HashMap<char, usize> = HashMap::new();
    let mut total = 0usize;
    for ch in value.chars() {
        *counts.entry(ch).or_insert(0) += 1;
        total += 1;
    }
    if total == 0 {
        return 0.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "character counts in scanned config text fit within f64 mantissa precision"
    )]
    let total_f = total as f64;
    let mut entropy = 0.0;
    for count in counts.into_values() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "character counts in scanned config text fit within f64 mantissa precision"
        )]
        let p = (count as f64) / total_f;
        entropy -= p * p.log2();
    }
    entropy
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(raw: &str) -> CanonicalRelPath {
        CanonicalRelPath::parse(raw).unwrap()
    }

    #[test]
    fn lazy_matchers_should_compile() {
        assert!(PREFIX_MATCHER.is_some());
        assert!(ASSIGNMENT_REGEX.is_some());
        assert!(BEARER_REGEX.is_some());
    }

    #[test]
    fn scanner_should_ignore_non_secret_words_containing_short_prefixes() {
        let scanner = LightweightScanner::new();
        let path = rel(".claude/settings.json");
        let content =
            br#"{"task-runner": "enabled", "disk-cache": true, "prefix_docs": "sk- and hf_"}"#;
        assert_eq!(
            scanner.scan_entry(&path, Some(content)),
            SensitivityClass::Clean
        );
    }

    #[test]
    fn scanner_should_match_specific_anthropic_rule_before_generic_sk() {
        let scanner = LightweightScanner::new();
        let path = rel(".claude/settings.json");
        let content = b"token = sk-ant-api03-AbCdEfGhIjKlMnOpQrSt";
        assert_eq!(
            scanner.scan_entry(&path, Some(content)),
            SensitivityClass::DetectedSecret {
                rule: Cow::Borrowed("provider-token-anthropic"),
            }
        );
    }

    #[test]
    fn scanner_should_not_let_word_embedded_prefix_mask_real_token() {
        let scanner = LightweightScanner::new();
        let path = rel(".claude/settings.json");
        let content = b"task-sk-1234567890";
        assert_eq!(
            scanner.scan_entry(&path, Some(content)),
            SensitivityClass::DetectedSecret {
                rule: Cow::Borrowed("provider-token-openai"),
            }
        );
    }

    #[test]
    fn shannon_entropy_should_distinguish_random_tokens_from_repeated_chars() {
        assert_eq!(shannon_entropy(""), 0.0);
        assert_eq!(shannon_entropy("aaaaaaaaaaaaaaaaaaaa"), 0.0);
        assert!(shannon_entropy("aB3dE7fG9hJ2kL5mN8pQ") >= MIN_ENTROPY_BITS_PER_CHAR);
    }
}
