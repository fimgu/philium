//! What Philium keeps on disk, and the rules that keep it small.
//!
//! Every folder Philium writes has an owner and an end:
//! - a check run's folder ends with the run; a run whose process is gone leaves
//!   nothing behind after the next start;
//! - an agent's folder ends with the agent, and its temp folder is emptied while
//!   the agent is not working (every agent is stopped when Philium starts);
//! - Go build caches Philium owns are shared by every agent and check, and held to
//!   a budget, oldest files first, at most once a day and only while nothing builds;
//! - the database keeps records and drops bulk (`codeindex::tidy`, `Ctx::log_event`).
//!
//! Nothing outside Philium's own folders is measured or removed: in the main app the
//! home folder's caches are the person's, so only the side-by-side Pilot, whose home
//! is private, trims them.
//!
//! rpc `storage.*`:
//! - `status {}` -> `{parts:[{key,label,bytes,partial,rule}], disk:{free,total}, budget_gb, last}`
//! - `clean {}` -> `{text, freed, steps}`
//! - `set_budget {gb}` -> `{budget_gb}`
use crate::ctx::Ctx;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static STATUS_CACHE: OnceLock<Mutex<HashMap<PathBuf, (Instant, Value)>>> = OnceLock::new();
const STATUS_TTL: Duration = Duration::from_secs(60);

fn invalidate_status_cache(data_dir: &Path) {
    if let Some(c) = STATUS_CACHE.get() {
        if let Ok(mut g) = c.lock() {
            g.remove(data_dir);
        }
    }
}

/// Check runs refuse to start below this much free disk, so a full disk is never read
/// as a failing check.
pub const MIN_FREE_FOR_CHECKS: u64 = 10 << 30;
const DEFAULT_BUDGET_GB: u64 = 10;
const DAY_MS: i64 = 86_400_000;
/// A walk stops after this many entries and says its total is partial.
const WALK_LIMIT: u32 = 2_000_000;

/// Bytes free on the disk holding `dir`, when the system says.
#[cfg(unix)]
pub fn disk_free(dir: &Path) -> Option<u64> {
    disk(dir).map(|d| d.0)
}

#[cfg(not(unix))]
pub fn disk_free(_dir: &Path) -> Option<u64> {
    None
}

/// (free, total) bytes on the disk holding `dir`.
#[cfg(unix)]
fn disk(dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let mut d = dir.to_path_buf();
    while !d.exists() {
        d = d.parent()?.to_path_buf();
    }
    let p = std::ffi::CString::new(d.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(p.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some((s.f_bavail as u64 * s.f_frsize as u64, s.f_blocks as u64 * s.f_frsize as u64))
}

#[cfg(not(unix))]
fn disk(_dir: &Path) -> Option<(u64, u64)> {
    None
}

pub fn gb(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
    } else {
        format!("{} MB", bytes >> 20)
    }
}

/// Disk space a file really takes (like `du`), not its length.
fn used(md: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        md.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        md.len()
    }
}

/// Size of a file or folder, never following links. `left` bounds the walk.
fn size(p: &Path, left: &mut u32) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else { return 0 };
    if !md.is_dir() {
        return used(&md);
    }
    let Ok(rd) = std::fs::read_dir(p) else { return 0 };
    let mut n = used(&md);
    for e in rd.flatten() {
        if *left == 0 {
            break;
        }
        *left -= 1;
        n += size(&e.path(), left);
    }
    n
}

/// Where the repo checks keep their runs, caches and mirrors (the account's home, so
/// Docker can mount run folders).
pub fn checks_root() -> PathBuf {
    crate::pilot::real_home().or_else(|| std::env::var_os("HOME").map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("/var/empty")).join("Library/Caches/philium-pipeline")
}

/// The Pilot's private home, whose caches belong to Philium. None in the main app.
fn private_home() -> Option<PathBuf> {
    crate::pilot::active().then(|| std::env::var_os("HOME").map(PathBuf::from)).flatten()
}

/// The checks' folder and the private home this context cleans. Tests get folders of
/// their own, so they never touch the machine's.
fn places(ctx: &Ctx) -> (PathBuf, Option<PathBuf>) {
    if cfg!(test) {
        return (ctx.data_dir.join("checks"), Some(ctx.data_dir.join("home")));
    }
    let _ = ctx;
    (checks_root(), private_home())
}

struct Part {
    key: &'static str,
    label: &'static str,
    paths: Vec<PathBuf>,
    rule: &'static str,
}

fn parts(ctx: &Ctx) -> Vec<Part> {
    let d = &ctx.data_dir;
    let (checks, home) = places(ctx);
    let mut v = vec![
        Part {
            key: "database",
            label: "Records",
            paths: ["philium.db", "philium.db-wal", "pipeline.db", "pipeline.db-wal"].iter().map(|f| d.join(f)).collect(),
            rule: "Agents, reviews, checks and the code index. Space is given back at start when much of it is free.",
        },
        Part { key: "worktrees", label: "Agent worktrees", paths: vec![ctx.root.join("worktrees")], rule: "One per agent, removed with the agent (Agents, Remove finished)." },
        Part { key: "agents", label: "Agent folders", paths: vec![d.join("agents")], rule: "Each agent's own folder. Its temp folder is emptied when Philium starts; the folder goes with the agent. A Strict agent's private Go build cache is kept under the budget." },
        Part { key: "cargo_target", label: "Shared Rust builds", paths: vec![d.join("cargo-target")], rule: "One build folder per repository, shared by its agents. Removed with the repository." },
        Part { key: "repo_caches", label: "Repo build caches", paths: vec![d.join(REPO_CACHES)], rule: "Caches a repository lists in .philium/pipeline.yaml, shared by its agents. Whole caches not used lately go first once over the budget; removed with the repository." },
        Part { key: "check_runs", label: "Check runs", paths: vec![checks.join("runs")], rule: "Each run's own copy of the repo, deleted when the run ends." },
        Part { key: "check_caches", label: "Check caches", paths: vec![checks.join("caches")], rule: "Build caches for repo checks. Go's are kept under the budget, oldest files first." },
        Part { key: "mirrors", label: "Repo mirrors", paths: vec![checks.join("mirrors")], rule: "One copy of each repo's history for checks, fetched as needed." },
        Part { key: "previews", label: "Previews", paths: vec![d.join("previews")], rule: "Screens agents captured." },
    ];
    if let Some(h) = home {
        v.push(Part { key: "agent_caches", label: "Agent build caches", paths: vec![h.join("Library/Caches"), h.join(".npm"), h.join(".cache")], rule: "Shared by every agent. Go's are kept under the budget, oldest files first." });
    }
    v
}

fn budget(ctx: &Ctx) -> u64 {
    ctx.setting("storage.budget_gb", &DEFAULT_BUDGET_GB.to_string()).parse().ok().filter(|g: &u64| *g >= 1).unwrap_or(DEFAULT_BUDGET_GB)
}

pub fn status(ctx: &Ctx) -> Value {
    status_with(ctx, false)
}

fn status_with(ctx: &Ctx, fresh: bool) -> Value {
    let cache = STATUS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if !fresh {
        if let Ok(g) = cache.lock() {
            if let Some((t, mut cached)) = g.get(&ctx.data_dir).cloned() {
                if t.elapsed() < STATUS_TTL {
                    cached["budget_gb"] = json!(budget(ctx));
                    cached["last"] = ctx
                        .db
                        .kv_get("storage.last")
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                        .unwrap_or(Value::Null);
                    return cached;
                }
            }
        }
    }
    let parts: Vec<Value> = parts(ctx)
        .into_iter()
        .map(|p| {
            let mut left = WALK_LIMIT;
            let bytes: u64 = p.paths.iter().map(|x| size(x, &mut left)).sum();
            json!({ "key": p.key, "label": p.label, "bytes": bytes, "partial": left == 0, "rule": p.rule })
        })
        .collect();
    let (free, total) = disk(&ctx.data_dir).unwrap_or((0, 0));
    let last = ctx.db.kv_get("storage.last").and_then(|s| serde_json::from_str::<Value>(&s).ok()).unwrap_or(Value::Null);
    let val = json!({ "parts": parts, "disk": { "free": free, "total": total, "min_free_for_checks": MIN_FREE_FOR_CHECKS }, "budget_gb": budget(ctx), "last": last });
    if let Ok(mut g) = cache.lock() {
        g.insert(ctx.data_dir.clone(), (Instant::now(), val.clone()));
    }
    val
}

/// Is a process with this id alive (or alive but not ours to signal)?
fn alive(pid: i32) -> bool {
    #[cfg(unix)]
    {
        pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn remove(p: &Path, freed: &mut u64) -> Result<(), String> {
    let mut left = WALK_LIMIT;
    let n = size(p, &mut left);
    let dir = std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false);
    let r = if dir { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
    if let Err(e) = r {
        // Go's module cache and some test fixtures make their folders read-only. They are
        // still ours to remove: make the folders writable, then try once more.
        if !(dir && e.kind() == std::io::ErrorKind::PermissionDenied) {
            return Err(format!("{}: {e}", p.display()));
        }
        writable(p);
        std::fs::remove_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    *freed += n;
    Ok(())
}

/// Give the owner write access to every folder under `p` (never following links).
fn writable(p: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(md) = std::fs::symlink_metadata(p) else { return };
        if !md.is_dir() {
            return;
        }
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(md.permissions().mode() | 0o700));
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                writable(&e.path());
            }
        }
    }
}

/// Folders of check runs whose process is gone: `<pid>` from the command line,
/// `app-<pid>` from the app.
fn leftover_runs(runs: &Path, freed: &mut u64, steps: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(runs) else { return };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(pid) = name.strip_prefix("app-").unwrap_or(&name).parse::<i32>().ok() else { continue };
        if alive(pid) {
            continue;
        }
        match remove(&e.path(), freed) {
            Ok(()) => n += 1,
            Err(e) => steps.push(format!("Could not remove a check run's folder: {e}")),
        }
    }
    if n > 0 {
        steps.push(format!("Removed {n} folder{} left by check runs that ended without cleaning up", if n == 1 { "" } else { "s" }));
    }
}

/// Folders of agents that no longer exist, and the temp folders of agents not working.
fn agent_folders(ctx: &Ctx, freed: &mut u64, steps: &mut Vec<String>) {
    let dir = ctx.data_dir.join("agents");
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let rows = ctx.db.query("SELECT name, state FROM agents", []).unwrap_or_default();
    let state = |name: &str| rows.iter().find(|r| r["name"].as_str() == Some(name)).map(|r| r["state"].as_str().unwrap_or("").to_string());
    let (mut gone, mut emptied) = (0, 0);
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        match state(&name) {
            None => match remove(&e.path(), freed) {
                Ok(()) => gone += 1,
                Err(e) => steps.push(format!("Could not remove a removed agent's folder: {e}")),
            },
            Some(s) if matches!(s.as_str(), "stopped" | "failed") => {
                let tmp = e.path().join("tmp");
                let Ok(inner) = std::fs::read_dir(&tmp) else { continue };
                let before = *freed;
                for f in inner.flatten() {
                    if let Err(e) = remove(&f.path(), freed) {
                        steps.push(format!("Could not empty an agent's temp folder: {e}"));
                    }
                }
                if *freed > before {
                    emptied += 1;
                }
            }
            Some(_) => {}
        }
    }
    if gone > 0 {
        steps.push(format!("Removed {gone} folder{} of agents that no longer exist", if gone == 1 { "" } else { "s" }));
    }
    if emptied > 0 {
        steps.push(format!("Emptied the temp folder{} of {emptied} stopped agent{}", if emptied == 1 { "" } else { "s" }, if emptied == 1 { "" } else { "s" }));
    }
}

/// Go marks its build cache with this README. Caches are found by what they are,
/// not by their folder's name.
const GO_CACHE_README: &str = "This directory holds cached build artifacts from the Go build system.";

fn go_caches(root: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    if std::fs::read_to_string(root.join("README")).is_ok_and(|s| s.starts_with(GO_CACHE_README)) {
        out.push(root.to_path_buf());
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else { return };
    for e in rd.flatten() {
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            go_caches(&e.path(), depth - 1, out);
        }
    }
}

/// Go marks a cache entry as used at most once an hour, so an entry touched in the last
/// two hours may belong to a build running right now: those are never removed.
const RECENT: std::time::Duration = std::time::Duration::from_secs(2 * 3600);

/// Hold Philium's Go build caches to the budget, oldest files first, down to 80% of it.
/// Go treats a missing entry as a miss and rebuilds it. Entries used in the last two
/// hours are left alone, so a build running elsewhere (another app, the command line)
/// never loses a file it is reading.
fn trim_go_caches(roots: &[PathBuf], budget: u64, freed: &mut u64, steps: &mut Vec<String>) {
    let mut caches = vec![];
    for r in roots {
        go_caches(r, 3, &mut caches);
    }
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = vec![];
    for c in &caches {
        let Ok(rd) = std::fs::read_dir(c) else { continue };
        for sub in rd.flatten() {
            let Ok(inner) = std::fs::read_dir(sub.path()) else { continue };
            for f in inner.flatten() {
                let Ok(md) = f.metadata() else { continue };
                if md.is_file() {
                    files.push((md.modified().unwrap_or(std::time::UNIX_EPOCH), used(&md), f.path()));
                }
            }
        }
    }
    let total: u64 = files.iter().map(|f| f.1).sum();
    if total <= budget {
        return;
    }
    files.sort_by_key(|f| f.0);
    let goal = budget / 10 * 8;
    let recent = std::time::SystemTime::now() - RECENT;
    let (mut now, mut n) = (total, 0u64);
    for (at, bytes, path) in files {
        if now <= goal || at > recent {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            now -= bytes;
            *freed += bytes;
            n += bytes;
        }
    }
    steps.push(format!("Trimmed Go build caches from {} to {} (budget {})", gb(total), gb(total - n), gb(budget)));
}

fn cache_roots(ctx: &Ctx) -> Vec<PathBuf> {
    let (checks, home) = places(ctx);
    let mut v = vec![checks.join("caches")];
    if let Some(h) = home {
        v.push(h.join("Library/Caches"));
        v.push(h.join(".cache"));
    }
    // Strict agents build in a private HOME (sandbox::env). Their caches stay private, since a
    // shared one would let one sandboxed agent plant build output another agent then links,
    // but they count toward the same budget.
    if let Ok(rd) = std::fs::read_dir(ctx.data_dir.join("agents")) {
        for e in rd.flatten() {
            let h = e.path().join("scratch/home");
            v.push(h.join("Library/Caches"));
            v.push(h.join(".cache"));
        }
    }
    v
}

/// Shared Rust build folders (`cargo-target/<repo_id>`) of repositories no longer registered.
fn orphan_build_dirs(ctx: &Ctx, freed: &mut u64, steps: &mut Vec<String>) {
    let repos: std::collections::HashSet<String> = ctx.db.query("SELECT id FROM repos", []).unwrap_or_default().iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect();
    for (dir, what) in [("cargo-target", "shared Rust build folder"), (REPO_CACHES, "shared build cache")] {
        let Ok(rd) = std::fs::read_dir(ctx.data_dir.join(dir)) else { continue };
        let mut n = 0;
        for e in rd.flatten() {
            if repos.contains(&*e.file_name().to_string_lossy()) {
                continue;
            }
            match remove(&e.path(), freed) {
                Ok(()) => n += 1,
                Err(e) => steps.push(format!("Could not remove a {what}: {e}")),
            }
        }
        if n > 0 {
            steps.push(format!("Removed {n} {what}{} of removed repositories", if n == 1 { "" } else { "s" }));
        }
    }
}

/// Build caches a repository declares in `.philium/pipeline.yaml` (`caches: {ENV_VAR: folder}`),
/// given to its agents as well as its checks. Any tool, no language knowledge here.
const REPO_CACHES: &str = "build-caches";

/// The `caches:` mapping from the repository's default branch. Read from there, not from an
/// agent's worktree, so an agent cannot point its peers' caches somewhere else.
fn declared_caches(repo: &Path, branch: &str) -> Vec<(String, String)> {
    for rev in [format!("refs/remotes/origin/{branch}"), branch.to_string()] {
        if let Ok(text) = crate::workspace::git(repo, &["show", &format!("{rev}:{}", crate::pipeline::config::FILE)]) {
            return crate::pipeline::config::Pipeline::parse(&text).map(|p| p.caches.into_iter().collect()).unwrap_or_default();
        }
    }
    vec![]
}

/// Env for an agent's declared caches. Trusted agents of one repository share one folder per
/// cache; a Strict agent gets its own under its private home, so the two never share output.
pub fn repo_cache_env(ctx: &Ctx, repo_id: &str, repo: &Path, branch: &str, strict_home: Option<&Path>) -> Vec<(String, String)> {
    declared_caches(repo, branch)
        .into_iter()
        .filter_map(|(var, name)| {
            let dir = match strict_home {
                Some(h) => h.join(".cache/philium").join(&name),
                None => ctx.data_dir.join(REPO_CACHES).join(repo_id).join(&name),
            };
            std::fs::create_dir_all(&dir).ok()?;
            Some((var, dir.to_string_lossy().into_owned()))
        })
        .collect()
}

/// Bytes and newest change under `p`, walking at most `left` entries. A folder's own time counts
/// only when it is empty, so making a folder does not make its old contents look recent.
fn size_and_newest(p: &Path, left: &mut u32) -> (u64, std::time::SystemTime) {
    let Ok(md) = std::fs::symlink_metadata(p) else { return (0, std::time::UNIX_EPOCH) };
    let at = md.modified().unwrap_or(std::time::UNIX_EPOCH);
    if !md.is_dir() || *left == 0 {
        return (used(&md), at);
    }
    *left -= 1;
    let (mut bytes, mut newest, mut any) = (0, std::time::UNIX_EPOCH, false);
    for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
        let (b, t) = size_and_newest(&e.path(), left);
        bytes += b;
        newest = newest.max(t);
        any = true;
    }
    (bytes, if any { newest } else { at })
}

/// Hold declared repo caches to the budget by removing whole cache folders, least recently
/// changed first. Whole folders because Philium does not know each tool's format: a cache
/// is rebuildable by definition, a half-deleted one may not be. A repository with a live agent
/// (anything but stopped or failed) keeps all of its caches, and so does anything changed in
/// the last two hours.
fn trim_repo_caches(ctx: &Ctx, budget: u64, freed: &mut u64, steps: &mut Vec<String>) {
    let busy: std::collections::HashSet<String> = ctx
        .db
        .query("SELECT DISTINCT repo_id FROM agents WHERE state NOT IN ('stopped','failed') AND repo_id IS NOT NULL", [])
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r["repo_id"].as_str().map(str::to_string))
        .collect();
    let mut all = vec![];
    for repo in std::fs::read_dir(ctx.data_dir.join(REPO_CACHES)).into_iter().flatten().flatten() {
        let rid = repo.file_name().to_string_lossy().to_string();
        for c in std::fs::read_dir(repo.path()).into_iter().flatten().flatten() {
            let mut left = WALK_LIMIT;
            let (bytes, at) = size_and_newest(&c.path(), &mut left);
            all.push((at, bytes, c.path(), busy.contains(&rid)));
        }
    }
    let total: u64 = all.iter().map(|c| c.1).sum();
    if total <= budget {
        return;
    }
    all.sort_by_key(|c| c.0);
    let (goal, recent) = (budget / 10 * 8, std::time::SystemTime::now() - RECENT);
    let (mut now, mut n) = (total, 0);
    for (at, bytes, path, in_use) in all {
        if now <= goal {
            break;
        }
        if in_use || at > recent {
            continue;
        }
        if remove(&path, freed).is_ok() {
            now -= bytes;
            n += 1;
        }
    }
    steps.push(format!("Removed {n} unused repo build cache{} ({} of {} budget {})", if n == 1 { "" } else { "s" }, gb(now), gb(total), gb(budget)));
}

/// Apply every rule. `daily` limits the cache trim to once a day (at start).
pub fn clean(ctx: &Ctx, daily: bool) -> Value {
    let (mut freed, mut steps) = (0u64, vec![]);
    leftover_runs(&places(ctx).0.join("runs"), &mut freed, &mut steps);
    agent_folders(ctx, &mut freed, &mut steps);
    orphan_build_dirs(ctx, &mut freed, &mut steps);
    let last_trim = ctx.db.kv_get("storage.trimmed_at").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    if daily && crate::db::now() - last_trim < DAY_MS {
        // Trimmed today already.
    } else {
        trim_go_caches(&cache_roots(ctx), budget(ctx) << 30, &mut freed, &mut steps);
        trim_repo_caches(ctx, budget(ctx) << 30, &mut freed, &mut steps);
        let _ = ctx.db.kv_set("storage.trimmed_at", &crate::db::now().to_string());
    }
    let text = if freed == 0 && steps.is_empty() { "Nothing to clean up".to_string() } else { format!("Freed {}", gb(freed)) };
    let out = json!({ "at": crate::db::now(), "text": text, "freed": freed, "steps": steps });
    let _ = ctx.db.kv_set("storage.last", &out.to_string());
    invalidate_status_cache(&ctx.data_dir);
    out
}

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    // In the background: removing a hundred gigabytes of old cache takes minutes, and the
    // window must not wait for it. Nothing it removes can be in use (see `RECENT`).
    let c = ctx.clone();
    std::thread::spawn(move || {
        let out = clean(&c, true);
        if out["freed"].as_u64().unwrap_or(0) > 0 || out["steps"].as_array().is_some_and(|s| !s.is_empty()) {
            c.log_event("storage_cleaned", None, &out);
        }
        // A long session with many agents grows caches far past the budget before the next
        // start, so the same rules run again while Philium is open. Safe for the same reason.
        loop {
            std::thread::sleep(PERIODIC);
            let mut out = clean(&c, false);
            // Index rows of worktrees removed since the last run go too, and their space back to the disk.
            if let Ok(Some(said)) = crate::codeindex::tidy(&c) {
                if let Some(s) = out["steps"].as_array_mut() {
                    s.push(json!(said));
                }
            }
            if out["freed"].as_u64().unwrap_or(0) > 0 {
                c.log_event("storage_cleaned", None, &out);
            }
        }
    });
    Ok(())
}

/// How often the rules run again while Philium is open.
const PERIODIC: Duration = Duration::from_secs(3 * 3600);

pub async fn call(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    match method {
        "status" => {
            let c = ctx.clone();
            let fresh = args["fresh"].as_bool() == Some(true);
            tokio::task::spawn_blocking(move || status_with(&c, fresh)).await.map_err(|e| e.to_string())
        }
        "clean" => {
            let c = ctx.clone();
            let mut out = tokio::task::spawn_blocking(move || clean(&c, false)).await.map_err(|e| e.to_string())?;
            // The records too: give back space the database no longer uses.
            let c = ctx.clone();
            if let Ok(Ok(Some(said))) = tokio::task::spawn_blocking(move || crate::codeindex::tidy(&c)).await {
                if let Some(s) = out["steps"].as_array_mut() {
                    s.push(json!(said));
                }
            }
            let _ = ctx.db.kv_set("storage.last", &out.to_string());
            invalidate_status_cache(&ctx.data_dir);
            ctx.log_event("storage_cleaned", None, &out);
            Ok(out)
        }
        "set_budget" => {
            let g = args["gb"].as_u64().filter(|g| (1..=1000).contains(g)).ok_or("budget_gb is a whole number of GB from 1 to 1000")?;
            ctx.db.kv_set("setting.storage.budget_gb", &g.to_string())?;
            invalidate_status_cache(&ctx.data_dir);
            Ok(json!({ "budget_gb": g }))
        }
        _ => Err(format!("unknown storage.{method}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, bytes: usize) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; bytes]).unwrap();
    }

    fn set_mtime(p: &Path, secs_ago: u64) {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs_ago);
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn every_folder_has_an_owner_and_an_end() {
        let ctx = Ctx::test();
        let runs = ctx.data_dir.join("runs");
        // A run whose process is gone leaves its folder; a live one keeps it.
        let dead = {
            let mut c = std::process::Command::new("true").spawn().unwrap();
            let id = c.id() as i32;
            c.wait().unwrap();
            id
        };
        write(&runs.join(format!("app-{dead}/philium-x/src/file")), 10_000);
        write(&runs.join(format!("{}/philium-y/src/file", std::process::id())), 10_000);
        write(&runs.join("not-a-run/file"), 10);
        let (mut freed, mut steps) = (0, vec![]);
        leftover_runs(&runs, &mut freed, &mut steps);
        assert!(!runs.join(format!("app-{dead}")).exists(), "{steps:?}");
        assert!(runs.join(std::process::id().to_string()).exists(), "a live run keeps its folder");
        assert!(runs.join("not-a-run").exists(), "only folders named for a process are run folders");
        assert!(freed >= 10_000);

        // Agents: a removed agent's folder goes; a stopped agent's temp folder empties;
        // a working agent's stays as it is.
        for (id, name, st) in [("a1", "stopper", "stopped"), ("a2", "worker", "running")] {
            ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES(?1,?2,'m',?3,0,0)", [id, name, st]).unwrap();
        }
        let agents = ctx.data_dir.join("agents");
        write(&agents.join("stopper/tmp/fakehome/big"), 50_000);
        // A read-only folder, as Go's module cache leaves them.
        write(&agents.join("stopper/tmp/gomod/pkg/x.go"), 10);
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(agents.join("stopper/tmp/gomod/pkg"), std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        write(&agents.join("stopper/scratch/keep"), 10);
        write(&agents.join("worker/tmp/in-use"), 10);
        write(&agents.join("long-gone/tmp/x"), 10);
        let (mut freed, mut steps) = (0, vec![]);
        agent_folders(&ctx, &mut freed, &mut steps);
        assert!(!agents.join("long-gone").exists(), "{steps:?}");
        assert!(agents.join("stopper/tmp").exists() && std::fs::read_dir(agents.join("stopper/tmp")).unwrap().next().is_none(), "the temp folder stays, empty");
        assert!(agents.join("stopper/scratch/keep").exists(), "only temp is emptied");
        assert!(agents.join("worker/tmp/in-use").exists(), "a working agent's temp is left alone");
        assert_eq!(steps.len(), 2, "{steps:?}");

        // Shared Rust build folders go with their repository; a registered one stays.
        ctx.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('r1','r1','/x',0)", []).unwrap();
        write(&ctx.data_dir.join("cargo-target/r1/debug/a"), 10);
        write(&ctx.data_dir.join("cargo-target/gone/debug/a"), 10_000);
        let (mut freed, mut steps) = (0, vec![]);
        orphan_build_dirs(&ctx, &mut freed, &mut steps);
        assert!(ctx.data_dir.join("cargo-target/r1/debug/a").exists() && !ctx.data_dir.join("cargo-target/gone").exists(), "{steps:?}");
        // A Strict agent's private caches count toward the budget.
        assert!(cache_roots(&ctx).contains(&agents.join("stopper/scratch/home/Library/Caches")));
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).ok();
    }

    #[test]
    fn go_build_caches_are_held_to_the_budget_oldest_first_and_nothing_else_is_touched() {
        let ctx = Ctx::test();
        let root = ctx.data_dir.join("caches");
        let go = root.join("repo/go-cache");
        write(&go.join("README"), 0);
        std::fs::write(go.join("README"), format!("{GO_CACHE_README}\nSee 'go help cache' for more information.\n")).unwrap();
        // Ten 1 MB entries, the first five old.
        for i in 0..10 {
            let f = go.join(format!("{:02x}/entry{i}-d", i));
            write(&f, 1 << 20);
            set_mtime(&f, if i < 5 { 86_400 * 10 } else { 60 });
        }
        // Something else in the same cache root that is not a Go cache.
        let npm = root.join("npm/_cacache/content/x");
        write(&npm, 3 << 20);
        set_mtime(&npm, 86_400 * 30);
        let (mut freed, mut steps) = (0, vec![]);
        // A budget of 6 MB: down to 80% of it, oldest first, but never an entry used in the
        // last two hours, which a build running right now may be reading.
        trim_go_caches(&[root.clone()], 6 << 20, &mut freed, &mut steps);
        let left: Vec<usize> = (0..10).filter(|i| go.join(format!("{:02x}/entry{i}-d", i)).exists()).collect();
        assert_eq!(left, vec![5, 6, 7, 8, 9], "the old ones go, the recent ones stay");
        assert!(go.join("README").exists(), "Go's own marker stays");
        assert!(npm.exists(), "a cache that is not Go's is never trimmed");
        assert!(steps[0].contains("budget"), "{steps:?}");
        // Under budget: nothing happens.
        let (mut freed2, mut steps2) = (0, vec![]);
        trim_go_caches(&[root.clone()], 100 << 20, &mut freed2, &mut steps2);
        assert_eq!((freed2, steps2.len()), (0, 0));
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).ok();
    }

    #[test]
    fn declared_repo_caches_are_shared_by_trust_and_trimmed_whole() {
        let ctx = Ctx::test();
        let repo = ctx.data_dir.join("src-repo");
        std::fs::create_dir_all(repo.join(".philium")).unwrap();
        let g = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(args).status().unwrap().success());
        g(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(crate::pipeline::config::FILE), "version: 1\nbranch: main\ncaches: { TOOL_CACHE: tool }\ntiers: { fast: [ { id: t, run: \"true\" } ] }\n").unwrap();
        g(&["add", "."]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
        // An uncommitted edit (as an agent's worktree would have) does not count.
        std::fs::write(repo.join(crate::pipeline::config::FILE), "caches: { TOOL_CACHE: elsewhere }\n").unwrap();

        let trusted = repo_cache_env(&ctx, "r1", &repo, "main", None);
        assert_eq!(trusted, vec![("TOOL_CACHE".to_string(), ctx.data_dir.join("build-caches/r1/tool").to_string_lossy().into_owned())]);
        let home = ctx.data_dir.join("agents/fox/scratch/home");
        let strict = repo_cache_env(&ctx, "r1", &repo, "main", Some(&home));
        assert_eq!(strict[0].1, home.join(".cache/philium/tool").to_string_lossy(), "Strict agents never share a trusted cache");
        assert!(repo_cache_env(&ctx, "r1", &repo, "no-such-branch", None).is_empty());

        // Over budget: the old cache of an idle repo goes whole; a live agent's repo keeps its own.
        ctx.db.exec("INSERT INTO repos(id,name,path,default_branch,added_at) VALUES('r2','r2','/r2','main',0)", []).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,repo_id,created_at,last_active_at) VALUES('a1','a1','m','idle','r2',0,0)", []).unwrap();
        let old = ctx.data_dir.join("build-caches/r1/tool/blob");
        write(&old, 3_000_000);
        set_mtime(&old, 5 * 3600);
        write(&ctx.data_dir.join("build-caches/r2/tool/blob"), 3_000_000);
        set_mtime(&ctx.data_dir.join("build-caches/r2/tool/blob"), 5 * 3600);
        let (mut freed, mut steps) = (0, vec![]);
        trim_repo_caches(&ctx, 4_000_000, &mut freed, &mut steps);
        assert!(!ctx.data_dir.join("build-caches/r1/tool").exists(), "{steps:?}");
        assert!(ctx.data_dir.join("build-caches/r2/tool/blob").exists(), "a live agent's repo keeps its caches");
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).ok();
    }

    #[test]
    fn clean_reports_what_it_did_and_trims_at_most_daily() {
        let ctx = Ctx::test();
        let first = clean(&ctx, true);
        assert!(first["text"].is_string());
        assert!(ctx.db.kv_get("storage.trimmed_at").is_some());
        let st = status(&ctx);
        assert!(st["parts"].as_array().unwrap().iter().any(|p| p["key"] == "database"));
        assert!(st["disk"]["total"].as_u64().unwrap() > 0);
        assert_eq!(st["budget_gb"], 10);
        assert_eq!(st["last"]["text"], first["text"]);
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).ok();
    }
}

/// Trim a copy of a real Go build cache to see how long it takes:
/// `PHILIUM_TRIM_COPY=/path/to/copy cargo test trim_a_copy -- --ignored --nocapture`.
#[cfg(test)]
mod trim_copy {
    #[test]
    #[ignore]
    fn trim_a_copy() {
        let Some(p) = std::env::var_os("PHILIUM_TRIM_COPY").map(std::path::PathBuf::from) else { return };
        let t = std::time::Instant::now();
        let (mut freed, mut steps) = (0, vec![]);
        super::trim_go_caches(&[p], super::DEFAULT_BUDGET_GB << 30, &mut freed, &mut steps);
        println!("trim: {steps:?}, freed {} in {:.1} s", super::gb(freed), t.elapsed().as_secs_f64());
    }
}
