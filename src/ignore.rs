use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::language::is_sensitive_path;

/// Optional per-project ignore file placed in the workspace root (gitignore-style).
pub const IGNORE_FILE_NAME: &str = ".ghosttabignore";
const MAX_IGNORE_FILE_BYTES: u64 = 64 * 1024;
const STAT_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
struct IgnoreRule {
    negated: bool,
    dir_only: bool,
    path_anchored: bool,
    pattern: String,
}

/// Evaluates whether a file path is sensitive using built-in rules plus an optional
/// per-project `.ghosttabignore` file at the workspace root.
#[derive(Debug, Default)]
pub struct SensitiveMatcher {
    workspace_root: Option<PathBuf>,
    canonical_root: Option<PathBuf>,
    rules: Vec<IgnoreRule>,
    cached_content: Option<String>,
    loaded_once: bool,
    last_stat_at: Option<Instant>,
}

impl SensitiveMatcher {
    pub fn new(workspace_root: Option<PathBuf>) -> Self {
        let mut m = Self::default();
        m.set_workspace_root(workspace_root);
        m
    }

    pub fn set_workspace_root(&mut self, root: Option<PathBuf>) {
        self.canonical_root = root.as_deref().and_then(|r| fs::canonicalize(r).ok());
        self.workspace_root = root;
        self.rules.clear();
        self.cached_content = None;
        self.loaded_once = false;
        self.last_stat_at = None;
        self.refresh_now();
    }

    /// Re-checks `.ghosttabignore` content at most once per `STAT_POLL_INTERVAL`.
    /// Returns `true` if the active rule set changed.
    pub fn refresh_if_needed(&mut self) -> bool {
        if self.workspace_root.is_none() {
            return false;
        }
        if self
            .last_stat_at
            .is_some_and(|t| t.elapsed() < STAT_POLL_INTERVAL)
        {
            return false;
        }
        self.refresh_now()
    }

    /// Re-reads `.ghosttabignore` and compares contents directly (avoiding filesystem mtime
    /// granularity races across platforms). Returns `true` if the active rule set changed.
    pub fn refresh_now(&mut self) -> bool {
        self.last_stat_at = Some(Instant::now());
        let Some(ref root) = self.workspace_root else {
            let changed = !self.rules.is_empty();
            self.rules.clear();
            self.cached_content = None;
            self.loaded_once = false;
            return changed;
        };
        let ignore_path = root.join(IGNORE_FILE_NAME);
        let Ok(meta) = fs::metadata(&ignore_path) else {
            let changed = !self.rules.is_empty();
            self.rules.clear();
            self.cached_content = None;
            self.loaded_once = true;
            return changed;
        };
        if !meta.is_file() || meta.len() > MAX_IGNORE_FILE_BYTES {
            return false;
        }
        let Ok(text) = fs::read_to_string(&ignore_path) else {
            return false;
        };
        if self.loaded_once && self.cached_content.as_deref() == Some(text.as_str()) {
            return false;
        }
        let new_rules = parse_ignore_rules(&text);
        let changed = self.loaded_once && new_rules != self.rules;
        self.rules = new_rules;
        self.cached_content = Some(text);
        self.loaded_once = true;
        changed
    }

    pub fn is_sensitive(&mut self, path: &Path) -> bool {
        self.refresh_if_needed();
        self.is_sensitive_cached(path)
    }

    pub fn is_sensitive_cached(&self, path: &Path) -> bool {
        let mut sensitive = is_sensitive_path(path);
        if self.rules.is_empty() {
            return sensitive;
        }
        let rel_lower = self
            .relative_posix_path(path)
            .map(|r| r.to_ascii_lowercase());
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        for rule in &self.rules {
            if rule_matches(rule, rel_lower.as_deref(), &file_name) {
                sensitive = !rule.negated;
            }
        }
        sensitive
    }

    fn relative_posix_path(&self, path: &Path) -> Option<String> {
        if let Some(ref root) = self.workspace_root {
            if let Ok(rel) = path.strip_prefix(root) {
                return Some(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        if let Some(ref canon_root) = self.canonical_root {
            if let Ok(rel) = path.strip_prefix(canon_root) {
                return Some(rel.to_string_lossy().replace('\\', "/"));
            }
            if let Ok(canon_path) = fs::canonicalize(path) {
                if let Ok(rel) = canon_path.strip_prefix(canon_root) {
                    return Some(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        None
    }
}

fn parse_ignore_rules(content: &str) -> Vec<IgnoreRule> {
    content
        .lines()
        .filter_map(|raw| {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(r) => (true, r.trim()),
                None => (false, line),
            };
            let normalized = rest.replace('\\', "/");
            let dir_only = normalized.ends_with('/');
            let trimmed_slash = normalized.trim_end_matches('/');
            let anchored_leading = trimmed_slash.starts_with('/');
            let pattern = trimmed_slash.trim_start_matches('/').to_ascii_lowercase();
            if pattern.is_empty() {
                return None;
            }
            let path_anchored = anchored_leading || pattern.contains('/');
            Some(IgnoreRule {
                negated,
                dir_only,
                path_anchored,
                pattern,
            })
        })
        .collect()
}

fn rule_matches(rule: &IgnoreRule, rel_lower: Option<&str>, file_name_lower: &str) -> bool {
    if rule.dir_only {
        let Some(rel) = rel_lower else {
            return false;
        };
        if rule.path_anchored {
            return rel
                .char_indices()
                .any(|(i, c)| c == '/' && glob_match(&rule.pattern, &rel[..i], true));
        }
        let mut parts = rel.rsplit('/');
        let _file = parts.next();
        return parts.any(|seg| glob_match(&rule.pattern, seg, false));
    }
    if rule.path_anchored {
        return rel_lower.is_some_and(|rel| glob_match(&rule.pattern, rel, true));
    }
    glob_match(&rule.pattern, file_name_lower, false)
        || rel_lower.is_some_and(|rel| {
            rel.split('/')
                .any(|seg| glob_match(&rule.pattern, seg, false))
        })
}

/// Iterative glob matcher supporting `*`, `**`, and `?`.
/// When `path_mode` is `true`, single `*` does not cross `/` while `**` matches across `/`.
fn glob_match(pattern: &str, text: &str, path_mode: bool) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (pn, tn) = (p.len(), t.len());
    let mut rows = vec![vec![false; tn + 1]; pn + 1];
    rows[pn][tn] = true;
    for pi in (0..pn).rev() {
        let is_double = p[pi] == '*' && pi + 1 < pn && p[pi + 1] == '*';
        for ti in (0..=tn).rev() {
            rows[pi][ti] = if is_double {
                rows[pi + 2][ti]
                    || (pi + 2 < pn && p[pi + 2] == '/' && rows[pi + 3][ti])
                    || (ti < tn && rows[pi][ti + 1])
            } else if p[pi] == '*' {
                rows[pi + 1][ti] || (ti < tn && (!path_mode || t[ti] != '/') && rows[pi][ti + 1])
            } else {
                ti < tn
                    && ((p[pi] == '?' && (!path_mode || t[ti] != '/')) || p[pi] == t[ti])
                    && rows[pi + 1][ti + 1]
            };
        }
    }
    rows[0][0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ghost_tab_ignore_{label}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn evaluates_builtin_and_project_ghosttabignore_rules_with_negation() {
        let root = make_temp_dir("rules");
        fs::write(
            root.join(IGNORE_FILE_NAME),
            "\
# Project custom sensitive rules
*.internal.ts
config/prod/
src/**/private_*.rs
!config/secrets.yaml
",
        )
        .unwrap();

        let mut matcher = SensitiveMatcher::new(Some(root.clone()));

        assert!(matcher.is_sensitive(&root.join(".env.local")));
        assert!(matcher.is_sensitive(&root.join("src/billing.internal.ts")));
        assert!(matcher.is_sensitive(&root.join("config/prod/db.toml")));
        assert!(!matcher.is_sensitive(&root.join("config/dev/db.toml")));
        assert!(matcher.is_sensitive(&root.join("src/private_keys.rs")));
        assert!(matcher.is_sensitive(&root.join("src/auth/v2/private_token.rs")));
        // `!` negation overrides built-in sensitive config rule.
        assert!(!matcher.is_sensitive(&root.join("config/secrets.yaml")));
        assert!(!matcher.is_sensitive(&root.join("src/main.rs")));

        // Updating `.ghosttabignore` (including same-length edits and comment-only edits)
        // is detected accurately by content comparison without relying on mtime.
        fs::write(root.join(IGNORE_FILE_NAME), "*.secret.rs\n").unwrap();
        assert!(matcher.refresh_now());
        assert!(matcher.is_sensitive_cached(&root.join("src/token.secret.rs")));
        assert!(!matcher.is_sensitive_cached(&root.join("src/billing.internal.ts")));

        fs::write(root.join(IGNORE_FILE_NAME), "*.tokens.rs\n").unwrap();
        assert!(matcher.refresh_now());
        assert!(matcher.is_sensitive_cached(&root.join("src/auth.tokens.rs")));
        assert!(!matcher.is_sensitive_cached(&root.join("src/token.secret.rs")));

        fs::write(root.join(IGNORE_FILE_NAME), "# comment\n*.tokens.rs\n").unwrap();
        assert!(!matcher.refresh_now());

        let _ = fs::remove_dir_all(&root);
    }
}
