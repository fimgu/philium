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

    #[cfg(unix)]
    #[test]
    fn agent_processes_run_below_the_person() {
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        lower_priority(Some(child.id()), 10);
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, child.id() as libc::id_t) };
        let base = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(nice, (base + 10).min(20));
        // 0 leaves it alone.
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        lower_priority(Some(child.id()), 0);
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, child.id() as libc::id_t) };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(nice, base);
    }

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

/// Run an agent process below the person's own apps. Children forked after this inherit the
/// value, so the builds and tests an agent starts yield the CPU to the UI and to the person.
/// `nice` is the `agents.nice` setting (0 turns it off). Never raises priority.
pub fn lower_priority(pid: Option<u32>, nice: i32) {
    #[cfg(unix)]
    if let Some(pid) = pid.filter(|_| nice > 0) {
        // SAFETY: plain syscall on a pid we just spawned; failure only leaves the default.
        unsafe {
            let current = libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t);
            libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, (current + nice).min(20));
        }
    }
    #[cfg(not(unix))]
    let _ = (pid, nice);
}

/// The configured priority drop for agent processes.
pub fn agent_nice(ctx: &crate::ctx::Ctx) -> i32 {
    ctx.setting("agents.nice", "10").trim().parse().unwrap_or(10).clamp(0, 20)
}
