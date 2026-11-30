//! Small helpers shared across modules.

use serde_json::Value;

/// Truncate `s` on a UTF-8 boundary to at most `max_bytes` bytes, marking the cut with a suffix
/// when there is room for it.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    const SUFFIX: &str = "\n... [truncated]\n";
    let floor = |mut end: usize| {
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        end
    };
    if max_bytes <= SUFFIX.len() {
        return s[..floor(max_bytes)].to_string();
    }
    format!("{}{SUFFIX}", &s[..floor(max_bytes - SUFFIX.len())])
}

/// Memory scope from RPC args: explicit `scope`, else `repo:<repo_id>`, else None.
pub fn scope_arg(args: &Value) -> Option<String> {
    let nonempty = |k: &str| args[k].as_str().filter(|s| !s.is_empty());
    nonempty("scope").map(str::to_string).or_else(|| nonempty("repo_id").map(|r| format!("repo:{r}")))
}

/// Like [`scope_arg`], falling back to the global scope.
pub fn scope_or_global(args: &Value) -> String {
    scope_arg(args).unwrap_or_else(|| "global".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn truncate_keeps_char_boundaries_and_budget() {
        let s = "é".repeat(100);
        for max in [0, 1, 5, 17, 18, 19, 50, 199, 200, 1000] {
            let t = truncate_utf8(&s, max);
            assert!(t.len() <= max, "{max}: {}", t.len());
        }
        assert_eq!(truncate_utf8("short", 10), "short");
        assert!(truncate_utf8(&s, 50).ends_with("... [truncated]\n"));
    }

    #[test]
    fn scope_prefers_explicit_then_repo_then_global() {
        assert_eq!(scope_arg(&json!({"scope": "user", "repo_id": "r"})).as_deref(), Some("user"));
        assert_eq!(scope_arg(&json!({"scope": "", "repo_id": "r"})).as_deref(), Some("repo:r"));
        assert_eq!(scope_arg(&json!({"repo_id": ""})), None);
        assert_eq!(scope_or_global(&json!({})), "global");
    }
}
