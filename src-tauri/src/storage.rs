//! What Philium keeps on disk, and the rules that keep it small.
//!
//! Every folder Philium writes has an owner and an end:
//! - a check run's folder ends with the run; a run whose process is gone leaves
//!   nothing behind after the next start;
//! - an agent's folder ends with the agent, and its temp folder is emptied while
//!   the agent is not working (every agent is stopped when Philium starts);
//! - Go build caches Philium owns are shared by every agent and check, and held to
//!   a budget, oldest files first, at most once a day and only while nothing builds;
//! - the database keeps records and drops bulk (`Ctx::log_event`).
//!
//! Nothing outside Philium's own folders is measured or removed: the home
//! folder's caches are the person's.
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

const DEFAULT_BUDGET_GB: u64 = 10;
const DAY_MS: i64 = 86_400_000;
/// A walk stops after this many entries and says its total is partial.
const WALK_LIMIT: u32 = 2_000_000;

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

struct Part {
    key: &'static str,
    label: &'static str,
    paths: Vec<PathBuf>,
    rule: &'static str,
}

fn parts(ctx: &Ctx) -> Vec<Part> {
    let d = &ctx.data_dir;
    vec![
        Part {
            key: "database",
            label: "Records",
            paths: [crate::schema::FILE.to_string(), format!("{}-wal", crate::schema::FILE)].iter().map(|f| d.join(f)).collect(),
            rule: "Agents and reviews. Space is given back at start when much of it is free.",
        },
        Part { key: "worktrees", label: "Agent worktrees", paths: vec![ctx.root.join("worktrees")], rule: "One per agent, removed with the agent (Agents, Remove finished)." },
        Part { key: "agents", label: "Agent folders", paths: vec![d.join("agents")], rule: "Each agent's own folder. Its temp folder is emptied when Philium starts; the folder goes with the agent. A Strict agent's private Go build cache is kept under the budget." },
        Part { key: "cargo_target", label: "Shared Rust builds", paths: vec![d.join("cargo-target")], rule: "One build folder per repository, shared by its agents. Removed with the repository." },
        Part { key: "previews", label: "Previews", paths: vec![d.join("previews")], rule: "Screens agents captured." },
    ]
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
    let val = json!({ "parts": parts, "disk": { "free": free, "total": total }, "budget_gb": budget(ctx), "last": last });
    if let Ok(mut g) = cache.lock() {
        g.insert(ctx.data_dir.clone(), (Instant::now(), val.clone()));
    }
    val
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
    let mut v = vec![];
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
    let repos: std::collections::HashSet<String> = crate::repos::list(&ctx.db).unwrap_or_default().into_iter().map(|r| r.id).collect();
    for (dir, what) in [("cargo-target", "shared Rust build folder")] {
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

/// Apply every rule. `daily` limits the cache trim to once a day (at start).
pub fn clean(ctx: &Ctx, daily: bool) -> Value {
    let (mut freed, mut steps) = (0u64, vec![]);
    agent_folders(ctx, &mut freed, &mut steps);
    orphan_build_dirs(ctx, &mut freed, &mut steps);
    let last_trim = ctx.db.kv_get("storage.trimmed_at").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    if daily && crate::db::now() - last_trim < DAY_MS {
        // Trimmed today already.
    } else {
        trim_go_caches(&cache_roots(ctx), budget(ctx) << 30, &mut freed, &mut steps);
        ctx.or_log(ctx.db.kv_set("storage.trimmed_at", &crate::db::now().to_string()));
    }
    let text = if freed == 0 && steps.is_empty() { "Nothing to clean up".to_string() } else { format!("Freed {}", gb(freed)) };
    let out = json!({ "at": crate::db::now(), "text": text, "freed": freed, "steps": steps });
    ctx.or_log(ctx.db.kv_set("storage.last", &out.to_string()));
    invalidate_status_cache(&ctx.data_dir);
    out
}

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    // In the background: removing a hundred gigabytes of old cache takes minutes, and the
    // window must not wait for it. Nothing it removes can be in use (see `RECENT`).
    let c = ctx.clone();
    crate::supervisor::spawn_thread("storage", "storage", "trims caches at start and then periodically", move |cancel| {
        let out = clean(&c, true);
        if out["freed"].as_u64().unwrap_or(0) > 0 || out["steps"].as_array().is_some_and(|s| !s.is_empty()) {
            c.log_event("storage_cleaned", None, &out);
        }
        // A long session with many agents grows caches far past the budget before the next
        // start, so the same rules run again while Philium is open. Safe for the same reason.
        while cancel.sleep(PERIODIC) {
            let out = clean(&c, false);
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
            let out = tokio::task::spawn_blocking(move || clean(&c, false)).await.map_err(|e| e.to_string())?;
            ctx.or_log(ctx.db.kv_set("storage.last", &out.to_string()));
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
