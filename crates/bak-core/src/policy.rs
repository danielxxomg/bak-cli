//! Pure three-tier credential and exclusion classification policies.

use std::borrow::Cow;

use crate::types::{CanonicalRelPath, SensitivityClass};

const OMARCHY_STOCK_SKILLS_PREFIX: &str = "/usr/share/omarchy/default/agents/skills/";
const OMARCHY_STOCK_SKILLS_EXACT: &str = "/usr/share/omarchy/default/agents/skills";

/// Snapshot filtering verdict produced by [`should_skip_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipDecision {
    /// Entry may be captured in the snapshot.
    Include,
    /// Entry belongs to Tier 0 and cannot be captured even with `include_credentials = true`.
    SkipAlwaysExcluded {
        /// Rule name that excluded the path.
        rule: Cow<'static, str>,
    },
    /// Entry belongs to Tier 1 and is excluded because `include_credentials` is disabled.
    SkipCredential {
        /// Rule name that classified the path.
        rule: Cow<'static, str>,
    },
}

/// Classifies a canonical relative path across Tiers 0, 1, and 2.
///
/// Matches case-foldingly so uppercase Windows/macOS variants cannot bypass exclusions.
#[must_use]
pub fn classify_path(path: &CanonicalRelPath, extra_auth_rules: &[&str]) -> SensitivityClass {
    let key = path.case_fold_key();
    let folded = key.as_str();
    let file = key.file_name();

    if let Some(rule) = match_always_excluded(folded, file) {
        return SensitivityClass::AlwaysExcluded {
            rule: Cow::Borrowed(rule),
        };
    }

    if let Some(rule) = match_credential_file(folded, file) {
        return SensitivityClass::CredentialFile {
            rule: Cow::Borrowed(rule),
        };
    }

    for &rule in extra_auth_rules {
        let folded_rule = rule.replace('\\', "/").to_lowercase();
        if !folded_rule.is_empty() && matches_simple_rule(folded, file, &folded_rule) {
            return SensitivityClass::CredentialFile {
                rule: Cow::Owned(rule.to_owned()),
            };
        }
    }

    SensitivityClass::Clean
}

/// Returns `true` when `path` stores rotating OAuth/session credentials that break on rollback.
#[must_use]
pub fn is_rotating_auth(path: &CanonicalRelPath) -> bool {
    let key = path.case_fold_key();
    let folded = key.as_str();
    let file = key.file_name();

    has_dir_prefix(folded, ".local/state/omarchy/agent-accounts")
        || has_dir_prefix(folded, ".local/state/omarchy/agents/accounts")
        || has_path_segment(folded, "mcp-oauth")
        || is_auth_json_variant(file)
        || is_claude_oauth_json(file)
        || matches!(
            file,
            ".credentials.json"
                | "oauth_creds.json"
                | "mcp-auth.json"
                | "mcp_oauth_tokens.json"
                | "settings_cache.json"
                | "google_accounts.json"
                | "account.json"
        )
}

/// Returns `true` when a symlink target points to OS-shipped Omarchy stock skills.
#[must_use]
pub fn is_omarchy_stock_symlink(target: &str) -> bool {
    target == OMARCHY_STOCK_SKILLS_EXACT || target.starts_with(OMARCHY_STOCK_SKILLS_PREFIX)
}

/// Returns `true` when `path` should use the extended volatile debounce window (`900s`).
#[must_use]
pub fn is_volatile_debounce_target(path: &CanonicalRelPath) -> bool {
    path.case_fold_key().file_name() == ".claude.json"
}

/// Decides whether an entry should be skipped during local snapshot capture.
#[must_use]
pub fn should_skip_snapshot(path: &CanonicalRelPath, include_credentials: bool) -> SkipDecision {
    match classify_path(path, &[]) {
        SensitivityClass::AlwaysExcluded { rule } => SkipDecision::SkipAlwaysExcluded { rule },
        SensitivityClass::CredentialFile { rule } | SensitivityClass::DetectedSecret { rule }
            if !include_credentials =>
        {
            SkipDecision::SkipCredential { rule }
        }
        SensitivityClass::CredentialFile { .. }
        | SensitivityClass::DetectedSecret { .. }
        | SensitivityClass::Clean => SkipDecision::Include,
    }
}

fn match_always_excluded(folded: &str, file: &str) -> Option<&'static str> {
    if has_dir_prefix(folded, ".local/state/omarchy/agent-accounts") {
        return Some("omarchy-agent-accounts");
    }
    if has_dir_prefix(folded, ".local/state/omarchy/agents/accounts") {
        return Some("omarchy-agents-accounts");
    }
    if has_dir_prefix(folded, ".config/omarchy/credentials") {
        return Some("omarchy-credentials");
    }
    if folded.starts_with(".ssh/id_") || folded.contains("/.ssh/id_") {
        return Some("ssh-private-key");
    }
    if has_extension(file, "pem") || has_extension(file, "p12") || has_extension(file, "pfx") {
        return Some("tls-private-key");
    }
    if folded == "library/keychains/login.keychain-db"
        || folded.ends_with("/library/keychains/login.keychain-db")
    {
        return Some("macos-login-keychain");
    }
    if is_bak_identity_file(folded, file) {
        return Some("bak-age-identity");
    }
    match_browser_secret_store(folded, file)
}

fn match_browser_secret_store(folded: &str, file: &str) -> Option<&'static str> {
    const BROWSER_DIRS: &[&str] = &[
        "google-chrome",
        "chromium",
        "chrome",
        "brave-browser",
        "microsoft-edge",
        "firefox",
        "mozilla",
        "safari",
        "antigravity",
    ];
    let in_browser = BROWSER_DIRS.iter().any(|dir| has_path_segment(folded, dir));
    if !in_browser {
        return None;
    }
    if matches!(
        file,
        "cookies"
            | "cookies-journal"
            | "cookies.sqlite"
            | "cookies.sqlite-wal"
            | "cookies.sqlite-shm"
            | "login data"
            | "login data-journal"
            | "login data for account"
            | "logins.json"
            | "key4.db"
            | "key3.db"
            | "web data"
    ) {
        return Some("browser-secret-store");
    }
    None
}

fn is_bak_identity_file(folded: &str, file: &str) -> bool {
    if has_extension(file, "agekey") {
        return true;
    }
    folded.starts_with("bak/v2/identity") || folded.contains("/bak/v2/identity")
}

fn match_credential_file(folded: &str, file: &str) -> Option<&'static str> {
    if has_dir_prefix(folded, ".config/opencode/secrets")
        || has_dir_prefix(folded, "opencode/secrets")
    {
        return Some("opencode-secrets-dir");
    }
    if has_path_segment(folded, "mcp-oauth") {
        return Some("mcp-oauth-dir");
    }
    if file == ".credentials.json" {
        return Some("claude-credentials-json");
    }
    if is_auth_json_variant(file) {
        return Some("auth-json");
    }
    if file == "oauth_creds.json" {
        return Some("oauth-creds-json");
    }
    if file == "mcp-auth.json" {
        return Some("mcp-auth-json");
    }
    if file == "mcp_oauth_tokens.json" {
        return Some("mcp-oauth-tokens-json");
    }
    if file == "plugin-secrets.json" {
        return Some("plugin-secrets-json");
    }
    if file == "settings_cache.json" {
        return Some("settings-cache-json");
    }
    if file == "google_accounts.json" {
        return Some("google-accounts-json");
    }
    if file == "account.json" {
        return Some("account-json");
    }
    if file == "credential-user-scope" {
        return Some("credential-user-scope");
    }
    if is_claude_oauth_json(file) {
        return Some("claude-oauth-json");
    }
    if file == ".env" || file.starts_with(".env.") {
        return Some("dotenv-file");
    }
    None
}

fn is_auth_json_variant(file: &str) -> bool {
    file == "auth.json" || file.starts_with("auth.json.")
}

fn is_claude_oauth_json(file: &str) -> bool {
    file.starts_with(".claude-") && has_extension(file, "json")
}

fn has_extension(file: &str, ext: &str) -> bool {
    file.rsplit_once('.')
        .is_some_and(|(stem, found)| !stem.is_empty() && found == ext)
}

fn has_dir_prefix(folded: &str, dir: &str) -> bool {
    let bytes = folded.as_bytes();
    folded.match_indices(dir).any(|(pos, _)| {
        let starts_ok = pos == 0 || bytes.get(pos - 1) == Some(&b'/');
        let ends_ok = bytes.get(pos + dir.len()) == Some(&b'/');
        starts_ok && ends_ok
    })
}

fn has_path_segment(folded: &str, segment: &str) -> bool {
    folded.split('/').any(|part| part == segment)
}

fn matches_simple_rule(folded: &str, file: &str, rule: &str) -> bool {
    if let Some(prefix) = rule.strip_suffix("/**") {
        return has_dir_prefix(folded, prefix);
    }
    if let Some(suffix) = rule.strip_prefix("**/") {
        return folded == suffix || folded.ends_with(&format!("/{suffix}"));
    }
    if !rule.contains('/') {
        return wildcard_match(rule, file);
    }
    wildcard_match(rule, folded)
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            match rest.strip_prefix(part) {
                Some(next) => rest = next,
                None => return false,
            }
        } else if idx == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(pos) => rest = &rest[pos + part.len()..],
                None => return false,
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(raw: &str) -> CanonicalRelPath {
        CanonicalRelPath::parse(raw).unwrap()
    }

    #[test]
    fn classify_path_should_always_exclude_tier0_boundaries() {
        let tier0 = [
            ".local/state/omarchy/agent-accounts/default.json",
            ".local/state/omarchy/agents/accounts/default.json",
            ".config/omarchy/credentials/aa_key.txt",
            ".ssh/id_ed25519",
            ".ssh/id_rsa",
            "certs/client.pem",
            "certs/bundle.P12",
            "certs/legacy.pfx",
            "Library/Keychains/login.keychain-db",
            ".config/google-chrome/Default/Cookies",
            ".mozilla/firefox/profile/logins.json",
            ".config/bak/v2/identity.txt",
            "bak/v2/identity",
            "keys/backup.agekey",
        ];

        for path in tier0 {
            let parsed = rel(path);
            assert!(
                matches!(
                    classify_path(&parsed, &[]),
                    SensitivityClass::AlwaysExcluded { .. }
                ),
                "expected AlwaysExcluded for {path}"
            );
            assert!(
                matches!(
                    should_skip_snapshot(&parsed, true),
                    SkipDecision::SkipAlwaysExcluded { .. }
                ),
                "tier 0 must stay skipped even with include_credentials=true for {path}"
            );
        }
    }

    #[test]
    fn classify_path_should_classify_tier1_including_nested_auth_files() {
        let tier1 = [
            ".claude/.credentials.json",
            ".codex/auth.json",
            ".gemini/config/plugins/gdocs/auth.json",
            ".gemini/config/plugins/gmail/AUTH.JSON",
            ".gemini/oauth_creds.json",
            ".gemini/google_accounts.json",
            ".local/share/opencode/mcp-auth.json",
            ".local/share/opencode/account.json",
            ".gemini/antigravity-cli/mcp_oauth_tokens.json",
            ".config/antigravity/plugin-secrets.json",
            ".config/antigravity/credential-user-scope",
            "settings_cache.json",
            ".config/opencode/secrets/provider.key",
            "bar-opencode/secrets/opencode/secrets/provider.key",
            ".pi/agent/mcp-oauth/abc/token.json",
            ".claude-oauth-token.json",
            ".env",
            ".env.local",
        ];

        for path in tier1 {
            let parsed = rel(path);
            assert!(
                matches!(
                    classify_path(&parsed, &[]),
                    SensitivityClass::CredentialFile { .. }
                ),
                "expected CredentialFile for {path}"
            );
            assert!(
                matches!(
                    should_skip_snapshot(&parsed, false),
                    SkipDecision::SkipCredential { .. }
                ),
                "tier 1 must be skipped when include_credentials=false for {path}"
            );
            assert_eq!(should_skip_snapshot(&parsed, true), SkipDecision::Include);
        }
    }

    #[test]
    fn classify_path_should_apply_extra_auth_rules_and_leave_clean_files() {
        let custom = rel(".cursor/custom-token.dat");
        assert_eq!(classify_path(&custom, &[]), SensitivityClass::Clean);
        assert!(matches!(
            classify_path(&custom, &["*.dat"]),
            SensitivityClass::CredentialFile { .. }
        ));
        assert!(matches!(
            classify_path(&custom, &["**/custom-token.dat"]),
            SensitivityClass::CredentialFile { .. }
        ));
        assert!(matches!(
            classify_path(&custom, &[".cursor/*.dat"]),
            SensitivityClass::CredentialFile { .. }
        ));
        assert!(matches!(
            classify_path(&custom, &[".cursor/**"]),
            SensitivityClass::CredentialFile { .. }
        ));
        assert!(matches!(
            classify_path(&rel(".config/opencode/auth.json.bak"), &[]),
            SensitivityClass::CredentialFile { .. }
        ));
        assert!(matches!(
            classify_path(&rel(".config/opencode/opencode.json"), &[]),
            SensitivityClass::Clean
        ));
        assert!(matches!(
            classify_path(&rel("notes/cookies"), &[]),
            SensitivityClass::Clean
        ));
        assert!(!is_omarchy_stock_symlink(
            "/home/user/.config/omarchy/custom"
        ));
        assert!(!has_extension(".env", "json"));
        assert!(has_extension("foo.json", "json"));
        assert!(wildcard_match("exact", "exact"));
        assert!(!wildcard_match("exact", "other"));
        assert!(!wildcard_match("a*b*c", "axc"));
    }

    #[test]
    fn rotating_auth_helper_should_flag_nested_and_oauth_files() {
        assert!(is_rotating_auth(&rel(".claude/.credentials.json")));
        assert!(is_rotating_auth(&rel(
            ".gemini/config/plugins/gmail/auth.json"
        )));
        assert!(is_rotating_auth(&rel("settings_cache.json")));
        assert!(is_rotating_auth(&rel(
            ".local/state/omarchy/agent-accounts/a.json"
        )));
        assert!(is_rotating_auth(&rel(".pi/agent/mcp-oauth/hash/tok.json")));
        assert!(!is_rotating_auth(&rel(".config/opencode/opencode.json")));
    }

    #[test]
    fn omarchy_stock_symlink_and_volatile_target_should_match_precisely() {
        assert!(is_omarchy_stock_symlink(
            "/usr/share/omarchy/default/agents/skills/omarchy"
        ));
        assert!(!is_omarchy_stock_symlink(
            "/usr/share/omarchy/default/agents/skills-custom/mine"
        ));
        assert!(is_volatile_debounce_target(&rel(".claude.json")));
        assert!(is_volatile_debounce_target(&rel(".claude/.CLAUDE.JSON")));
        assert!(!is_volatile_debounce_target(&rel(".claude/settings.json")));
    }
}
