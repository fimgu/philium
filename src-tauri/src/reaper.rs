//! Ledger and reaper RPC: ledger {agent_id?,state?}, proposals, approve {ids}, dismiss {ids},
//! sweep_now, orphans. Events: reaper:proposals, reaper:changed. All destruction is audited.
//! register/release are synchronous for resource creators. Register intent BEFORE creation.
//! Process metadata must carry pid (and optionally pgid); process identity is captured at registration.
use crate::{
    ctx::Ctx,
    db::{new_id, now},
};
use rusqlite::params;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
static REAP_QUEUE: Mutex<()> = Mutex::new(());
const HOUR: i64 = 3_600_000;
/// 100 ms polls after SIGTERM before SIGKILL (5 s; shortened in tests).
const TERM_GRACE_POLLS: u32 = if cfg!(test) { 10 } else { 50 };
/// 100 ms polls for a stopped agent's command to exit on its own (3 s; shortened in tests).
const EXIT_GRACE_POLLS: u32 = if cfg!(test) { 10 } else { 30 };

fn schema(ctx: &Arc<Ctx>) -> Result<(), String> {
    ctx.db.with(|c|c.execute_batch("CREATE TABLE IF NOT EXISTS teardown_proposals (id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, reason TEXT NOT NULL, unsaved INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'pending', created_at INTEGER NOT NULL); CREATE UNIQUE INDEX IF NOT EXISTS proposal_pending ON teardown_proposals(resource_id) WHERE state='pending';"))
}
pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    schema(ctx)?;
    // A second profile must never adopt or sweep the installed app's resources.
    if crate::pilot::active() { return Ok(()); }
    let weak = Arc::downgrade(ctx);
    std::thread::Builder::new()
        .name("philium-reaper".into())
        .spawn(move || {
            if let Some(ctx) = weak.upgrade() {
                let stale = reap_stale_processes(&ctx);
                if !stale["removed"].as_array().map_or(true, |a| a.is_empty())
                    || !stale["errors"].as_array().map_or(true, |a| a.is_empty())
                {
                    ctx.log_event("reaper:stale_processes", None, &stale);
                }
            }
            std::thread::sleep(Duration::from_secs(15));
            let mut tick = 0u64;
            loop {
                let Some(ctx) = weak.upgrade() else { break };
                if tick % 3 == 0 {
                    if let Err(e) = reconcile(&ctx) {
                        ctx.log_event("reaper:reconcile_error", None, &json!({"error":e}));
                    }
                }
                if let Err(e) = sweep(&ctx) {
                    ctx.log_event("reaper:error", None, &json!({"error":e}));
                }
                drop(ctx);
                tick = tick.wrapping_add(1);
                std::thread::sleep(Duration::from_secs(300));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}
fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve a CLI binary across `PATH` plus common macOS GUI app-bundle locations
/// (`~/.orbstack/bin`, `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`).
fn resolve_bin(prog: &str) -> Option<PathBuf> {
    if prog.is_empty() {
        return None;
    }
    if prog.contains('/') || prog.contains(std::path::MAIN_SEPARATOR) {
        let p = PathBuf::from(prog);
        return is_executable(&p).then_some(p);
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(prog);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cand = PathBuf::from(home).join(".orbstack/bin").join(prog);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        let cand = Path::new(dir).join(prog);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

fn command(program: &str, args: &[&str]) -> Result<String, String> {
    let bin = resolve_bin(program)
        .ok_or_else(|| format!("{program}: No such file or directory"))?;
    let o = Command::new(&bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !o.status.success() {
        return Err(format!(
            "{program}: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().into())
}
fn identity(pid: i64) -> Option<String> {
    if pid <= 1 {
        return None;
    }
    command("ps", &["-p", &pid.to_string(), "-o", "lstart="])
        .ok()
        .filter(|s| !s.is_empty())
}
pub fn register(
    ctx: &Arc<Ctx>,
    agent_id: Option<&str>,
    kind: &str,
    handle: &str,
    mut meta: Value,
) -> String {
    let id = new_id();
    if !meta.is_object() {
        meta = json!({"value":meta});
    }
    if let Some(agent) = agent_id {
        if let Ok(rows) = ctx.db.query("SELECT name FROM agents WHERE id=?1", [agent]) {
            if let Some(name) = rows.first().and_then(|r| r["name"].as_str()) {
                meta["agent_name"] = json!(name);
            }
        }
    }
    if kind == "process" || kind == "terminal" {
        let pid = meta["pid"].as_i64().or_else(|| handle.parse().ok());
        if let Some(pid) = pid {
            meta["pid"] = json!(pid);
            if let Some(start) = identity(pid) {
                meta["process_identity"] = json!(start);
            }
        }
    }
    // Signature cannot return an error: fail closed rather than create an untracked resource.
    if let Err(e) = ctx.db.exec("INSERT INTO resources(id,agent_id,kind,handle,meta,created_at,repo_id) VALUES(?1,?2,?3,?4,?5,?6,COALESCE(?7,(SELECT repo_id FROM agents WHERE id=?2)))",params![id,agent_id,kind,handle,meta.to_string(),now(),meta["repo_id"].as_str()]) {
        // Never panic in a request path. The row is missing, so the orphan
        // scan (worktrees/containers) or startup reconcile picks it up later.
        eprintln!("philium: resource registration failed: {e}");
        ctx.log_event("reaper:register_error", agent_id, &json!({"kind":kind,"handle":handle,"error":e}));
    }
    ctx.log_event(
        "reaper:register",
        agent_id,
        &json!({"id":id,"kind":kind,"handle":handle}),
    );
    ctx.emit("reaper:changed", json!({"id":id}));
    id
}
pub fn release(ctx: &Arc<Ctx>, id: &str) {
    if let Err(e) = ctx.db.exec(
        "UPDATE resources SET state='released',released_at=?1 WHERE id=?2",
        params![now(), id],
    ) {
        ctx.log_event("reaper:error", None, &json!({"id":id,"error":e}));
        return;
    }
    let _ = ctx.db.exec(
        "UPDATE teardown_proposals SET state='released' WHERE resource_id=?1 AND state='pending'",
        [id],
    );
    ctx.log_event("reaper:release", None, &json!({"id":id}));
    ctx.emit("reaper:changed", json!({"id":id}));
}
#[derive(Debug, PartialEq)]
enum Decision {
    Keep,
    Ask(&'static str),
    Remove(&'static str),
}
/// Pure policy. `explicit` means agent teardown, not approval to discard unsaved work.
fn policy(
    kind: &str,
    state: Option<&str>,
    age: i64,
    idle: i64,
    idle_hours: i64,
    failed_hours: i64,
    auto: bool,
    unsaved: bool,
    explicit: bool,
    quit: bool,
    colima_allowed: bool,
) -> Decision {
    if quit && matches!(kind, "container" | "kind_cluster" | "colima") {
        return Decision::Keep;
    }
    if kind == "colima" && !colima_allowed {
        return Decision::Keep;
    }
    let work = kind == "worktree";
    if work && matches!(state, Some("review" | "finishing" | "waiting_review")) {
        return Decision::Keep;
    }
    if work && matches!(state, Some("failed" | "stopped")) && age < failed_hours * HOUR {
        return Decision::Keep;
    }
    let terminal = matches!(
        state,
        Some(
            "done"
                | "failed"
                | "stopped"
                | "tearing_down"
                | "review"
                | "finishing"
                | "waiting_review"
        )
    );
    let due = explicit || state.is_none() || terminal || idle >= idle_hours * HOUR;
    if !due {
        return Decision::Keep;
    }
    // Native leases and fixtures hold no work of their own: they always end with their agent
    // (docs/NATIVE-E2E.md), so a test machine or test database is never left held.
    if kind.starts_with("native_") {
        let ended = matches!(state, Some("done" | "failed" | "stopped" | "tearing_down"));
        return if explicit || state.is_none() || ended {
            Decision::Remove(if state.is_none() { "Owning agent no longer exists" } else { "Agent teardown" })
        } else {
            // The lease's own timeout ends it otherwise.
            Decision::Keep
        };
    }
    let reason = if unsaved {
        "Unsaved or unmerged work requires confirmation"
    } else if state.is_none() {
        "Owning agent no longer exists"
    } else if terminal || explicit {
        "Agent teardown"
    } else {
        "Idle timeout"
    };
    if unsaved || !auto {
        Decision::Ask(reason)
    } else {
        Decision::Remove(reason)
    }
}
fn setting_hours(ctx: &Arc<Ctx>, key: &str, default: i64) -> i64 {
    ctx.setting(key, &default.to_string())
        .parse::<i64>()
        .unwrap_or(default)
        .clamp(1, 24 * 365)
}
fn meta(r: &Value) -> Value {
    r["meta"]
        .as_str()
        .and_then(|v| serde_json::from_str(v).ok())
        .unwrap_or_else(|| json!({}))
}
fn strval<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v[key]
        .as_str()
        .ok_or_else(|| format!("Missing resource {key}"))
}
fn rows(ctx: &Arc<Ctx>, agent: Option<&str>, state: Option<&str>) -> Result<Vec<Value>, String> {
    ctx.db.query("SELECT r.*,COALESCE(a.name,json_extract(r.meta,'$.agent_name')) AS agent_name,a.state AS agent_state,a.last_active_at,COALESCE(r.repo_id,a.repo_id) AS repo_id FROM resources r LEFT JOIN agents a ON a.id=r.agent_id WHERE (?1 IS NULL OR r.agent_id=?1) AND (?2 IS NULL OR r.state=?2) ORDER BY CASE r.kind WHEN 'process' THEN 0 WHEN 'terminal' THEN 0 WHEN 'port' THEN 9 WHEN 'colima' THEN 10 ELSE 1 END,r.created_at",params![agent,state])
}
fn unsaved(ctx: &Arc<Ctx>, r: &Value) -> bool {
    if r["kind"] != "worktree" {
        return false;
    }
    let m = meta(r);
    let id = m["worktree_id"].as_str().map(str::to_owned).or_else(|| {
        ctx.db
            .query(
                "SELECT id FROM worktrees WHERE path=?1",
                [r["handle"].as_str().unwrap_or("")],
            )
            .ok()?
            .first()?["id"]
            .as_str()
            .map(str::to_owned)
    });
    id.and_then(|id| crate::workspace::worktree_status(ctx, &id).ok())
        .map(|s| s["unsaved"].as_bool().unwrap_or(true))
        .unwrap_or(true)
}
fn propose(ctx: &Arc<Ctx>, r: &Value, reason: &str, unsaved: bool) -> Result<Value, String> {
    let rid = strval(r, "id")?;
    ctx.db.exec("INSERT OR IGNORE INTO teardown_proposals(id,resource_id,reason,unsaved,created_at) VALUES(?1,?2,?3,?4,?5)",params![new_id(),rid,reason,unsaved,now()])?;
    let p=ctx.db.query("SELECT p.*,r.kind,r.handle,r.agent_id FROM teardown_proposals p JOIN resources r ON r.id=p.resource_id WHERE p.resource_id=?1 AND p.state='pending'",[rid])?.into_iter().next().ok_or("Proposal was not recorded")?;
    ctx.emit("reaper:proposals", json!([p.clone()]));
    Ok(p)
}
fn safe_child(path: &Path, root: &Path) -> Result<(), String> {
    let p = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    if p == root || !p.starts_with(root) {
        return Err("Refusing deletion outside the owned directory".into());
    }
    if std::fs::symlink_metadata(path)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("Refusing a symlink resource".into());
    }
    Ok(())
}
fn group_alive(group: i64) -> Result<bool, String> {
    Ok(command("ps", &["-axo", "pgid=,stat="])?
        .lines()
        .any(|line| {
            let mut cols = line.split_whitespace();
            cols.next().and_then(|s| s.parse::<i64>().ok()) == Some(group)
                && !cols.next().unwrap_or("Z").starts_with('Z')
        }))
}
fn stop_process(r: &Value) -> Result<(), String> {
    let m = meta(r);
    let pid = m["pid"]
        .as_i64()
        .or_else(|| r["handle"].as_str()?.parse().ok())
        .ok_or("Missing process PID")?;
    if pid <= 1 || pid == std::process::id() as i64 {
        return Err("Refusing unsafe PID".into());
    }
    let Some(current) = identity(pid) else {
        if let Some(group) = m["pgid"].as_i64() {
            if group_alive(group)? {
                return Err("Process leader is gone but its group is still live. Ownership must be recovered before signalling".into());
            }
        }
        return Ok(());
    };
    let expected = m["process_identity"]
        .as_str()
        .ok_or("Process identity unavailable, refusing to signal a potentially reused PID")?;
    if expected != current {
        return Err("PID identity changed, refusing signal".into());
    }
    let target = if let Some(group) = m["pgid"].as_i64() {
        if group != pid {
            return Err("Only a recorded process-group leader may be signalled".into());
        }
        let actual = command("ps", &["-p", &pid.to_string(), "-o", "pgid="])?;
        if actual.trim() != group.to_string() {
            return Err("Process group changed".into());
        }
        format!("-{group}")
    } else {
        pid.to_string()
    };
    command("kill", &["-TERM", "--", &target])?;
    for _ in 0..TERM_GRACE_POLLS {
        let live = if let Some(group) = m["pgid"].as_i64() {
            group_alive(group)?
        } else {
            identity(pid).as_deref() == Some(expected)
        };
        if !live {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let live = if let Some(group) = m["pgid"].as_i64() {
        group_alive(group)?
    } else {
        identity(pid).as_deref() == Some(expected)
    };
    if live {
        command("kill", &["-KILL", "--", &target])?;
    }
    Ok(())
}
fn destroy(ctx: &Arc<Ctx>, r: &Value, force: bool) -> Result<(), String> {
    let kind = strval(r, "kind")?;
    let handle = strval(r, "handle")?;
    let m = meta(r);
    match kind {
        "worktree" => {
            let id = m["worktree_id"].as_str().map(str::to_owned).or_else(|| {
                ctx.db
                    .query("SELECT id FROM worktrees WHERE path=?1", [handle])
                    .ok()?
                    .first()?["id"]
                    .as_str()
                    .map(str::to_owned)
            });
            if let Some(id) = id {
                crate::workspace::remove_worktree(ctx, &id, force)?;
            } else {
                return Err("Unregistered worktree requires recovery before removal, never raw directory deletion".into());
            }
        }
        "scratch_dir" | "tmpdir" => {
            let p = Path::new(handle);
            if p.exists() {
                safe_child(p, &ctx.data_dir.join("agents"))?;
                let owner = r["agent_name"]
                    .as_str()
                    .or(m["agent_name"].as_str())
                    .ok_or("Scratch owner name missing")?;
                if !owner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err("Invalid scratch owner".into());
                }
                let owner_dir =
                    std::fs::canonicalize(ctx.agent_dir(owner)).map_err(|e| e.to_string())?;
                if !std::fs::canonicalize(p)
                    .map_err(|e| e.to_string())?
                    .starts_with(&owner_dir)
                {
                    return Err("Scratch directory does not belong to this agent".into());
                }
                std::fs::remove_dir_all(p).map_err(|e| e.to_string())?;
            }
        }
        "process" | "terminal" => stop_process(r)?,
        "port" | "port_block" => {
            let active=ctx.db.query("SELECT id FROM resources WHERE agent_id=?1 AND kind IN ('process','terminal') AND state!='released'",params![r["agent_id"].as_str()])?;
            if !active.is_empty() {
                return Err("Owning processes must be removed before releasing ports".into());
            }
        }
        "container" => {
            if handle.starts_with('-') {
                return Err("Invalid container handle".into());
            }
            let owner = r["agent_id"]
                .as_str()
                .or(m["owner_label"].as_str())
                .ok_or("Container owner missing")?;
            let inspected = command(
                "docker",
                &[
                    "inspect",
                    "--format",
                    "{{ index .Config.Labels \"philium.agent\" }}",
                    handle,
                ],
            )?;
            let name = r["agent_name"]
                .as_str()
                .or(m["agent_name"].as_str())
                .unwrap_or(owner);
            if inspected != owner && inspected != name {
                return Err("Container ownership label does not match ledger".into());
            }
            command("docker", &["rm", "-f", handle])?;
        }
        "kind_cluster" => {
            if m["orphan"] == true
                && m["observed_handle"] == handle
                && handle.starts_with("philium-")
            {
                command("kind", &["delete", "cluster", "--name", handle])?;
                return Ok(());
            }
            let owner = r["agent_name"]
                .as_str()
                .or(m["agent_name"].as_str())
                .or(r["agent_id"].as_str())
                .ok_or("Missing cluster owner")?;
            if !handle.starts_with(&format!("philium-{owner}-")) {
                return Err("Cluster ownership prefix does not match".into());
            }
            command("kind", &["delete", "cluster", "--name", handle])?;
        }
        "k8s_pod" => {
            crate::k8s_exec::delete_pod_by_handle(ctx, handle, m["namespace"].as_str())?;
        }
        // Native E2E was removed (issue #5): old rows only need forgetting.
        "native_lease" | "native_fixture" | "native_vm" => {}
        "colima" => {
            if m["started_by_philium"] != true
                || ctx.setting("teardown.stop_colima", "false") != "true"
            {
                return Err("Colima is shared and was not authorized to stop".into());
            }
            let users = ctx.db.query(
                "SELECT id FROM agents WHERE state NOT IN ('done','failed','stopped')",
                [],
            )?;
            if !users.is_empty() {
                return Err("Colima is still in use".into());
            }
            command("colima", &["stop"])?;
        }
        _ => return Err(format!("No safe teardown handler for {kind}")),
    }
    Ok(())
}
fn remove(ctx: &Arc<Ctx>, r: &Value, force: bool) -> Result<Value, String> {
    let id = strval(r, "id")?;
    match destroy(ctx, r, force) {
        Ok(()) => {
            release(ctx, id);
            ctx.log_event(
                "reaper:removed",
                r["agent_id"].as_str(),
                &json!({"id":id,"kind":r["kind"],"handle":r["handle"],"force":force}),
            );
            Ok(json!({"id":id,"state":"released"}))
        }
        Err(e) => {
            ctx.db
                .exec("UPDATE resources SET state='leaked' WHERE id=?1", [id])?;
            ctx.emit("reaper:changed", json!({"id":id}));
            ctx.log_event(
                "reaper:leaked",
                r["agent_id"].as_str(),
                &json!({"id":id,"error":e}),
            );
            Err(e)
        }
    }
}
fn process_rows(
    ctx: &Arc<Ctx>,
    resources: Vec<Value>,
    explicit: bool,
    force: bool,
) -> Result<Value, String> {
    let auto = ctx.setting("teardown.mode", "ask") == "auto";
    let idle_hours = setting_hours(ctx, "teardown.idle_hours", 4);
    let failed_hours = setting_hours(ctx, "teardown.failed_hours", 24);
    let mut removed = Vec::new();
    let mut proposals = Vec::new();
    let mut kept = Vec::new();
    let mut errors = Vec::new();
    let mut left = Vec::new();
    for r in resources {
        if !explicit && !ctx.db.query("SELECT id FROM teardown_proposals WHERE resource_id=?1 AND state='dismissed' AND created_at>?2",params![strval(&r,"id")?,now()-24*HOUR])?.is_empty() {
            kept.push(r["id"].clone()); continue;
        }
        let m = meta(&r);
        // A manually created workspace has no agent by design, not a missing owner.
        let state = r["agent_state"].as_str().or_else(|| {
            if r["agent_id"].is_null() && !m["orphan"].as_bool().unwrap_or(false) {
                Some("running")
            } else {
                None
            }
        });
        let last = r["last_active_at"]
            .as_i64()
            .unwrap_or(0)
            .max(r["created_at"].as_i64().unwrap_or(now()))
            .max(m["last_active_at"].as_i64().unwrap_or(0));
        let age = now() - last;
        let dirty = unsaved(ctx, &r);
        let colima = m["started_by_philium"] == true
            && ctx.setting("teardown.stop_colima", "false") == "true"
            && ctx
                .db
                .query(
                    "SELECT id FROM agents WHERE state NOT IN ('done','failed','stopped')",
                    [],
                )?
                .is_empty();
        let decision = policy(
            strval(&r, "kind")?,
            state,
            age,
            age,
            idle_hours,
            failed_hours,
            auto,
            dirty,
            explicit,
            false,
            colima,
        );
        // Explicit force is a user-confirmed discard. It does not defeat shared runtime ownership checks.
        let decision = if force && explicit && r["kind"] != "colima" {
            Decision::Remove("Explicitly confirmed teardown")
        } else {
            decision
        };
        match decision {
            Decision::Keep => kept.push(r["id"].clone()),
            Decision::Ask(reason) => proposals.push(propose(ctx, &r, reason, dirty)?),
            Decision::Remove(_) => match remove(ctx, &r, force && explicit) {
                Ok(v) => removed.push(v),
                // What an agent noted down itself (often free text, no PID) may be impossible to
                // tear down safely. Once the person confirms, stop tracking it instead of blocking
                // the agent's removal forever. Nothing is signalled; it is reported as left behind.
                Err(e) if force && explicit && m["by"] == "agent" => {
                    if let Some(id) = r["id"].as_str() {
                        release(ctx, id);
                    }
                    left.push(json!({"id":r["id"],"handle":r["handle"],"note":m["note"],"error":e}));
                }
                Err(e) => errors.push(json!({"id":r["id"],"handle":r["handle"],"error":e})),
            },
        }
    }
    let reason = if !errors.is_empty() {
        format!(
            "Philium could not clean up: {}.",
            errors.iter().map(|e| format!("{} ({})", e["handle"].as_str().unwrap_or("?"), e["error"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("; ")
        )
    } else if !proposals.is_empty() {
        let dirty = proposals.iter().any(|p| p["unsaved"] == true || p["unsaved"] == 1);
        let what: Vec<String> = proposals.iter().filter_map(|p| p["handle"].as_str().map(str::to_string)).collect();
        format!(
            "{}It left behind: {}.",
            if dirty { "Its folder has changes that were never committed. " } else { "" },
            if what.is_empty() { "files and processes Philium tracks".to_string() } else { what.join("; ") }
        )
    } else if !kept.is_empty() {
        "Some of what it created is still in use.".to_string()
    } else {
        String::new()
    };
    Ok(
        json!({"needs_confirmation":!proposals.is_empty() || !kept.is_empty() || !errors.is_empty(),"reason":reason,"removed":removed,"proposals":proposals,"kept":kept,"errors":errors,"left":left}),
    )
}
pub fn teardown_agent(ctx: &Arc<Ctx>, agent_id: &str, force: bool) -> Result<Value, String> {
    let _q = REAP_QUEUE.lock().map_err(|e| e.to_string())?;
    // Recover legacy scratch creation into the ledger before teardown.
    if let Some(a) = ctx
        .db
        .query("SELECT name FROM agents WHERE id=?1", [agent_id])?
        .first()
    {
        if let Some(name) = a["name"].as_str() {
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
            {
                let p = ctx.agent_dir(name).join("scratch");
                if p.exists() && ctx.db.query("SELECT id FROM resources WHERE kind='scratch_dir' AND handle=?1 AND state!='released'",[p.to_string_lossy().as_ref()])?.is_empty(){register(ctx,Some(agent_id),"scratch_dir",&p.to_string_lossy(),json!({"agent_name":name}));}
            }
        }
    }
    let mut list: Vec<Value> = rows(ctx, Some(agent_id), None)?
        .into_iter()
        .filter(|r| r["state"] != "released")
        .collect();
    if crate::pilot::active() {
        // The Pilot removes only what lives inside its own profile: the agent's worktree,
        // scratch and port block. It never signals a recorded PID and never touches a
        // container, cluster or VM; those block the removal with a plain reason instead.
        let mut own = vec![];
        for r in list {
            let handle = r["handle"].as_str().unwrap_or("");
            match r["kind"].as_str() {
                Some("worktree" | "scratch_dir" | "tmpdir" | "port" | "port_block") => own.push(r),
                Some("process" | "terminal") => {
                    end_agent_process(&r)?;
                    if let Some(id) = r["id"].as_str() {
                        release(ctx, id);
                    }
                }
                Some(kind) => {
                    return Err(format!("This agent recorded a {kind} ({handle}). The Pilot does not remove host resources. Release it yourself, then remove the agent."));
                }
                None => {}
            }
        }
        list = own;
    }
    process_rows(ctx, list, true, force)
}
/// In the Pilot, a command an agent left running when the person removes the agent.
/// The agent was just stopped, so its commands are usually exiting: give them a few
/// seconds. One still running is stopped only when it is provably the same process
/// the agent started (its recorded identity); a PID now used by another program is
/// left alone and the record is simply closed.
fn end_agent_process(r: &Value) -> Result<(), String> {
    let m = meta(r);
    let Some(pid) = m["pid"].as_i64().or_else(|| r["handle"].as_str()?.trim().parse().ok()) else { return Ok(()) };
    if pid <= 1 || pid == std::process::id() as i64 {
        return Ok(());
    }
    for _ in 0..EXIT_GRACE_POLLS {
        if identity(pid).is_none() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    match (identity(pid), m["process_identity"].as_str()) {
        (None, _) => Ok(()),
        (Some(now), Some(then)) if now == then => stop_process(r).map_err(|e| {
            let what = m["command"].as_str().or_else(|| m["what"].as_str()).unwrap_or("a command");
            format!("{what} (process {pid}) that this agent started is still running and could not be stopped: {e}")
        }),
        // Another program has this PID now, or the start was never recorded with an identity.
        _ => Ok(()),
    }
}

/// Startup hook: stop processes a crashed previous run left behind. Identity
/// checks in `stop_process` make a reused PID safe (it is never signalled).
pub fn reap_stale_processes(ctx: &Arc<Ctx>) -> Value {
    let _q = REAP_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    let Ok(all) = rows(ctx, None, None) else { return json!({"removed":[],"errors":["ledger unreadable"]}) };
    for r in all.into_iter().filter(|r| r["state"] != "released" && matches!(r["kind"].as_str(), Some("process" | "terminal"))) {
        match remove(ctx, &r, false) {
            Ok(v) => removed.push(v),
            Err(e) => errors.push(json!({"id":r["id"],"error":e})),
        }
    }
    json!({"removed":removed,"errors":errors})
}
/// App lifecycle hook. Stop agent processes, never containers, clusters or worktrees.
pub fn shutdown(ctx: &Arc<Ctx>) -> Result<Value, String> {
    // Agents, terminals and desk already stop their own in-memory child handles.
    // A PID recorded before a restart is not proof of ownership.
    if crate::pilot::active() { return Ok(json!({"skipped":"pilot"})); }
    let _q = REAP_QUEUE.lock().map_err(|e| e.to_string())?;
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    for r in rows(ctx, None, None)?.into_iter().filter(|r| {
        r["state"] != "released" && matches!(r["kind"].as_str(), Some("process" | "terminal"))
    }) {
        match remove(ctx, &r, false) {
            Ok(v) => removed.push(v),
            Err(e) => errors.push(json!({"id":r["id"],"error":e})),
        }
    }
    Ok(json!({"removed":removed,"errors":errors,"containers":"kept","clusters":"kept"}))
}
fn sweep(ctx: &Arc<Ctx>) -> Result<Value, String> {
    let _q = REAP_QUEUE.lock().map_err(|e| e.to_string())?;
    process_rows(
        ctx,
        rows(ctx, None, None)?
            .into_iter()
            .filter(|r| r["state"] != "released")
            .collect(),
        false,
        false,
    )
}
fn reconcile(ctx: &Arc<Ctx>) -> Result<Value, String> {
    let _q = REAP_QUEUE.lock().map_err(|e| e.to_string())?;
    let scan = orphans(ctx)?;
    let mut recovered = Vec::new();
    for orphan in scan["resources"].as_array().ok_or("Invalid orphan scan")? {
        let kind = strval(orphan, "kind")?;
        let handle = strval(orphan, "handle")?;
        // Recheck after acquiring the reaper queue. Creators can register while scanning.
        if !ctx
            .db
            .query(
                "SELECT id FROM resources WHERE kind=?1 AND handle=?2 AND state!='released'",
                params![kind, handle],
            )?
            .is_empty()
        {
            continue;
        }
        let mut metadata = json!({"orphan":true,"observed_handle":handle});
        let mut agent = None;
        if kind == "worktree" {
            match crate::workspace::recover_worktree(ctx, Path::new(handle)) {
                Ok(id) => {
                    metadata["worktree_id"] = json!(id);
                    let w = ctx
                        .db
                        .query("SELECT agent_id FROM worktrees WHERE id=?1", [&id])?;
                    agent = w
                        .first()
                        .and_then(|r| r["agent_id"].as_str())
                        .map(str::to_owned);
                }
                Err(e) => {
                    ctx.log_event(
                        "reaper:orphan_unresolved",
                        None,
                        &json!({"handle":handle,"error":e}),
                    );
                    continue;
                }
            }
        } else if kind == "container" {
            let label = orphan["agent"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("Orphan has no ownership label")?;
            metadata["owner_label"] = json!(label);
            metadata["agent_name"] = json!(label);
            agent = ctx
                .db
                .query("SELECT id FROM agents WHERE id=?1 OR name=?1", [label])?
                .first()
                .and_then(|r| r["id"].as_str())
                .map(str::to_owned);
        } else if kind == "kind_cluster" {
            agent = ctx
                .db
                .query("SELECT id,name FROM agents ORDER BY length(name) DESC", [])?
                .iter()
                .find(|r| {
                    r["name"]
                        .as_str()
                        .map(|n| handle.starts_with(&format!("philium-{n}-")))
                        .unwrap_or(false)
                })
                .and_then(|r| r["id"].as_str())
                .map(str::to_owned);
        }
        recovered.push(register(ctx, agent.as_deref(), kind, handle, metadata));
    }
    ctx.log_event(
        "reaper:reconcile",
        None,
        &json!({"recovered":recovered,"errors":scan["errors"]}),
    );
    Ok(json!({"recovered":recovered,"errors":scan["errors"]}))
}
fn orphans(ctx: &Arc<Ctx>) -> Result<Value, String> {
    let ledger = rows(ctx, None, None)?;
    let known = |kind: &str, handle: &str| {
        ledger
            .iter()
            .any(|r| r["kind"] == kind && r["handle"] == handle && r["state"] != "released")
    };
    let mut found = Vec::new();
    let mut errors = Vec::new();
    let root = ctx.root.join("worktrees");
    // Philium's own spare checkout per repo, kept ready for the next agent: never an orphan.
    let standby = |p: &Path| p.file_name().is_some_and(|n| n == crate::workspace::STANDBY);
    if let Ok(repos) = std::fs::read_dir(&root) {
        for repo in repos.flatten() {
            if repo.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if let Ok(entries) = std::fs::read_dir(repo.path()) {
                    for e in entries.flatten() {
                        if e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                            && !standby(&e.path())
                            && !known("worktree", &e.path().to_string_lossy())
                        {
                            found.push(json!({"kind":"worktree","handle":e.path(),"unsaved":true,"action":"Inspect and recover registration before removing"}));
                        }
                    }
                }
            }
        }
    }
    let docker = resolve_bin("docker").is_some() && docker_up();
    if docker {
        match command(
            "docker",
            &[
                "ps",
                "-a",
                "--filter",
                "label=philium.agent",
                "--format",
                "{{.ID}}\t{{.Names}}\t{{.Label \"philium.agent\"}}",
            ],
        ) {
            Ok(s) => {
                for line in s.lines() {
                    let p = line.split('\t').collect::<Vec<_>>();
                    if let Some(id) = p.first() {
                        if !known("container", id)
                            && !p.get(1).map(|n| known("container", n)).unwrap_or(false)
                        {
                            found.push(json!({"kind":"container","handle":id,"name":p.get(1),"agent":p.get(2)}));
                        }
                    }
                }
            }
            Err(e) => errors.push(e),
        }
    }
    // kind lists clusters through Docker, so with Docker stopped it can only fail.
    if docker && resolve_bin("kind").is_some() {
        match command("kind", &["get", "clusters"]) {
            Ok(s) => {
                for name in s.lines().filter(|n| n.starts_with("philium-")) {
                    if !known("kind_cluster", name) {
                        found.push(json!({"kind":"kind_cluster","handle":name}));
                    }
                }
            }
            Err(e) => errors.push(e),
        }
    }
    // Registered Git worktrees can survive manual moves, so also compare Git's own registry.
    for r in ctx.db.query("SELECT * FROM repos", [])? {
        match crate::workspace::git(
            Path::new(strval(&r, "path")?),
            &["worktree", "list", "--porcelain"],
        ) {
            Ok(s) => {
                for line in s.lines().filter_map(|l| l.strip_prefix("worktree ")) {
                    if Path::new(line).starts_with(&root)
                        && !standby(Path::new(line))
                        && !known("worktree", line)
                        && !found.iter().any(|f| f["handle"] == line)
                    {
                        found.push(json!({"kind":"worktree","handle":line,"repo_id":r["id"],"unsaved":true}));
                    }
                }
            }
            Err(e) => errors.push(e),
        }
    }
    Ok(json!({"resources":found,"errors":errors}))
}
pub async fn call(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    let ctx = ctx.clone();
    let method = method.to_owned();
    tokio::task::spawn_blocking(move || dispatch(&ctx, &method, args))
        .await
        .map_err(|e| e.to_string())?
}
fn dispatch(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    match method {
        "ledger"=>{let mut r=rows(ctx,args["agent_id"].as_str(),args["state"].as_str())?;for item in &mut r{item["meta"]=meta(item);}Ok(json!(r))}
        "proposals"=>Ok(json!(ctx.db.query("SELECT p.*,r.kind,r.handle,r.agent_id,COALESCE(r.repo_id,a.repo_id) AS repo_id,COALESCE(a.name,json_extract(r.meta,'$.agent_name')) AS agent_name FROM teardown_proposals p JOIN resources r ON r.id=p.resource_id LEFT JOIN agents a ON a.id=r.agent_id WHERE p.state='pending' AND r.state!='released' ORDER BY p.created_at",[])?)),
        "approve"|"dismiss"=>{
            let _q=REAP_QUEUE.lock().map_err(|e|e.to_string())?;
            let ids=args["ids"].as_array().ok_or("ids must be an array")?;let mut results=Vec::new();
            for id in ids{let id=id.as_str().ok_or("Each proposal id must be text")?;let p=ctx.db.query("SELECT * FROM teardown_proposals WHERE id=?1 AND state='pending'",[id])?.into_iter().next().ok_or("Unknown pending proposal")?;
                if method=="dismiss"{ctx.db.exec("UPDATE teardown_proposals SET state='dismissed' WHERE id=?1",[id])?;ctx.log_event("reaper:dismiss",None,&json!({"id":id}));results.push(json!({"id":id,"state":"dismissed"}));continue;}
                let rid=strval(&p,"resource_id")?;let r=rows(ctx,None,None)?.into_iter().find(|r|r["id"]==rid && r["state"]!="released").ok_or("Resource is no longer live")?;
                // Approval is tied to the displayed snapshot. New unsaved work must ask again.
                if unsaved(ctx,&r) && p["unsaved"]!=1{ctx.db.exec("UPDATE teardown_proposals SET unsaved=1,reason='Work changed since proposal. Confirm unsaved work deletion' WHERE id=?1",[id])?;results.push(json!({"id":id,"needs_confirmation":true}));continue;}
                match remove(ctx,&r,true){Ok(v)=>{ctx.db.exec("UPDATE teardown_proposals SET state='approved' WHERE id=?1",[id])?;results.push(v)},Err(e)=>results.push(json!({"id":id,"error":e}))}
            }ctx.emit("reaper:proposals",json!({"changed":true}));Ok(json!(results))
        }
        "sweep_now"=>{ let scan=reconcile(ctx)?; let mut result=sweep(ctx)?; result["reconciliation"]=scan; Ok(result) },"orphans"=>orphans(ctx),
        // The person checked a leaked resource by hand (it is gone, or they will deal with it):
        // stop tracking it. Only leaked records qualify; nothing is signalled or deleted.
        "forget"=>{
            let _q=REAP_QUEUE.lock().map_err(|e|e.to_string())?;
            let ids=args["ids"].as_array().ok_or("ids must be an array")?;let mut forgot=Vec::new();
            for id in ids.iter().filter_map(Value::as_str){
                if ctx.db.exec("UPDATE resources SET state='released',released_at=?1 WHERE id=?2 AND state='leaked'",params![now(),id])?>0{
                    ctx.log_event("reaper:forget",None,&json!({"id":id}));forgot.push(id.to_string());
                }
            }
            if !forgot.is_empty(){ctx.emit("reaper:changed",json!({"ids":forgot}));}
            Ok(json!({"forgot":forgot}))
        },
        _=>Err(format!("reaper.{method}: unknown method"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_safety() {
        assert_eq!(
            policy(
                "worktree",
                Some("done"),
                0,
                0,
                4,
                24,
                true,
                true,
                true,
                false,
                false
            ),
            Decision::Ask("Unsaved or unmerged work requires confirmation")
        );
        assert_eq!(
            policy(
                "worktree",
                Some("failed"),
                23 * HOUR,
                23 * HOUR,
                4,
                24,
                true,
                false,
                true,
                false,
                false
            ),
            Decision::Keep
        );
        assert!(matches!(
            policy(
                "worktree",
                Some("failed"),
                25 * HOUR,
                25 * HOUR,
                4,
                24,
                true,
                false,
                false,
                false,
                false
            ),
            Decision::Remove(_)
        ));
        assert_eq!(
            policy(
                "worktree",
                Some("review"),
                99 * HOUR,
                99 * HOUR,
                4,
                24,
                true,
                false,
                true,
                false,
                false
            ),
            Decision::Keep
        );
        assert_eq!(
            policy(
                "container",
                Some("running"),
                0,
                0,
                4,
                24,
                true,
                false,
                true,
                true,
                false
            ),
            Decision::Keep
        );
        assert_eq!(
            policy(
                "colima",
                None,
                99 * HOUR,
                99 * HOUR,
                4,
                24,
                true,
                false,
                true,
                false,
                false
            ),
            Decision::Keep
        );
        assert_eq!(
            policy(
                "process",
                Some("running"),
                0,
                3 * HOUR,
                4,
                24,
                false,
                false,
                false,
                false,
                false
            ),
            Decision::Keep
        );
        assert!(matches!(
            policy(
                "process",
                Some("running"),
                0,
                4 * HOUR,
                4,
                24,
                false,
                false,
                false,
                false,
                false
            ),
            Decision::Ask(_)
        ));
    }
    #[test]
    fn ledger_proposals_and_approval() {
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let id = register(&ctx, None, "port", "42000", json!({"orphan":true}));
        assert_eq!(rows(&ctx, None, Some("live")).unwrap().len(), 1);
        let result = sweep(&ctx).unwrap();
        let pid = result["proposals"][0]["id"].as_str().unwrap();
        let approved = dispatch(&ctx, "approve", json!({"ids":[pid]})).unwrap();
        assert_eq!(approved[0]["state"], "released");
        assert!(rows(&ctx, None, Some("live")).unwrap().is_empty());
        release(&ctx, &id);
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn confirmed_removal_lets_go_of_agent_notes_it_cannot_tear_down() {
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES('a','e2e','m','stopped',0,0)", []).unwrap();
        // What agents really record: a free-text process with no PID and an `other` kind.
        let note = |n: &str| json!({ "agent_name": "e2e", "by": "agent", "note": n });
        register(&ctx, Some("a"), "process", "colima (default profile)", note("stop with colima stop"));
        register(&ctx, Some("a"), "other", "e2e-kind-5592", note("make deploy-down"));
        // Something Philium itself tracks stays protected even when forced.
        let own = register(&ctx, Some("a"), "other", "philium-owned", json!({ "agent_name": "e2e" }));
        let first = teardown_agent(&ctx, "a", false).unwrap();
        assert_eq!(first["needs_confirmation"], true);
        assert!(first["reason"].as_str().unwrap().contains("colima (default profile)"), "{}", first["reason"]);
        let forced = teardown_agent(&ctx, "a", true).unwrap();
        assert_eq!(forced["left"].as_array().unwrap().len(), 2, "the agent's own notes are let go and reported");
        assert_eq!(forced["errors"].as_array().unwrap().len(), 1, "{forced}");
        assert_eq!(forced["errors"][0]["id"], own.as_str());
        ctx.db.exec("DELETE FROM resources WHERE id=?1", [own.as_str()]).unwrap();
        let again = teardown_agent(&ctx, "a", true).unwrap();
        assert_eq!(again["needs_confirmation"], false, "nothing is left blocking removal: {again}");
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn forget_only_drops_leaked_records() {
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let leaked = register(&ctx, None, "process", "vite on :42103", json!({}));
        let live = register(&ctx, None, "process", "still running", json!({}));
        ctx.db.exec("UPDATE resources SET state='leaked' WHERE id=?1", [leaked.as_str()]).unwrap();
        let r = dispatch(&ctx, "forget", json!({"ids":[leaked, live]})).unwrap();
        assert_eq!(r["forgot"], json!([leaked]));
        let state = |id: &str| ctx.db.query("SELECT state FROM resources WHERE id=?1", [id]).unwrap()[0]["state"].clone();
        assert_eq!(state(&leaked), "released");
        assert_eq!(state(&live), "live", "a live resource is never forgotten");
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn scratch_guard_and_leak() {
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let p = ctx.root.parent().unwrap().join("user-data");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("precious"), "keep").unwrap();
        let id = register(
            &ctx,
            None,
            "scratch_dir",
            &p.to_string_lossy(),
            json!({"agent_name":"lion"}),
        );
        let r = rows(&ctx, None, None).unwrap().remove(0);
        assert!(remove(&ctx, &r, true).is_err());
        assert!(p.join("precious").exists());
        assert_eq!(rows(&ctx, None, Some("leaked")).unwrap()[0]["id"], id);
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn dismissed_proposals_do_not_reappear_on_next_sweep() {
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let id = register(&ctx, None, "port", "42000", json!({"orphan":true}));
        let plan = sweep(&ctx).unwrap();
        let pid = plan["proposals"][0]["id"].as_str().unwrap();
        dispatch(&ctx, "dismiss", json!({"ids":[pid]})).unwrap();
        let next = sweep(&ctx).unwrap();
        assert!(next["proposals"].as_array().unwrap().is_empty());
        assert_eq!(next["kept"][0], id);
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn the_spare_worktree_is_not_an_orphan_but_an_unknown_one_is() {
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let dir = ctx.root.join("worktrees").join("repo");
        std::fs::create_dir_all(dir.join(crate::workspace::STANDBY)).unwrap();
        std::fs::create_dir_all(dir.join("left-behind")).unwrap();
        let found: Vec<String> = orphans(&ctx).unwrap()["resources"].as_array().unwrap().iter().map(|r| r["handle"].as_str().unwrap().to_string()).collect();
        assert_eq!(found, vec![dir.join("left-behind").to_string_lossy().to_string()]);
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn manual_resources_are_not_immediately_orphaned() {
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        register(&ctx, None, "port", "42001", json!({}));
        let plan = sweep(&ctx).unwrap();
        assert_eq!(plan["kept"].as_array().unwrap().len(), 1);
        assert!(plan["proposals"].as_array().unwrap().is_empty());
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn shutdown_stops_owned_group_but_preserves_peer_and_containers() {
        use std::os::unix::process::CommandExt;
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let mut owned = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut peer = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = owned.id();
        register(
            &ctx,
            Some("gone"),
            "process",
            &pid.to_string(),
            json!({"pid":pid,"pgid":pid}),
        );
        let container = register(&ctx, None, "container", "never-contact-docker", json!({}));
        let result = shutdown(&ctx).unwrap();
        // Always clean up test-owned children, even if the assertion below fails.
        let _ = owned.kill();
        let owned_result = owned.wait().unwrap();
        let peer_live = peer.try_wait().unwrap().is_none();
        let _ = peer.kill();
        let _ = peer.wait();
        assert!(result["errors"].as_array().unwrap().is_empty(), "{result}");
        assert!(!owned_result.success());
        assert!(peer_live);
        assert_eq!(rows(&ctx, None, Some("live")).unwrap()[0]["id"], container);
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn startup_reaps_previous_run_processes_and_releases_dead_ones() {
        use std::os::unix::process::CommandExt;
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let mut leftover = Command::new("sleep").arg("60").process_group(0).spawn().unwrap();
        let pid = leftover.id();
        register(&ctx, Some("a"), "process", &pid.to_string(), json!({"pid":pid,"pgid":pid,"what":"hal"}));
        let mut dead = Command::new("true").spawn().unwrap();
        let dpid = dead.id();
        register(&ctx, Some("a"), "process", &dpid.to_string(), json!({"pid":dpid}));
        dead.wait().unwrap();
        let r = reap_stale_processes(&ctx);
        let st = leftover.try_wait().unwrap();
        let _ = leftover.kill();
        let _ = leftover.wait();
        assert!(st.is_some(), "leftover HAL killed: {r}");
        assert!(r["errors"].as_array().unwrap().is_empty(), "{r}");
        assert!(rows(&ctx, None, None).unwrap().iter().all(|r| r["state"] == "released"));
        let _ = std::fs::remove_dir_all(ctx.root.parent().unwrap());
    }
    #[cfg(unix)]
    #[test]
    fn removing_an_agent_ends_its_own_leftover_command_and_nothing_else() {
        let row = |pid: u32, ident: Option<String>| json!({ "handle": pid.to_string(), "meta": json!({ "pid": pid, "process_identity": ident, "command": "a dev server" }).to_string() });
        // Children are reaped as they exit, as the agent's runtime does for its own commands.
        let reaped = |mut c: std::process::Child| -> u32 {
            let id = c.id();
            std::thread::spawn(move || { let _ = c.wait(); });
            id
        };
        // The agent's own command, still running: stopped.
        let own = reaped(std::process::Command::new("sleep").arg("30").spawn().unwrap());
        let ident = identity(own as i64);
        assert!(end_agent_process(&row(own, ident)).is_ok());
        assert!(identity(own as i64).is_none(), "the agent's command is gone");
        // A command already exiting: no refusal, and nothing to signal.
        let quick = reaped(std::process::Command::new("sleep").arg("0.5").spawn().unwrap());
        let qi = identity(quick as i64);
        let t = std::time::Instant::now();
        assert!(end_agent_process(&row(quick, qi)).is_ok());
        assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
        // A PID another program holds now (identity differs): left alone.
        let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        assert!(end_agent_process(&row(other.id(), Some("Mon Jan  1 00:00:00 2001".into()))).is_ok());
        assert!(identity(other.id() as i64).is_some(), "another program's process is never signalled");
        let _ = other.kill();
        let _ = other.wait();
    }

    #[cfg(unix)]
    #[test]
    fn process_identity_guard_and_term_escalation() {
        use std::{
            io::{BufRead, BufReader},
            os::unix::process::{CommandExt, ExitStatusExt},
        };
        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; echo ready; while :; do sleep 1; done"])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let pid = child.id();
        let id = register(
            &ctx,
            None,
            "process",
            &pid.to_string(),
            json!({"pid":pid,"pgid":pid}),
        );
        let row = rows(&ctx, None, None).unwrap().remove(0);
        let mut stale = row.clone();
        let mut bad = meta(&stale);
        bad["process_identity"] = json!("not this process");
        stale["meta"] = json!(bad.to_string());
        assert!(stop_process(&stale).is_err());
        assert!(child.try_wait().unwrap().is_none());
        let started = std::time::Instant::now();
        let result = stop_process(&row);
        let _ = child.kill();
        let status = child.wait().unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert!(started.elapsed() >= Duration::from_millis(100 * TERM_GRACE_POLLS as u64));
        assert_eq!(status.signal(), Some(9));
        release(&ctx, &id);
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }

    #[test]
    fn resolve_bin_finds_standard_tools_and_handles_missing_binaries() {
        assert!(resolve_bin("sh").is_some());
        assert!(resolve_bin("ps").is_some());
        assert!(resolve_bin("").is_none());
        assert!(resolve_bin("philium-definitely-missing-runtime-xyz").is_none());
        let err = command("philium-definitely-missing-runtime-xyz", &[]).unwrap_err();
        assert!(err.contains("No such file or directory"), "{err}");

        let ctx = Ctx::test();
        schema(&ctx).unwrap();
        let scan = orphans(&ctx).unwrap();
        let errs = scan["errors"].as_array().unwrap();
        for e in errs {
            let s = e.as_str().unwrap_or("");
            assert!(
                !s.contains("No such file or directory"),
                "orphan scan must not report NotFound errors for missing optional runtimes: {errs:?}"
            );
        }
        let _ = std::fs::remove_dir_all(ctx.root.parent().unwrap());
    }
}

/// Docker CLI present but daemon down: skip quietly instead of reporting an error every sweep.
fn docker_up() -> bool {
    std::process::Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
