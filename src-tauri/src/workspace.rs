//! Workspace RPC: repos_list, repo_add {path}, repo_clone {url,name?}, repo_remove {id},
//! repo_set {id,integration_branch?,default_branch?}, branches {repo_id}, worktrees {repo_id?},
//! worktree_status {id}, worktree_create {repo_id,name}, worktree_remove {id,force?},
//! diff {worktree_id}, hunks {worktree_id,layer}, hunk_apply {worktree_id,layer,op,id}, log {repo_id|worktree_id,limit?}, open_in {path,app},
//! relocate {repo_id,path} (moved/renamed repo; must share a root commit or origin).
//! branches rows: {name, commit, upstream, current, date (ms), subject, remote}.
//! repos_list rows add: branch, dirty, remote_url, worktree_count, missing?, error?.
//! All Git mutations share one queue. Events: workspace:changed, plus the workspace change signal.
use crate::{
    ctx::{arg_opt_str, arg_str, Ctx},
    db::{new_id, now},
};
use rusqlite::params;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

static REPO_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
const STATUS_CACHE_TTL: Duration = Duration::from_secs(3);

type StatusCacheMap = HashMap<(PathBuf, String), (Instant, Vec<u64>, Value)>;
static STATUS_CACHE: OnceLock<Mutex<StatusCacheMap>> = OnceLock::new();

fn repo_lock(key: &str) -> Arc<Mutex<()>> {
    let map = REPO_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    g.entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn invalidate_status_cache() {
    if let Some(c) = STATUS_CACHE.get() {
        if let Ok(mut g) = c.lock() {
            g.clear();
        }
    }
}

fn mtime_ns(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn paths_fingerprint<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<u64> {
    let mut out = Vec::new();
    for ps in paths {
        let p = Path::new(ps);
        let dir_exists = p.is_dir() as u64;
        out.push(dir_exists);
        if dir_exists != 0 {
            let git_dir = p.join(".git");
            out.push(mtime_ns(&git_dir.join("HEAD")));
            out.push(mtime_ns(&git_dir.join("index")));
        }
    }
    out
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PorcelainV2 {
    branch: String,
    upstream: Option<String>,
    ahead: Option<u64>,
    behind: Option<u64>,
    dirty_files: Vec<String>,
}

fn parse_porcelain_v2(out: &str) -> PorcelainV2 {
    let mut res = PorcelainV2::default();
    for line in out.lines().filter(|l| !l.is_empty()) {
        if let Some(rest) = line.strip_prefix("# ") {
            if let Some(head) = rest.strip_prefix("branch.head ") {
                let head = head.trim();
                if head != "(detached)" {
                    res.branch = head.to_string();
                }
            } else if let Some(up) = rest.strip_prefix("branch.upstream ") {
                let up = up.trim();
                if !up.is_empty() {
                    res.upstream = Some(up.to_string());
                }
            } else if let Some(ab) = rest.strip_prefix("branch.ab ") {
                for tok in ab.split_whitespace() {
                    if let Some(a) = tok.strip_prefix('+') {
                        res.ahead = a.parse::<u64>().ok();
                    } else if let Some(b) = tok.strip_prefix('-') {
                        res.behind = b.parse::<u64>().ok();
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("? ") {
            res.dirty_files.push(format!("?? {rest}"));
        } else if let Some(rest) = line.strip_prefix("1 ") {
            let mut it = rest.splitn(8, ' ');
            let xy = it.next().unwrap_or("M.");
            let path = it.nth(6).unwrap_or(rest);
            res.dirty_files.push(format!("{} {path}", xy.replace('.', " ")));
        } else if let Some(rest) = line.strip_prefix("2 ") {
            let mut it = rest.splitn(9, ' ');
            let xy = it.next().unwrap_or("R.");
            let path = it.nth(7).unwrap_or(rest).split('\t').next().unwrap_or(rest);
            res.dirty_files.push(format!("{} {path}", xy.replace('.', " ")));
        } else if let Some(rest) = line.strip_prefix("u ") {
            let mut it = rest.splitn(10, ' ');
            let xy = it.next().unwrap_or("UU");
            let path = it.nth(8).unwrap_or(rest);
            res.dirty_files.push(format!("{xy} {path}"));
        } else {
            res.dirty_files.push(line.to_string());
        }
    }
    res
}

const DIFF_CAP: usize = 256 * 1024;
#[derive(Debug, Clone, Serialize)]
pub struct Worktree {
    pub id: String,
    pub repo_id: String,
    pub path: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    for dir in [ctx.root.join("repos"), ctx.root.join("worktrees")] {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    // Root commits identify a repo after it is moved (see `relocate`).
    if let Err(e) = ctx.db.exec("ALTER TABLE repos ADD COLUMN root_commits TEXT", []) {
        if !e.contains("duplicate column") {
            return Err(e);
        }
    }
    Ok(())
}
pub(crate) fn git(path: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .trim_end_matches('\n')
        .to_string())
}
/// `env` carries the repository's GitHub account (see `agents::account_git_env`).
fn refresh_branches(path: &Path, timeout: Duration, env: &[(String, String)]) -> Result<String, String> {
    let branch = git(path, &["symbolic-ref", "--quiet", "--short", "HEAD"]).unwrap_or_default();
    let configured = git(path, &["config", "--get", &format!("branch.{branch}.remote")]).ok();
    let remotes = git(path, &["remote"])?;
    let names: Vec<_> = remotes.lines().collect();
    let remote = configured.as_deref().filter(|r| *r != ".")
        .or_else(|| names.iter().copied().find(|r| *r == "origin"))
        .or_else(|| if names.len() == 1 { Some(names[0]) } else { None })
        .ok_or("This repository has no remote or no unambiguous configured remote to refresh")?;
    if !names.contains(&remote) || remote.starts_with('-') {
        return Err("Configured remote is not a named repository remote".into());
    }
    // Explicit refspec and empty refmap override mirror/local mappings. Never
    // prune tags, even when fetch.pruneTags is configured by the user.
    let refspec = format!("+refs/heads/*:refs/remotes/{remote}/*");
    let mut command = Command::new("git");
    command.arg("-C").arg(path)
        .args(["-c", "credential.interactive=false", "fetch", "--prune", "--no-prune-tags", "--no-tags", "--no-recurse-submodules", "--refmap=", "--", remote, &refspec])
        .env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "never")
        .env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes")
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|e| format!("git fetch: {e}"))?;
    let mut stderr = child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut message = Vec::new();
        let mut buf = [0; 4096];
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 { break; }
            let remaining = 65536usize.saturating_sub(message.len());
            message.extend_from_slice(&buf[..n.min(remaining)]);
        }
        let _ = tx.send(message);
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(20)),
            result => {
                #[cfg(unix)]
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL); }
                let _ = child.kill();
                let _ = child.wait();
                break Err(match result {
                    Err(e) => format!("git fetch: {e}"),
                    _ => "git fetch timed out".into(),
                });
            }
        }
    }?;
    let message = rx.recv_timeout(timeout.saturating_sub(start.elapsed())).unwrap_or_default();
    if !status.success() {
        return Err(format!("git fetch failed: {}", String::from_utf8_lossy(&message).trim()));
    }
    Ok(remote.to_string())
}

fn changed(ctx: &Arc<Ctx>) {
    invalidate_status_cache();
    ctx.emit("workspace:changed", json!({}));
    ctx.notify("workspace");
}
fn safe_name(name: &str) -> Result<&str, String> {
    if name.is_empty()
        || name.len() > 80
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        Err("Name must use 1-80 letters, digits, hyphens or underscores".into())
    } else {
        Ok(name)
    }
}
pub fn repo(ctx: &Arc<Ctx>, id: &str) -> Option<Value> {
    ctx.db
        .query("SELECT * FROM repos WHERE id=?1", [id])
        .ok()?
        .into_iter()
        .next()
}
/// The repo's folder, or a clear error when it was deleted, renamed or moved.
pub fn repo_dir(r: &Value) -> Result<PathBuf, String> {
    let p = PathBuf::from(text(r, "path")?);
    if p.is_dir() {
        Ok(p)
    } else {
        Err(format!("Repo folder {} is missing. Remove it or pick its new location", p.display()))
    }
}
/// Identity of a repository: its root commit(s) and origin URL.
fn repo_identity(path: &Path) -> (Vec<String>, Option<String>) {
    let roots = git(path, &["rev-list", "--max-parents=0", "HEAD"])
        .map(|s| s.lines().map(str::to_owned).collect())
        .unwrap_or_default();
    (roots, git(path, &["remote", "get-url", "origin"]).ok())
}
/// Point a moved/renamed repo at its new folder. Only accepted when it is the
/// same repository: a shared root commit, or the same origin remote.
fn relocate(ctx: &Arc<Ctx>, id: &str, path: &str) -> Result<Value, String> {
    let r = repo(ctx, id).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
    let wanted = expand_home(path);
    let dir = std::fs::canonicalize(&wanted).map_err(|_| format!("No folder at {}", wanted.display()))?;
    let top = git(&dir, &["rev-parse", "--show-toplevel"]).map_err(|_| format!("{} is not inside a Git repository", dir.display()))?;
    let dir = std::fs::canonicalize(top).map_err(|e| e.to_string())?;
    let (roots, remote) = repo_identity(&dir);
    let old_remote = r["remote_url"].as_str().filter(|s| !s.is_empty());
    let same_remote = old_remote.is_some() && old_remote == remote.as_deref();
    let old_roots: Vec<String> = r["root_commits"].as_str().unwrap_or("").split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect();
    let old_path = PathBuf::from(text(&r, "path")?);
    // If the old folder still exists, compare against it directly.
    let old_roots = if old_roots.is_empty() && old_path.is_dir() { repo_identity(&old_path).0 } else { old_roots };
    let same_root = roots.iter().any(|c| old_roots.contains(c));
    if !same_remote && !same_root {
        return Err(format!("{} is a different repository (no shared first commit or origin remote)", dir.display()));
    }
    let ds = dir.to_string_lossy().to_string();
    if ctx.db.query("SELECT id FROM repos WHERE path=?1 AND id!=?2", params![ds, id])?.first().is_some() {
        return Err("Another repo already uses that folder".into());
    }
    ctx.db.exec(
        "UPDATE repos SET path=?2, remote_url=COALESCE(?3, remote_url), root_commits=?4 WHERE id=?1",
        params![id, ds, remote, roots.join(",")],
    )?;
    ctx.log_event("repo_relocated", None, &json!({"id":id,"from":old_path,"to":ds}));
    crate::library::sync_imported_repo_scopes(ctx);
    invalidate_status_cache();
    ctx.emit("workspace:changed", json!({"repo_id":id}));
    ctx.notify("workspace");
    repo(ctx, id).ok_or_else(|| crate::ctx::not_found("Unknown repository"))
}
fn worktree(ctx: &Arc<Ctx>, id: &str) -> Result<Value, String> {
    ctx.db.query("SELECT w.*,a.name AS agent_name FROM worktrees w LEFT JOIN agents a ON a.id=w.agent_id WHERE w.id=?1", [id])?.into_iter().next().ok_or_else(|| "Unknown worktree".into())
}
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v[key].as_str().ok_or_else(|| format!("Missing {key}"))
}
/// Expand `~` / `~/...` to the home folder; trim stray whitespace and quotes.
pub(crate) fn expand_home(path: &str) -> std::path::PathBuf {
    let p = path.trim().trim_matches(|c| c == '"' || c == '\'');
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    match (p, home) {
        ("~", Some(h)) => h,
        (p, Some(h)) if p.starts_with("~/") => h.join(&p[2..]),
        (p, _) => std::path::PathBuf::from(p),
    }
}
fn add_repo(ctx: &Arc<Ctx>, path: &str) -> Result<Value, String> {
    let wanted = expand_home(path);
    let path = std::fs::canonicalize(&wanted).map_err(|_| format!("No folder at {}", wanted.display()))?;
    let top = git(&path, &["rev-parse", "--show-toplevel"])
        .map_err(|_| format!("{} is not inside a Git repository", path.display()))?;
    let path = std::fs::canonicalize(top).map_err(|e| e.to_string())?;
    let path_str = path.to_string_lossy().to_string();
    if let Some(row) = ctx
        .db
        .query("SELECT * FROM repos WHERE path=?1", [&path_str])?
        .into_iter()
        .next()
    {
        return Ok(row);
    }
    let branch = git(
        &path,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .map(|s| s.trim_start_matches("origin/").to_owned())
    .or_else(|| git(&path, &["symbolic-ref", "--short", "HEAD"]).ok())
    .unwrap_or_else(|| "main".into());
    let remote = git(&path, &["remote", "get-url", "origin"]).ok();
    let id = new_id();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    ctx.db.exec("INSERT INTO repos(id,name,path,default_branch,remote_url,added_at) VALUES(?1,?2,?3,?4,?5,?6)", params![id,name,path_str,branch,remote,now()])?;
    let _ = ctx.db.exec("UPDATE repos SET root_commits=?2 WHERE id=?1", params![id, repo_identity(&path).0.join(",")]);
    crate::library::sync_imported_repo_scopes(ctx);
    changed(ctx);
    repo(ctx, &id).ok_or_else(|| "Repository registration failed".into())
}
/// The remote's own default branch as last fetched, read locally: (branch name, remote ref).
/// Prefers `origin` when several remotes say, as `start_point` does.
fn remote_default(repo: &Path) -> Option<(String, String)> {
    let heads = git(repo, &["for-each-ref", "--format=%(refname:short) %(symref:short)", "refs/remotes/*/HEAD"]).ok()?;
    let all: Vec<(String, String)> = heads
        .lines()
        .filter_map(|l| {
            let (head, target) = l.split_once(' ')?;
            let remote = head.strip_suffix("/HEAD").unwrap_or(head);
            let name = target.strip_prefix(&format!("{remote}/"))?;
            Some((name.to_string(), target.to_string()))
        })
        .collect();
    all.iter().find(|x| x.1.starts_with("origin/")).or(all.first()).cloned()
}

/// The commit a new worktree starts from, and the name that led to it. `base` is a commit, a
/// local branch, or a branch this checkout has only from its origin: a checkout that was cloned
/// and then worked on another branch never has its default branch locally.
pub(crate) fn start_point(repo: &Path, base: &str) -> Result<(String, String), String> {
    if base.is_empty() || base.starts_with('-') {
        return Err("Invalid base reference".into());
    }
    for name in [base.to_string(), format!("origin/{base}")] {
        if let Ok(commit) = git(repo, &["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")]) {
            if !commit.is_empty() {
                return Ok((commit, name));
            }
        }
    }
    Err(format!(
        "Agents here start from {base}, and this checkout has no such branch or commit, locally or from origin. Fetch it in the checkout (git fetch origin {base}), or choose another starting branch for this checkout under Repos."
    ))
}

/// The agent's active worktree, after checking that it is a real checkout of the agent's
/// own repository: same git common dir, and the folder is the checkout's top level.
pub fn agent_worktree(ctx: &Ctx, agent_id: &str) -> Result<PathBuf, String> {
    let a = ctx.db.query("SELECT repo_id FROM agents WHERE id=?1", [agent_id])?.into_iter().next().ok_or("unknown agent")?;
    let repo = a["repo_id"].as_str().ok_or("agent has no repo")?;
    let w = ctx
        .db
        .query("SELECT * FROM worktrees WHERE agent_id=?1 AND state='active' ORDER BY created_at DESC LIMIT 1", [agent_id])?
        .into_iter()
        .next()
        .ok_or("Worktree unavailable")?;
    if w["repo_id"].as_str() != Some(repo) {
        return Err("Worktree does not belong to the agent's repository".into());
    }
    let repo_path = ctx.db.query("SELECT path FROM repos WHERE id=?1", [repo])?.into_iter().next().and_then(|r| r["path"].as_str().map(PathBuf::from)).ok_or("unknown repo")?;
    let wt = PathBuf::from(text(&w, "path")?);
    let common = |p: &Path| -> Result<PathBuf, String> {
        let dir = git(p, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        Path::new(dir.trim()).canonicalize().map_err(|_| "Git identity unavailable".into())
    };
    let top = git(&wt, &["rev-parse", "--show-toplevel"])?;
    if common(&repo_path)? != common(&wt)? || Path::new(top.trim()).canonicalize().ok() != wt.canonicalize().ok() {
        return Err("Worktree checkout identity mismatch".into());
    }
    Ok(wt)
}
pub fn create_worktree(
    ctx: &Arc<Ctx>,
    repo_id: &str,
    agent_id: Option<&str>,
    agent_name: &str,
    base: Option<&str>,
) -> Result<Worktree, String> {
    let lock = repo_lock(repo_id);
    let _queue = lock.lock().map_err(|e| e.to_string())?;
    safe_name(agent_name)?;
    if let Some(agent) = agent_id {
        if ctx
            .db
            .query("SELECT id FROM agents WHERE id=?1", [agent])?
            .is_empty()
        {
            return Err("Unknown agent".into());
        }
    }
    let r = repo(ctx, repo_id).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
    let repo_dir = repo_dir(&r)?;
    let repo_path = repo_dir.as_path();
    let base = base
        .or(r["integration_branch"].as_str())
        .unwrap_or(text(&r, "default_branch")?);
    let (base_commit, _) = start_point(repo_path, base)?;
    let id = new_id();
    let short = &id[..8];
    let branch = format!("philium/{agent_name}/{short}");
    let folder: String = text(&r, "name")?
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let parent = ctx
        .root
        .join("worktrees")
        .join(if folder.is_empty() { repo_id } else { &folder });
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    let path = parent.join(format!("{agent_name}-{short}"));
    let handle = path.to_string_lossy().to_string();
    // Register intent before Git touches disk. Failed attempts remain observable in the ledger.
    let resource = crate::reaper::register(
        ctx,
        agent_id,
        "worktree",
        &handle,
        json!({"worktree_id":id,"repo_id":repo_id,"branch":branch,"creating":true}),
    );
    // Try claiming a pre-warmed detached standby worktree at the exact base_commit (~20ms vs 3-6s).
    let standby = parent.join(STANDBY);
    let standby_str = standby.to_string_lossy().to_string();
    let claimed_standby = standby.is_dir()
        && git(&standby, &["rev-parse", "HEAD"]).ok().as_deref() == Some(base_commit.as_str())
        && git(&standby, &["status", "--porcelain"]).ok().is_some_and(|s| s.trim().is_empty())
        && git(repo_path, &["worktree", "move", &standby_str, &handle]).is_ok()
        && git(&path, &["checkout", "-b", &branch]).is_ok();

    let created_res = if claimed_standby {
        Ok(String::new())
    } else {
        git(
            repo_path,
            &["worktree", "add", "-b", &branch, &handle, &base_commit],
        )
    };
    if let Err(e) = created_res {
        let branch_exists = git(
            repo_path,
            &["show-ref", "--verify", &format!("refs/heads/{branch}")],
        )
        .is_ok();
        if path.exists() || branch_exists {
            let _=ctx.db.exec("INSERT INTO worktrees(id,repo_id,agent_id,path,branch,base_commit,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,'failed',?7)",params![id,repo_id,agent_id,handle,branch,base_commit,now()]);
            let _ = ctx.db.exec(
                "UPDATE resources SET state='leaked' WHERE id=?1",
                [&resource],
            );
            ctx.log_event(
                "workspace:partial_create",
                agent_id,
                &json!({"id":id,"resource_id":resource,"error":e}),
            );
            changed(ctx);
        } else {
            crate::reaper::release(ctx, &resource);
        }
        return Err(e);
    }
    if let Err(e) = ctx.db.exec("INSERT INTO worktrees(id,repo_id,agent_id,path,branch,base_commit,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![id,repo_id,agent_id,handle,branch,base_commit,now()]) {
        let removed = git(repo_path, &["worktree","remove","--force",&handle]);
        if removed.is_ok() { let _ = git(repo_path, &["branch","-D",&branch]); crate::reaper::release(ctx,&resource); }
        else { let _ = ctx.db.exec("UPDATE resources SET state='leaked' WHERE id=?1", [&resource]); }
        return Err(e);
    }
    ctx.db.exec(
        "UPDATE resources SET meta=?1 WHERE id=?2",
        params![
            json!({"worktree_id":id,"repo_id":repo_id,"branch":branch}).to_string(),
            resource
        ],
    )?;
    changed(ctx);
    ctx.log_event(
        "workspace:create",
        agent_id,
        &json!({"id":id,"path":path,"branch":branch,"standby":claimed_standby}),
    );
    #[cfg(not(test))]
    warm_standby_async(ctx.clone(), repo_id.to_string());
    Ok(Worktree {
        id,
        repo_id: repo_id.into(),
        path,
        branch,
        base_commit,
    })
}

/// Folder name of the spare worktree Philium keeps ready in each repo's worktree folder.
/// It belongs to Philium, not to an agent, so the reaper must not treat it as an orphan.
pub const STANDBY: &str = "_standby";

/// Best-effort background refill of one detached-HEAD standby worktree per repo so the next
/// agent spawn can claim it via `git worktree move` (~20ms) instead of a full checkout.
#[cfg(not(test))]
fn warm_standby_async(ctx: Arc<Ctx>, repo_id: String) {
    std::thread::spawn(move || {
        let lock = repo_lock(&repo_id);
        let Ok(_guard) = lock.try_lock() else { return; };
        let Some(r) = repo(&ctx, &repo_id) else { return; };
        let Ok(repo_dir) = repo_dir(&r) else { return; };
        let base = r["integration_branch"]
            .as_str()
            .or(r["default_branch"].as_str())
            .unwrap_or("main");
        let Ok((base_commit, _)) = start_point(&repo_dir, base) else { return; };
        let folder: String = r["name"]
            .as_str()
            .unwrap_or(&repo_id)
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let parent = ctx
            .root
            .join("worktrees")
            .join(if folder.is_empty() { repo_id.as_str() } else { folder.as_str() });
        if std::fs::create_dir_all(&parent).is_err() {
            return;
        }
        let standby = parent.join(STANDBY);
        let standby_str = standby.to_string_lossy().to_string();
        if standby.is_dir() {
            if git(&standby, &["rev-parse", "HEAD"]).ok().as_deref() == Some(base_commit.as_str())
                && git(&standby, &["status", "--porcelain"]).ok().is_some_and(|s| s.trim().is_empty())
            {
                return;
            }
            let _ = git(&repo_dir, &["worktree", "remove", "--force", &standby_str]);
        }
        let _ = git(&repo_dir, &["worktree", "add", "--detach", &standby_str, &base_commit]);
    });
}
pub fn worktree_status(ctx: &Arc<Ctx>, id: &str) -> Result<Value, String> {
    let w = worktree(ctx, id)?;
    let path = Path::new(text(&w, "path")?);
    let st = parse_porcelain_v2(&git(
        path,
        &["status", "--porcelain=v2", "--branch", "--untracked-files=all"],
    )?);
    let r = repo(ctx, text(&w, "repo_id")?).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
    let target = r["integration_branch"]
        .as_str()
        .or(r["default_branch"].as_str())
        .unwrap_or("main");
    let upstream = st.upstream;
    let (ahead, behind, unmerged) = if let (Some(a), Some(b)) = (st.ahead, st.behind) {
        let unm = git(path, &["rev-list", "--count", &format!("{target}..HEAD")])?
            .parse::<u64>()
            .unwrap_or(0);
        (a, b, unm)
    } else {
        let comparison = upstream.as_deref().unwrap_or(target);
        let counts = git(
            path,
            &[
                "rev-list",
                "--left-right",
                "--count",
                &format!("{comparison}...HEAD"),
            ],
        )?;
        let mut n = counts
            .split_whitespace()
            .filter_map(|v| v.parse::<u64>().ok());
        let b = n.next().unwrap_or(0);
        let a = n.next().unwrap_or(0);
        let unm = if comparison == target {
            a
        } else {
            git(path, &["rev-list", "--count", &format!("{target}..HEAD")])?
                .parse::<u64>()
                .unwrap_or(0)
        };
        (a, b, unm)
    };
    let unpushed = git(
        path,
        &[
            "rev-list",
            "--count",
            "HEAD",
            &format!("^{}", text(&w, "base_commit")?),
            "--not",
            "--remotes",
        ],
    )?
    .parse::<u64>()
    .unwrap_or(0);
    let last = git(path, &["log", "-1", "--format=%H%n%s%n%an%n%ct"])?;
    let mut last = last.lines();
    let is_dirty = !st.dirty_files.is_empty();
    Ok(
        json!({"id":id,"dirty":is_dirty,"dirty_files":st.dirty_files,"unpushed_commits":unpushed,"unmerged_commits":unmerged,"ahead":ahead,"behind":behind,"upstream":upstream,"unsaved":is_dirty || unpushed>0 || unmerged>0,"last_commit":{"hash":last.next(),"subject":last.next(),"author":last.next(),"timestamp":last.next()}}),
    )
}
pub fn remove_worktree(ctx: &Arc<Ctx>, id: &str, force: bool) -> Result<(), String> {
    let w = worktree(ctx, id)?;
    let lock = repo_lock(text(&w, "repo_id")?);
    let _queue = lock.lock().map_err(|e| e.to_string())?;
    let path = Path::new(text(&w, "path")?);
    let root = std::fs::canonicalize(ctx.root.join("worktrees")).map_err(|e| e.to_string())?;
    if !path.starts_with(ctx.root.join("worktrees")) {
        return Err("Worktree registry path is outside Philium".into());
    }
    if std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err("Refusing to remove a symlink worktree".into());
    }
    if path.exists()
        && !std::fs::canonicalize(path)
            .map_err(|e| e.to_string())?
            .starts_with(&root)
    {
        return Err("Refusing to remove a worktree outside Philium".into());
    }
    let r = repo(ctx, text(&w, "repo_id")?).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
    let repo_dir = repo_dir(&r)?;
    let repo_path = repo_dir.as_path();
    if path.exists() {
        if !force && worktree_status(ctx, id)?["unsaved"] == true {
            return Err("Worktree has unsaved work (dirty, unpushed or unmerged). Explicit confirmation required".into());
        }
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(text(&w, "path")?);
        git(repo_path, &args)?;
    } else {
        if !force {
            return Err(
                "Worktree is missing. Confirm removal to clean its branch and registry".into(),
            );
        }
        let registered = git(repo_path, &["worktree", "list", "--porcelain"])?;
        // Git lists the real path. A root reached through a symlink (macOS /var) must still match.
        let real = path
            .parent()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .zip(path.file_name())
            .map(|(p, n)| p.join(n));
        let listed = registered
            .lines()
            .filter_map(|l| l.strip_prefix("worktree "))
            .find(|l| Path::new(l) == path || real.as_deref() == Some(Path::new(l)));
        if let Some(listed) = listed {
            git(repo_path, &["worktree", "remove", "--force", listed])?;
        }
    }
    let branch = text(&w, "branch")?;
    if branch.starts_with("philium/")
        && git(
            repo_path,
            &["show-ref", "--verify", &format!("refs/heads/{branch}")],
        )
        .is_ok()
    {
        // The safety check above uses the configured integration target, not the main checkout's HEAD.
        if let Err(e) = git(repo_path, &["branch", "-D", branch]) {
            let _ = ctx.db.exec(
                "UPDATE resources SET state='leaked' WHERE kind='worktree' AND handle=?1",
                [text(&w, "path")?],
            );
            return Err(e);
        }
    }
    ctx.db.exec("UPDATE resources SET state='released',released_at=?1 WHERE kind='worktree' AND handle=?2 AND state!='released'",params![now(),text(&w,"path")?])?;
    ctx.db.exec("DELETE FROM worktrees WHERE id=?1", [id])?;
    ctx.log_event(
        "workspace:remove",
        w["agent_id"].as_str(),
        &json!({"id":id,"force":force}),
    );
    changed(ctx);
    Ok(())
}
fn list_worktrees(ctx: &Arc<Ctx>, repo_id: Option<&str>) -> Result<Value, String> {
    let mut rows = ctx.db.query("SELECT w.*,a.name AS agent_name FROM worktrees w LEFT JOIN agents a ON w.agent_id=a.id WHERE (?1 IS NULL OR w.repo_id=?1) ORDER BY w.created_at DESC",params![repo_id])?;
    let cache_key = (ctx.root.clone(), format!("worktrees:{}", repo_id.unwrap_or("*")));
    let fp = paths_fingerprint(rows.iter().filter_map(|r| r["path"].as_str()));
    let cache = STATUS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(g) = cache.lock() {
        if let Some((t, cached_fp, val)) = g.get(&cache_key) {
            if t.elapsed() < STATUS_CACHE_TTL && *cached_fp == fp {
                return Ok(val.clone());
            }
        }
    }
    for row in &mut rows {
        row["status"] = worktree_status(ctx, text(row, "id")?)
            .unwrap_or_else(|e| json!({"error":e,"unsaved":true}));
    }
    let out = json!(rows);
    if let Ok(mut g) = cache.lock() {
        g.insert(cache_key, (Instant::now(), fp, out.clone()));
    }
    Ok(out)
}
/// Reconcile a lost ledger row only when Git proves the checkout belongs to a registered repo.
pub(crate) fn recover_worktree(ctx: &Arc<Ctx>, path: &Path) -> Result<String, String> {
    let lock = repo_lock(&format!("recover:{}", path.to_string_lossy()));
    let _q = lock.lock().map_err(|e| e.to_string())?;
    if let Some(row) = ctx
        .db
        .query(
            "SELECT id FROM worktrees WHERE path=?1",
            [path.to_string_lossy().as_ref()],
        )?
        .first()
    {
        return Ok(text(row, "id")?.into());
    }
    let root = std::fs::canonicalize(ctx.root.join("worktrees")).map_err(|e| e.to_string())?;
    let canonical = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    if canonical == root || !canonical.starts_with(&root) || !path.join(".git").is_file() {
        return Err("Not a managed Git worktree".into());
    }
    let branch = git(path, &["symbolic-ref", "--short", "HEAD"])?;
    if !branch.starts_with("philium/") {
        return Err("Orphan branch is not owned by Philium".into());
    }
    let common = git(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = std::fs::canonicalize(common).map_err(|e| e.to_string())?;
    let mut matched = None;
    for r in ctx.db.query("SELECT * FROM repos", [])? {
        let p = Path::new(text(&r, "path")?);
        if let Ok(c) = git(
            p,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ) {
            if std::fs::canonicalize(c).ok().as_ref() == Some(&common) {
                matched = Some(r);
                break;
            }
        }
    }
    let r = matched.ok_or("Orphan does not belong to a registered repository")?;
    let base = r["integration_branch"]
        .as_str()
        .or(r["default_branch"].as_str())
        .ok_or("Repository has no base")?;
    let base = git(path, &["merge-base", base, "HEAD"])?;
    let id = new_id();
    let owner = branch.split('/').nth(1).unwrap_or("");
    let agent = ctx
        .db
        .query("SELECT id FROM agents WHERE name=?1", [owner])?
        .first()
        .and_then(|r| r["id"].as_str())
        .map(str::to_owned);
    ctx.db.exec("INSERT INTO worktrees(id,repo_id,agent_id,path,branch,base_commit,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![id,text(&r,"id")?,agent,path.to_string_lossy(),branch,base,now()])?;
    ctx.log_event(
        "workspace:recovered",
        agent.as_deref(),
        &json!({"id":id,"path":path}),
    );
    changed(ctx);
    Ok(id)
}
fn cap(mut s: String) -> (String, bool) {
    let truncated = s.len() > DIFF_CAP;
    if truncated {
        let mut n = DIFF_CAP;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
    (s, truncated)
}
pub async fn call(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    if method == "pr_create" {
        let w = worktree(ctx, &arg_str(&args, "worktree_id")?)?;
        return crate::publish::pr(Path::new(text(&w, "path")?), &arg_str(&args, "base")?, &arg_str(&args, "title")?,
            args["body"].as_str().unwrap_or(""), &arg_str(&args, "github_login")?, &arg_str(&args, "github_origin")?).await;
    }
    // Blocking Git never occupies an async runtime worker.
    let ctx = ctx.clone();
    let method = method.to_owned();
    let include_prs = method == "landscape" && args["include_prs"].as_bool().unwrap_or(true);
    let mut result = tokio::task::spawn_blocking(move || dispatch(&ctx, &method, args))
        .await
        .map_err(|e| e.to_string())??;
    if include_prs {
        let prs = github_prs(result["remote_url"].as_str().unwrap_or("")).await;
        result["prs"] = prs;
    }
    Ok(result)
}
/// Rows from `for-each-ref` (see `branches`). Skips symbolic `<remote>/HEAD`.
fn parse_branches(out: &str) -> Vec<Value> {
    out.lines()
        .filter_map(|l| {
            let p: Vec<&str> = l.splitn(7, '\t').collect();
            let full = *p.first()?;
            let remote = full.starts_with("refs/remotes/");
            if remote && full.ends_with("/HEAD") {
                return None;
            }
            Some(json!({
                "name": p.get(1),
                "commit": p.get(2),
                "upstream": p.get(3).filter(|s| !s.is_empty()),
                "current": p.get(4) == Some(&"*"),
                "date": p.get(5).and_then(|s| s.parse::<i64>().ok()).map(|s| s * 1000),
                "subject": p.get(6).copied().unwrap_or(""),
                "remote": remote,
            }))
        })
        .collect()
}
fn dispatch(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    match method {
        "overview" => {
            let id = arg_str(&args, "repo_id")?;
            let r = repo(ctx, &id).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
            // IDs only. No host scan, kubeconfig access, Git invocation, or legacy name inference.
            let tasks = ctx.db.query("SELECT id,title,status,owner,assigned FROM tasks WHERE repo_id=?1 AND status NOT IN ('done','cancelled') AND board_cleared=0 ORDER BY updated_at DESC,id LIMIT 21", [&id])?;
            // Attention (waiting, failed, clashes) and coordinators are judged over every agent with the
            // same live projection as the Agents screen. Only the displayed preview list is capped.
            let all_agents = crate::agents::enrich_rows(ctx, ctx.db.query("SELECT * FROM agents WHERE repo_id=?1 ORDER BY CASE state WHEN 'waiting' THEN 0 WHEN 'failed' THEN 1 ELSE 2 END,last_active_at DESC,id", [&id])?);
            let slim = |a: &Value| json!({"id":a["id"],"name":a["name"],"state":a["state"],"role":a["role"],"error":a["error"],"warnings":a["warnings"]});
            let needs: Vec<Value> = all_agents.iter().filter(|a| matches!(a["state"].as_str(), Some("waiting" | "failed")) || a["warnings"].as_array().is_some_and(|w| w.iter().any(|w| w["kind"] == "clash"))).map(slim).collect();
            let coordinators: Vec<Value> = all_agents.iter().filter(|a| matches!(a["role"].as_str(), Some("orchestrator" | "coordinator"))).map(slim).collect();
            let agents: Vec<Value> = all_agents.iter().take(21).map(slim).collect();
            let worktrees = ctx.db.query("SELECT id,branch,path,state FROM worktrees WHERE repo_id=?1 ORDER BY created_at DESC,id LIMIT 21", [&id])?;
            let resources = ctx.db.query("SELECT r.id,r.kind,r.handle,r.state,COALESCE(a.name,json_extract(r.meta,'$.agent_name'),'Removed agent') AS owner FROM resources r LEFT JOIN agents a ON a.id=r.agent_id WHERE COALESCE(r.repo_id,a.repo_id)=?1 AND r.state!='released' ORDER BY CASE r.state WHEN 'leaked' THEN 0 ELSE 1 END,r.created_at DESC,r.id LIMIT 21", [&id])?;
            Ok(json!({"repo_id":id,"path":r["path"],"tasks":tasks,"agents":agents,"agent_total":all_agents.len(),"attention":needs,"coordinators":coordinators,"worktrees":worktrees,"resources":resources,"pilot":crate::pilot::active()}))
        }
        "repos_list" => {
            let mut rows = ctx.db.query("SELECT r.*,(SELECT count(*) FROM worktrees w WHERE w.repo_id=r.id) AS worktree_count FROM repos r ORDER BY name", [])?;
            let cache_key = (ctx.root.clone(), "repos_list".to_string());
            let fp = paths_fingerprint(rows.iter().filter_map(|r| r["path"].as_str()));
            let cache = STATUS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            if let Ok(g) = cache.lock() {
                if let Some((t, cached_fp, val)) = g.get(&cache_key) {
                    if t.elapsed() < STATUS_CACHE_TTL && *cached_fp == fp {
                        return Ok(val.clone());
                    }
                }
            }
            for r in &mut rows {
                let p = match repo_dir(r) {
                    Ok(p) => p,
                    Err(e) => {
                        r["missing"] = json!(true);
                        r["dirty"] = json!(false);
                        r["error"] = json!(e);
                        continue;
                    }
                };
                let p = p.as_path();
                if r["remote_url"].is_null() {
                    if let Ok(u) = git(p, &["remote", "get-url", "origin"]) {
                        r["remote_url"] = json!(u);
                    }
                }
                if r["root_commits"].is_null() {
                    let roots = repo_identity(p).0.join(",");
                    if !roots.is_empty() {
                        let _ = ctx.db.exec("UPDATE repos SET root_commits=?2 WHERE id=?1", params![text(r, "id")?, roots]);
                    }
                }
                match git(p, &["status", "--porcelain=v2", "--branch", "--untracked-files=all"]) {
                    Ok(out) => {
                        let st = parse_porcelain_v2(&out);
                        r["branch"] = json!(st.branch);
                        r["dirty"] = json!(!st.dirty_files.is_empty());
                        r["dirty_count"] = json!(st.dirty_files.len());
                        r["dirty_files"] = json!(st.dirty_files);
                    }
                    Err(e) => {
                        r["branch"] = json!("");
                        r["dirty"] = json!(true);
                        r["error"] = json!(e);
                    }
                }
                // Say when the remote moved its default on, so the user can choose; never change it for them.
                if let Some(d) = remote_default(p).filter(|d| Some(d.0.as_str()) != r["default_branch"].as_str()) {
                    let own = r["default_branch"].as_str().and_then(|b| start_point(p, b).ok()).map(|x| x.1);
                    let behind = own.as_deref().and_then(|o| git(p, &["rev-list", "--count", &format!("{o}..{}", d.1)]).ok()).and_then(|n| n.trim().parse::<u64>().ok());
                    r["remote_default"] = json!(d.0);
                    r["default_missing"] = json!(own.is_none());
                    r["default_behind"] = json!(behind);
                }
            }
            let out = json!(rows);
            if let Ok(mut g) = cache.lock() {
                g.insert(cache_key, (Instant::now(), fp, out.clone()));
            }
            Ok(out)
        }
        "repo_add" => {
            let path = arg_str(&args, "path")?;
            let lock = repo_lock(&format!("add:{path}"));
            let _q = lock.lock().map_err(|e| e.to_string())?;
            add_repo(ctx, &path)
        }
        "repo_clone" => {
            let url = arg_str(&args, "url")?;
            if url.starts_with('-') || url.trim().is_empty() || url.starts_with("ext::") {
                return Err("Invalid clone URL".into());
            }
            let inferred = url
                .trim_end_matches('/')
                .rsplit(['/', ':'])
                .next()
                .unwrap_or("repo")
                .trim_end_matches(".git");
            let name = arg_opt_str(&args, "name").unwrap_or_else(|| inferred.into());
            safe_name(&name)?;
            let path = ctx.root.join("repos").join(&name);
            if path.exists() {
                return Err("Clone destination already exists".into());
            }
            std::fs::create_dir_all(ctx.root.join("repos")).map_err(|e| e.to_string())?;
            // Network git clone runs without holding any repository lock.
            git(
                &ctx.root.join("repos"),
                &["clone", "--", &url, &path.to_string_lossy()],
            )?;
            let ps = path.to_string_lossy().to_string();
            let lock = repo_lock(&format!("add:{ps}"));
            let _q = lock.lock().map_err(|e| e.to_string())?;
            add_repo(ctx, &ps)
        }
        "repo_remove" => {
            let id = arg_str(&args, "id")?;
            let lock = repo_lock(&id);
            let _q = lock.lock().map_err(|e| e.to_string())?;
            if !ctx
                .db
                .query("SELECT id FROM worktrees WHERE repo_id=?1", [&id])?
                .is_empty()
            {
                return Err("Remove managed worktrees before unregistering this repository".into());
            }
            ctx.db.exec("DELETE FROM repos WHERE id=?1", [id])?;
            changed(ctx);
            Ok(Value::Null)
        }
        "repo_set" => {
            let id = arg_str(&args, "id")?;
            let lock = repo_lock(&id);
            let _q = lock.lock().map_err(|e| e.to_string())?;
            let r = repo(ctx, &id).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
            for key in ["default_branch", "integration_branch"] {
                if let Some(v) = args.get(key) {
                    if !v.is_null() || key == "default_branch" {
                        let name = v.as_str().ok_or("Branch must be text")?;
                        git(
                            Path::new(text(&r, "path")?),
                            &["check-ref-format", "--branch", name],
                        )?;
                        start_point(Path::new(text(&r, "path")?), name)?;
                    }
                    ctx.db.exec(
                        &format!("UPDATE repos SET {key}=?1 WHERE id=?2"),
                        params![v.as_str(), id],
                    )?;
                }
            }
            changed(ctx);
            Ok(repo(ctx, &id).unwrap())
        }
        "refresh_branches" | "branches_refresh" => {
            let id = arg_str(&args, "repo_id")?;
            let r = repo(ctx, &id).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
            let lock = repo_lock(&id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let dir = repo_dir(&r)?;
            let account = crate::agents::account_git_env(ctx, r["remote_url"].as_str().unwrap_or(""));
            let remote = refresh_branches(&dir, Duration::from_secs(30), &account)?;
            // Best-effort sync of `<remote>/HEAD` so worktrees don't stay stuck on a retired default branch.
            if git(&dir, &["remote", "set-head", &remote, "--auto"]).is_ok() {
                if let Ok(sym) = git(&dir, &["symbolic-ref", "--quiet", "--short", &format!("refs/remotes/{remote}/HEAD")]) {
                    let prefix = format!("{remote}/");
                    let head_branch = sym.strip_prefix(&prefix).unwrap_or(&sym).trim();
                    if !head_branch.is_empty() && r["default_branch"].as_str() != Some(head_branch) {
                        let _ = ctx.db.exec("UPDATE repos SET default_branch=?2 WHERE id=?1", params![id, head_branch]);
                    }
                }
            }
            changed(ctx);
            Ok(json!({"remote": remote}))
        }
        "branches" => {
            let r = repo(ctx, &arg_str(&args, "repo_id")?).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
            let s = git(
                &repo_dir(&r)?,
                &[
                    "for-each-ref",
                    "--sort=-committerdate",
                    "--format=%(refname)%09%(refname:short)%09%(objectname)%09%(upstream:short)%09%(HEAD)%09%(committerdate:unix)%09%(contents:subject)",
                    "refs/heads",
                    "refs/remotes",
                ],
            )?;
            Ok(json!(parse_branches(&s)))
        }
        "relocate" => relocate(ctx, &arg_str(&args, "repo_id")?, &arg_str(&args, "path")?),
        "worktrees" => list_worktrees(ctx, args["repo_id"].as_str()),
        "worktree_status" => worktree_status(ctx, &arg_str(&args, "id")?),
        "worktree_create" => Ok(json!(create_worktree(
            ctx,
            &arg_str(&args, "repo_id")?,
            None,
            &arg_str(&args, "name")?,
            None
        )?)),
        "worktree_remove" => {
            remove_worktree(
                ctx,
                &arg_str(&args, "id")?,
                args["force"].as_bool().unwrap_or(false),
            )?;
            Ok(Value::Null)
        }
        "diff" => {
            let w = worktree(ctx, &arg_str(&args, "worktree_id")?)?;
            let path = Path::new(text(&w, "path")?);
            let base = text(&w, "base_commit")?;
            let (stat, s) = cap(git(path, &["diff", "--no-ext-diff", "--stat", base, "--"])?);
            let (patch, p) = cap(git(
                path,
                &["diff", "--no-ext-diff", "--no-textconv", base, "--"],
            )?);
            // New files the agent has not added yet are part of its result. They are listed, and
            // small text files are shown in full, so "no changes" never hides fresh work.
            let listed = git(path, &["ls-files", "--others", "--exclude-standard", "--"]).unwrap_or_default();
            let untracked: Vec<&str> = listed.lines().filter(|l| !l.is_empty()).take(200).collect();
            let (mut stat, mut patch, mut cut) = (stat, patch, s || p || listed.lines().count() > 200);
            for name in &untracked {
                let file = path.join(name);
                let shown = std::fs::symlink_metadata(&file).ok().filter(|m| m.is_file() && m.len() <= 16384)
                    .and_then(|_| std::fs::read(&file).ok())
                    .filter(|b| !b.contains(&0))
                    .and_then(|b| String::from_utf8(b).ok());
                stat.push_str(&format!("{}{name} (new, not added)\n", if stat.is_empty() || stat.ends_with('\n') { " " } else { "\n " }));
                match shown {
                    Some(text) if patch.len() + text.len() < 200_000 => {
                        let n = text.lines().count();
                        patch.push_str(&format!("{}diff --git a/{name} b/{name}\nnew file mode 100644\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1,{n} @@\n", if patch.is_empty() || patch.ends_with('\n') { "" } else { "\n" }));
                        for line in text.lines() {
                            patch.push('+');
                            patch.push_str(line);
                            patch.push('\n');
                        }
                    }
                    _ => cut = true,
                }
            }
            let mut out = json!({"stat":stat,"patch":patch,"truncated":cut,"untracked":untracked,"note":"New files that are not added yet are listed. Small text files are shown in full."});
            // The same patch as `git diff` piped through delta, when delta is installed.
            if args["render"] == "delta" && !patch.is_empty() {
                match crate::inspect::render_delta(&patch) {
                    Ok((ansi, capped)) => { out["delta"] = json!(ansi); out["delta_truncated"] = json!(capped); }
                    Err(notice) => out["delta_notice"] = json!(notice),
                }
            }
            Ok(out)
        }
        // Composer @-mentions: list a worktree's files and read one, bounded and private-safe.
        "files" => {
            let w = worktree(ctx, &arg_str(&args, "worktree_id")?)?;
            crate::inspect::files(Path::new(text(&w, "path")?))
        }
        "source" => {
            let w = worktree(ctx, &arg_str(&args, "worktree_id")?)?;
            crate::inspect::source(Path::new(text(&w, "path")?), &arg_str(&args, "path")?)
        }
        "hunks" => {
            let w = worktree(ctx, &arg_str(&args, "worktree_id")?)?;
            crate::hunks::list(Path::new(text(&w, "path")?), args["layer"].as_str().unwrap_or("unstaged"))
        }
        "hunk_apply" => {
            let w = worktree(ctx, &arg_str(&args, "worktree_id")?)?;
            let lock = repo_lock(text(&w, "repo_id")?);
            let _queue = lock.lock().map_err(|e| e.to_string())?;
            let r = crate::hunks::apply(
                Path::new(text(&w, "path")?),
                &arg_str(&args, "layer")?,
                &arg_str(&args, "op")?,
                &arg_str(&args, "id")?,
            )?;
            changed(ctx);
            Ok(r)
        }
        "publish_state" | "commit" | "push" => {
            let w = worktree(ctx, &arg_str(&args, "worktree_id")?)?;
            let path = Path::new(text(&w, "path")?);
            if method == "publish_state" {
                let mut state = crate::publish::state(path)?;
                match crate::publish::pr_target(path) {
                    Ok((_, origin)) => {
                        state["github_login"] = json!(crate::release::release_intake::selected_login(&origin));
                        state["github_origin"] = json!(origin);
                    }
                    Err(error) => state["github_error"] = json!(error),
                }
                return Ok(state);
            }
            let lock = repo_lock(text(&w, "repo_id")?);
            let _queue = lock.lock().map_err(|e| e.to_string())?;
            let r = match method {
                "commit" => {
                    let paths: Vec<String> = args["paths"].as_array().map(|a| a.iter().filter_map(|p| p.as_str().map(str::to_string)).collect()).unwrap_or_default();
                    crate::publish::commit(path, &paths, &arg_str(&args, "message")?, args["expect_head"].as_str())
                }
                "push" => {
                    let url = repo(ctx, text(&w, "repo_id")?).and_then(|r| r["remote_url"].as_str().map(str::to_string)).unwrap_or_default();
                    crate::publish::push(path, &crate::agents::account_git_env(ctx, &url))
                }
                _ => unreachable!(),
            }?;
            changed(ctx);
            Ok(r)
        }
        "log" => {
            let row = if let Some(id) = args["worktree_id"].as_str() {
                worktree(ctx, id)?
            } else {
                repo(ctx, &arg_str(&args, "repo_id")?).ok_or_else(|| crate::ctx::not_found("Unknown repository"))?
            };
            let limit = args["limit"]
                .as_u64()
                .unwrap_or(50)
                .clamp(1, 200)
                .to_string();
            let s = git(
                Path::new(text(&row, "path")?),
                &["log", "-n", &limit, "--format=%H%x09%an%x09%ct%x09%s"],
            )?;
            Ok(json!(s.lines().map(|l|{let p=l.splitn(4,'\t').collect::<Vec<_>>();json!({"hash":p.first(),"author":p.get(1),"timestamp":p.get(2),"subject":p.get(3)})}).collect::<Vec<_>>()))
        }
        "open_in" => {
            let path = std::fs::canonicalize(arg_str(&args, "path")?).map_err(|e| e.to_string())?;
            let app = arg_str(&args, "app")?;
            let mut c = Command::new("open");
            match app.as_str() {
                "finder" => {}
                "terminal" => {
                    c.args(["-a", "Terminal"]);
                }
                "editor" => {
                    c.args(["-a", "Visual Studio Code"]);
                }
                _ => return Err("Unknown application".into()),
            };
            if !c.arg(path).status().map_err(|e| e.to_string())?.success() {
                return Err("Application could not be opened".into());
            }
            Ok(Value::Null)
        }
        "landscape" => repo_landscape(ctx, &arg_str(&args, "repo_id")?),
        _ => Err(format!("workspace.{method}: unknown method")),
    }
}

/// Parse `git worktree list --porcelain` on `repo_path` into `(path, branch, head_sha)`.
/// Discovers all existing worktrees on disk (main checkout, Philium-managed, and external checkouts).
pub fn git_worktrees(repo_path: &Path) -> Vec<(PathBuf, String, String)> {
    let Ok(out) = git(repo_path, &["worktree", "list", "--porcelain"]) else {
        return vec![];
    };
    let mut res = vec![];
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_head = String::new();
    let mut cur_branch = String::new();
    let flush = |res: &mut Vec<(PathBuf, String, String)>, p: Option<PathBuf>, b: &str, h: &str| {
        if let Some(p) = p {
            if p.is_dir() {
                let branch = if b.is_empty() {
                    format!("detached@{}", &h[..h.len().min(7)])
                } else {
                    b.to_string()
                };
                res.push((p, branch, h.to_string()));
            }
        }
    };
    for line in out.lines() {
        if line.is_empty() {
            flush(&mut res, cur_path.take(), &cur_branch, &cur_head);
            cur_head.clear();
            cur_branch.clear();
        } else if let Some(w) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(w));
        } else if let Some(h) = line.strip_prefix("HEAD ") {
            cur_head = h.trim().to_string();
        } else if let Some(b) = line.strip_prefix("branch ") {
            cur_branch = b.trim().trim_start_matches("refs/heads/").to_string();
        }
    }
    flush(&mut res, cur_path.take(), &cur_branch, &cur_head);
    res
}

fn path_status(path: &Path, target: &str) -> Value {
    let st = git(path, &["status", "--porcelain=v2", "--branch", "--untracked-files=all"])
        .map(|s| parse_porcelain_v2(&s))
        .unwrap_or_default();
    let counts = git(path, &["rev-list", "--left-right", "--count", &format!("{target}...HEAD")]).unwrap_or_default();
    let mut n = counts.split_whitespace().filter_map(|v| v.parse::<u64>().ok());
    let behind = n.next().unwrap_or(0);
    let ahead = n.next().unwrap_or(0);
    let last = git(path, &["log", "-1", "--format=%H%n%s%n%an%n%ct"]).unwrap_or_default();
    let mut l = last.lines();
    let dirty_count = st.dirty_files.len();
    json!({
        "dirty": dirty_count > 0,
        "dirty_count": dirty_count,
        "dirty_files": st.dirty_files.into_iter().take(40).collect::<Vec<_>>(),
        "ahead": ahead,
        "behind": behind,
        "last_commit": {
            "hash": l.next().unwrap_or(""),
            "subject": l.next().unwrap_or(""),
            "author": l.next().unwrap_or(""),
            "timestamp": l.next().unwrap_or(""),
        }
    })
}

/// Discover all worktrees of `repo_id` (main checkout + Philium-managed + pre-existing external git worktrees).
pub fn discover_worktrees(ctx: &Ctx, repo_id: &str) -> Result<Vec<Value>, String> {
    let r = ctx.db.query("SELECT * FROM repos WHERE id=?1", [repo_id])?.into_iter().next().ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
    let repo_path = repo_dir(&r)?;
    let target = r["integration_branch"]
        .as_str()
        .or(r["default_branch"].as_str())
        .unwrap_or("main");
    let main_canon = std::fs::canonicalize(&repo_path).unwrap_or_else(|_| repo_path.clone());
    let managed = ctx.db.query(
        "SELECT w.*, a.name AS agent_name FROM worktrees w LEFT JOIN agents a ON a.id=w.agent_id WHERE w.repo_id=?1",
        [repo_id],
    )?;
    let mut by_canon: std::collections::HashMap<PathBuf, Value> = std::collections::HashMap::new();
    for m in managed {
        if let Some(ps) = m["path"].as_str() {
            let p = PathBuf::from(ps);
            let canon = std::fs::canonicalize(&p).unwrap_or(p);
            by_canon.insert(canon, m);
        }
    }
    let mut out = vec![];
    for (p, branch, head) in git_worktrees(&repo_path) {
        let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        let st = path_status(&p, target);
        if let Some(m) = by_canon.remove(&canon) {
            out.push(json!({
                "id": m["id"],
                "repo_id": repo_id,
                "path": p.to_string_lossy(),
                "branch": branch,
                "head": head,
                "kind": "philium",
                "agent_id": m["agent_id"],
                "agent_name": m["agent_name"],
                "status": st,
            }));
        } else if canon == main_canon {
            out.push(json!({
                "id": format!("local:{repo_id}"),
                "repo_id": repo_id,
                "path": p.to_string_lossy(),
                "branch": branch,
                "head": head,
                "kind": "main",
                "agent_id": Value::Null,
                "agent_name": "Main checkout",
                "status": st,
            }));
        } else {
            let dir_name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "external".into());
            out.push(json!({
                "id": format!("ext:{repo_id}:{dir_name}"),
                "repo_id": repo_id,
                "path": p.to_string_lossy(),
                "branch": branch,
                "head": head,
                "kind": "external",
                "agent_id": Value::Null,
                "agent_name": format!("External ({dir_name})"),
                "status": st,
            }));
        }
    }
    Ok(out)
}

fn empty_prs() -> Value {
    json!({ "open": [], "recently_merged": [] })
}

// The executable override is only passed by the hermetic tests, never by an RPC or environment setting.
async fn github_pr_json(origin: &str, token: &str, args: &[&str], secs: u64, fake: Option<&str>) -> Result<Value, String> {
    let repo = format!("github.com/{origin}");
    let args = [args, &["--repo", &repo]].concat();
    let out = match fake {
        Some(exe) => crate::release::release_intake::run_github_at(exe, &args, None, Some(token), secs).await?,
        None => crate::release::release_intake::run_github(&args, None, Some(token), secs).await?,
    };
    serde_json::from_str(&out).map_err(|_| "Invalid GitHub pull request response".into())
}

pub(crate) async fn github_prs(remote: &str) -> Value {
    if crate::release::release_intake::fixture_origin().is_some() {
        return empty_prs();
    }
    let Ok(origin) = crate::release::release_intake::origin_of(remote) else { return empty_prs() };
    let Ok(token) = crate::release::release_intake::github_cli_read_token(&origin).await else { return empty_prs() };
    github_prs_as(&origin, &token, None).await
}

async fn github_prs_as(origin: &str, token: &str, fake: Option<&str>) -> Value {
    use sha2::{Digest, Sha256};
    use std::{collections::HashMap, sync::OnceLock, time::{Duration, Instant}};
    type PrCache = HashMap<(String, [u8; 32]), (Instant, Value)>;
    static CACHE: OnceLock<Mutex<PrCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    // Scope the cache to the effective credential, not the checkout, active CLI login or a raw token.
    let key = (origin.to_string(), Sha256::digest(token.as_bytes()).into());
    if let Ok(mut g) = cache.lock() {
        g.retain(|_, (checked, _)| checked.elapsed() < Duration::from_secs(60));
        if let Some((_, prs)) = g.get(&key) {
            return prs.clone();
        }
    }
    let (open, merged) = tokio::join!(
        github_pr_json(origin, token, &[
            "pr", "list", "--state", "open", "--limit", "15", "--json",
            "number,title,headRefName,baseRefName,author,isDraft,reviewDecision,updatedAt,url",
        ], 4, fake),
        github_pr_json(origin, token, &[
            "pr", "list", "--state", "merged", "--limit", "5", "--json",
            "number,title,headRefName,baseRefName,author,mergedAt,url",
        ], 3, fake),
    );
    let open = open.ok().filter(Value::is_array);
    let merged = merged.ok().filter(Value::is_array);
    let complete = open.is_some() && merged.is_some();
    let prs = json!({ "open": open.unwrap_or_else(|| json!([])), "recently_merged": merged.unwrap_or_else(|| json!([])) });
    if complete {
        if let Ok(mut g) = cache.lock() {
            g.insert(key, (Instant::now(), prs.clone()));
        }
    }
    prs
}

fn parse_branches_with_ab(out: &str, target: &str) -> Vec<Value> {
    let origin_target = format!("origin/{target}");
    out.lines()
        .filter_map(|l| {
            let p: Vec<&str> = l.splitn(8, '\t').collect();
            let full = *p.first()?;
            let remote = full.starts_with("refs/remotes/");
            if remote && full.ends_with("/HEAD") {
                return None;
            }
            let name = p.get(1).copied().unwrap_or("");
            let (ahead, behind) = if name == target || name == origin_target {
                (0u64, 0u64)
            } else {
                let mut it = p
                    .get(6)
                    .copied()
                    .unwrap_or("")
                    .split_whitespace()
                    .filter_map(|x| x.parse::<u64>().ok());
                let a = it.next().unwrap_or(0);
                let b = it.next().unwrap_or(0);
                (a, b)
            };
            Some(json!({
                "name": p.get(1),
                "commit": p.get(2),
                "upstream": p.get(3).filter(|s| !s.is_empty()),
                "current": p.get(4) == Some(&"*"),
                "date": p.get(5).and_then(|s| s.parse::<i64>().ok()).map(|s| s * 1000),
                "subject": p.get(7).copied().unwrap_or(""),
                "remote": remote,
                "ahead": ahead,
                "behind": behind,
            }))
        })
        .take(35)
        .collect()
}

/// Local Git landscape. Network PR reads are added only by the callers that request them.
pub fn repo_landscape(ctx: &Ctx, repo_id: &str) -> Result<Value, String> {
    let r = ctx.db.query("SELECT * FROM repos WHERE id=?1", [repo_id])?.into_iter().next().ok_or_else(|| crate::ctx::not_found("Unknown repository"))?;
    let p = repo_dir(&r)?;
    let target = r["integration_branch"]
        .as_str()
        .or(r["default_branch"].as_str())
        .unwrap_or("main");
    let wts = discover_worktrees(ctx, repo_id).unwrap_or_default();
    let base_ref = start_point(&p, target)
        .map(|(_, name)| name)
        .unwrap_or_else(|_| target.to_string());
    let ab_format = format!(
        "--format=%(refname)%09%(refname:short)%09%(objectname)%09%(upstream:short)%09%(HEAD)%09%(committerdate:unix)%09%(ahead-behind:{base_ref})%09%(contents:subject)"
    );
    let branches = if let Ok(out) = git(
        &p,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            &ab_format,
            "refs/heads",
            "refs/remotes",
        ],
    ) {
        parse_branches_with_ab(&out, target)
    } else {
        let raw_branches = git(
            &p,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname)%09%(refname:short)%09%(objectname)%09%(upstream:short)%09%(HEAD)%09%(committerdate:unix)%09%(contents:subject)",
                "refs/heads",
                "refs/remotes",
            ],
        )
        .map(|s| parse_branches(&s))
        .unwrap_or_default();
        let mut fallback = vec![];
        for mut b in raw_branches.into_iter().take(35) {
            if let Some(name) = b["name"].as_str() {
                if name != target && name != format!("origin/{target}") {
                    if let Ok(c) = git(&p, &["rev-list", "--left-right", "--count", &format!("{base_ref}...{name}")]) {
                        let mut it = c.split_whitespace().filter_map(|x| x.parse::<u64>().ok());
                        b["behind"] = json!(it.next().unwrap_or(0));
                        b["ahead"] = json!(it.next().unwrap_or(0));
                    }
                } else {
                    b["behind"] = json!(0);
                    b["ahead"] = json!(0);
                }
            }
            fallback.push(b);
        }
        fallback
    };
    Ok(json!({
        "repo_id": repo_id,
        "name": r["name"],
        "path": p.to_string_lossy(),
        "default_branch": target,
        "remote_url": r["remote_url"],
        "worktrees": wts,
        "branches": branches,
        "prs": empty_prs(),
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn github_pr_reads_use_explicit_repo_and_credential_and_partition_cache() {
        use std::os::unix::fs::PermissionsExt;
        let ctx = Ctx::test();
        std::fs::create_dir_all(&ctx.root).unwrap();
        let fake = ctx.root.join("fake-gh");
        std::fs::write(&fake, r#"#!/bin/sh
set -eu
[ "$PWD" = / ]
[ "$GH_HOST" = github.com ]
[ -z "${GH_REPO+x}${GITHUB_TOKEN+x}${GH_CONFIG_DIR+x}" ]
[ "$1" = pr ]
case "$GH_TOKEN" in
  test-work-token) account=work ;;
  test-personal-token) account=personal ;;
  *) exit 1 ;;
esac
case "$2" in
  list)
    [ "$9" = --repo ] && [ "${10}" = github.com/test-org/test-project ] || exit 1
    printf '[{"title":"%s-%s"}]' "$account" "$4"
    ;;
  view)
    [ "$6" = --repo ] && [ "$7" = github.com/test-org/test-project ] || exit 1
    printf '{"number":%s,"title":"%s"}' "$3" "$account"
    ;;
  *) exit 1 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fake = fake.to_str();
        let origin = "test-org/test-project";
        let work = github_prs_as(origin, "test-work-token", fake).await;
        assert_eq!(work["open"][0]["title"], "work-open");
        assert_eq!(work["recently_merged"][0]["title"], "work-merged");
        let personal = github_prs_as(origin, "test-personal-token", fake).await;
        assert_eq!(personal["open"][0]["title"], "personal-open");
        assert_eq!(personal["recently_merged"][0]["title"], "personal-merged");
        assert_eq!(github_prs_as(origin, "test-work-token", fake).await, work);
    }

    #[test]
    fn refresh_prunes_only_remote_branches() {
        let (ctx, id) = setup();
        let path = ctx.root.join("fixture");
        let remote = ctx.root.join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "--bare"]).unwrap();
        git(&path, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        git(&path, &["branch", "topic"]).unwrap();
        git(&path, &["push", "origin", "main", "topic"]).unwrap();
        let tree = ctx.root.join("topic-worktree");
        git(&path, &["worktree", "add", tree.to_str().unwrap(), "topic"]).unwrap();
        git(&path, &["tag", "keep"]).unwrap();
        git(&path, &["config", "remote.origin.fetch", "+refs/heads/*:refs/heads/*"]).unwrap();
        git(&path, &["config", "fetch.pruneTags", "true"]).unwrap();
        git(&remote, &["update-ref", "-d", "refs/heads/topic"]).unwrap();
        assert!(git(&path, &["rev-parse", "--verify", "refs/remotes/origin/topic"]).is_ok());
        dispatch(&ctx, "refresh_branches", json!({"repo_id": id})).unwrap();
        assert!(git(&path, &["rev-parse", "--verify", "refs/remotes/origin/topic"]).is_err());
        assert!(git(&path, &["rev-parse", "--verify", "refs/heads/topic"]).is_ok());
        assert!(git(&path, &["rev-parse", "--verify", "refs/tags/keep"]).is_ok());
        assert!(tree.join("file").is_file());
        assert_eq!(git(&tree, &["branch", "--show-current"]).unwrap(), "topic");
        assert!(git(&path, &["worktree", "list", "--porcelain"]).unwrap().contains(tree.to_str().unwrap()));
    }

    #[test]
    fn refresh_error_preserves_branch_list() {
        let (ctx, id) = setup();
        let path = ctx.root.join("fixture");
        let before = dispatch(&ctx, "branches", json!({"repo_id": id})).unwrap();
        assert!(dispatch(&ctx, "refresh_branches", json!({"repo_id": id})).is_err());
        git(&path, &["remote", "add", "origin", ctx.root.join("absent.git").to_str().unwrap()]).unwrap();
        assert!(dispatch(&ctx, "refresh_branches", json!({"repo_id": id})).unwrap_err().contains("git fetch failed"));
        assert_eq!(dispatch(&ctx, "branches", json!({"repo_id": id})).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn refresh_timeout_is_bounded() {
        let (ctx, _) = setup();
        let path = ctx.root.join("fixture");
        git(&path, &["remote", "add", "origin", "ext::sleep 30"]).unwrap();
        git(&path, &["config", "protocol.ext.allow", "always"]).unwrap();
        let start = Instant::now();
        assert!(refresh_branches(&path, Duration::from_millis(50), &[]).unwrap_err().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    fn setup() -> (Arc<Ctx>, String) {
        let ctx = Ctx::test();
        init(&ctx).unwrap();
        let p = ctx.root.join("fixture");
        std::fs::create_dir_all(&p).unwrap();
        git(&p, &["init", "-b", "main"]).unwrap();
        git(&p, &["config", "user.name", "Test"]).unwrap();
        git(&p, &["config", "user.email", "test@example.test"]).unwrap();
        std::fs::write(p.join("file"), "one\n").unwrap();
        git(&p, &["add", "."]).unwrap();
        git(&p, &["commit", "-m", "initial"]).unwrap();
        let r = add_repo(&ctx, &p.to_string_lossy()).unwrap();
        (ctx, r["id"].as_str().unwrap().into())
    }
    #[test]
    fn refresh_prunes_stale_remote_ref_but_keeps_local_branch_and_worktree() {
        let (ctx, id) = setup();
        let p = ctx.root.join("fixture");
        let bare = ctx.root.join("remote.git");
        git(&ctx.root, &["init", "--bare", "-b", "main", bare.to_str().unwrap()]).unwrap();
        git(&p, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        git(&p, &["branch", "feat", "main"]).unwrap();
        git(&p, &["push", "-q", "origin", "main", "feat"]).unwrap();
        git(&p, &["fetch", "-q", "origin"]).unwrap();
        let wt = ctx.root.join("feat-wt");
        git(&p, &["worktree", "add", "-q", wt.to_str().unwrap(), "feat"]).unwrap();
        let names = |ctx: &Arc<Ctx>| -> Vec<String> {
            dispatch(ctx, "branches", json!({"repo_id":id})).unwrap().as_array().unwrap().iter().map(|b| b["name"].as_str().unwrap().to_string()).collect()
        };
        assert!(names(&ctx).contains(&"origin/feat".to_string()));
        git(&bare, &["branch", "-D", "feat"]).unwrap();
        assert_eq!(dispatch(&ctx, "branches_refresh", json!({"repo_id":id})).unwrap()["remote"], "origin");
        let n = names(&ctx);
        assert!(!n.contains(&"origin/feat".to_string()), "{n:?}");
        assert!(n.contains(&"feat".to_string()) && n.contains(&"origin/main".to_string()), "{n:?}");
        assert!(wt.join("file").exists());
        assert!(git(&p, &["worktree", "list"]).unwrap().contains("feat-wt"));
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn refresh_errors_keep_the_existing_branch_list() {
        let (ctx, id) = setup();
        let p = ctx.root.join("fixture");
        let e = dispatch(&ctx, "branches_refresh", json!({"repo_id":id})).unwrap_err();
        assert!(e.contains("no remote"), "{e}");
        git(&p, &["remote", "add", "origin", ctx.root.join("missing.git").to_str().unwrap()]).unwrap();
        git(&p, &["update-ref", "refs/remotes/origin/keep", "HEAD"]).unwrap();
        let e = dispatch(&ctx, "branches_refresh", json!({"repo_id":id})).unwrap_err();
        assert!(e.contains("git fetch failed"), "{e}");
        let b = dispatch(&ctx, "branches", json!({"repo_id":id})).unwrap();
        assert!(b.as_array().unwrap().iter().any(|b| b["name"] == "origin/keep"));
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn branch_rows_and_origin_head_skipped() {
        let out = "refs/heads/main\tmain\tabc\torigin/main\t*\t1700000000\tfix: a\tb\n\
                   refs/remotes/origin/HEAD\torigin\tabc\t\t \t1700000000\tx\n\
                   refs/remotes/origin/dev\torigin/dev\tdef\t\t \t1600000000\t";
        let b = parse_branches(out);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0]["current"], true);
        assert_eq!(b[0]["date"], 1_700_000_000_000i64);
        assert_eq!(b[0]["subject"], "fix: a\tb");
        assert_eq!((b[1]["remote"].clone(), b[1]["current"].clone()), (json!(true), json!(false)));
        assert!(b[1]["upstream"].is_null());
    }
    #[test]
    fn a_default_branch_left_behind_by_the_remote_is_reported_not_changed() {
        let (ctx, id) = setup();
        let p = ctx.root.join("fixture");
        let bare = ctx.root.join("remote.git");
        git(&ctx.root, &["init", "--bare", "-b", "next", bare.to_str().unwrap()]).unwrap();
        git(&p, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        // The remote's default moved on to `next`, two commits past `main`.
        git(&p, &["checkout", "-q", "-b", "next"]).unwrap();
        for n in ["two", "three"] {
            std::fs::write(p.join("file"), n).unwrap();
            git(&p, &["commit", "-qam", n]).unwrap();
        }
        git(&p, &["push", "-q", "origin", "main", "next"]).unwrap();
        git(&p, &["checkout", "-q", "main"]).unwrap();
        git(&p, &["fetch", "-q", "origin"]).unwrap();
        git(&p, &["remote", "set-head", "origin", "--auto"]).unwrap();
        let row = dispatch(&ctx, "repos_list", json!({})).unwrap()[0].clone();
        assert_eq!(row["default_branch"], "main", "the setting stays as the user left it");
        assert_eq!((row["remote_default"].as_str(), row["default_behind"].as_u64(), row["default_missing"].as_bool()), (Some("next"), Some(2), Some(false)), "{row}");
        assert_eq!(repo(&ctx, &id).unwrap()["default_branch"], "main");
    }
    #[test]
    fn moved_repo_errors_then_relocates_only_to_same_repo() {
        let (ctx, id) = setup();
        let rows = dispatch(&ctx, "repos_list", json!({})).unwrap();
        assert_eq!(rows[0]["dirty"], false);
        assert_eq!(rows[0]["branch"], "main");
        let b = dispatch(&ctx, "branches", json!({"repo_id":id})).unwrap();
        assert_eq!(b[0]["subject"], "initial");
        assert!(b[0]["date"].as_i64().unwrap() > 0);
        let old = ctx.root.join("fixture");
        let new = ctx.root.join("moved");
        std::fs::rename(&old, &new).unwrap();
        let e = create_worktree(&ctx, &id, None, "lion", None).unwrap_err();
        assert!(e.contains("is missing. Remove it or pick its new location"), "{e}");
        assert!(dispatch(&ctx, "branches", json!({"repo_id":id})).unwrap_err().contains("missing"));
        assert_eq!(dispatch(&ctx, "repos_list", json!({})).unwrap()[0]["missing"], true);
        // A different repo is refused.
        let other = ctx.root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-b", "main"]).unwrap();
        git(&other, &["-c", "user.name=T", "-c", "user.email=t@e.t", "commit", "--allow-empty", "-m", "x"]).unwrap();
        let e = dispatch(&ctx, "relocate", json!({"repo_id":id,"path":other})).unwrap_err();
        assert!(e.contains("different repository"), "{e}");
        let r = dispatch(&ctx, "relocate", json!({"repo_id":id,"path":new})).unwrap();
        assert_eq!(r["path"], json!(std::fs::canonicalize(&new).unwrap()));
        assert!(create_worktree(&ctx, &id, None, "lion", None).is_ok());
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn a_default_branch_that_exists_only_on_the_origin_still_starts_agents() {
        let (ctx, id) = setup();
        let p = ctx.root.join("fixture");
        // The checkout as a person leaves it: on a work branch, the default branch known only
        // from the origin.
        let tip = git(&p, &["rev-parse", "HEAD"]).unwrap();
        git(&p, &["update-ref", "refs/remotes/origin/release/v1", &tip]).unwrap();
        git(&p, &["checkout", "-q", "-b", "dev"]).unwrap();
        std::fs::write(p.join("file"), "two\n").unwrap();
        git(&p, &["commit", "-qam", "work"]).unwrap();
        git(&p, &["branch", "-D", "main"]).unwrap();
        dispatch(&ctx, "repo_set", json!({"id":id,"default_branch":"release/v1"})).unwrap();
        let w = create_worktree(&ctx, &id, None, "lion", None).unwrap();
        assert_eq!(w.base_commit, tip);
        assert_eq!(start_point(&p, "release/v1").unwrap(), (tip.clone(), "origin/release/v1".into()));
        // An explicit commit is taken as it is.
        let head = git(&p, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(create_worktree(&ctx, &id, None, "otter", Some(&head)).unwrap().base_commit, head);
        // What exists nowhere is refused in words a person can act on.
        assert!(dispatch(&ctx, "repo_set", json!({"id":id,"default_branch":"release/v2"})).is_err());
        ctx.db.exec("UPDATE repos SET default_branch='release/v2' WHERE id=?1", [&id]).unwrap();
        let e = create_worktree(&ctx, &id, None, "finch", None).unwrap_err();
        assert!(e.contains("start from release/v2") && e.contains("git fetch origin release/v2"), "{e}");
        assert!(start_point(&p, "--upload-pack=x").is_err());
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn create_status_remove() {
        let (ctx, id) = setup();
        let w = create_worktree(&ctx, &id, None, "lion", None).unwrap();
        assert!(w.path.exists());
        assert!(w.branch.starts_with("philium/lion/"));
        assert_eq!(worktree_status(&ctx, &w.id).unwrap()["unsaved"], false);
        assert_eq!(
            ctx.db
                .query("SELECT * FROM resources WHERE state='live'", [])
                .unwrap()
                .len(),
            1
        );
        remove_worktree(&ctx, &w.id, false).unwrap();
        assert!(!w.path.exists());
        assert!(worktree(&ctx, &w.id).is_err());
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn dirty_and_unpushed_refused() {
        let (ctx, id) = setup();
        let w = create_worktree(&ctx, &id, None, "lion", None).unwrap();
        std::fs::write(w.path.join("new"), "unsaved").unwrap();
        assert!(remove_worktree(&ctx, &w.id, false).is_err());
        git(&w.path, &["add", "."]).unwrap();
        git(&w.path, &["commit", "-m", "agent work"]).unwrap();
        let status = worktree_status(&ctx, &w.id).unwrap();
        assert_eq!(status["dirty"], false);
        assert_eq!(status["unpushed_commits"], 1);
        assert!(remove_worktree(&ctx, &w.id, false).is_err());
        remove_worktree(&ctx, &w.id, true).unwrap();
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn names_and_unregister_are_safe() {
        let (ctx, id) = setup();
        assert!(create_worktree(&ctx, &id, None, "../escape", None).is_err());
        let w = create_worktree(&ctx, &id, None, "lion", None).unwrap();
        assert!(dispatch(&ctx, "repo_remove", json!({"id":id})).is_err());
        remove_worktree(&ctx, &w.id, false).unwrap();
        let p = repo(&ctx, &id).unwrap()["path"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch(&ctx, "repo_remove", json!({"id":id})).unwrap();
        assert!(Path::new(&p).exists());
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn clone_branches_log_diff_and_integration_divergence() {
        let (ctx, id) = setup();
        let r = repo(&ctx, &id).unwrap();
        let path = Path::new(r["path"].as_str().unwrap());
        let cloned = dispatch(&ctx, "repo_clone", json!({"url":path,"name":"cloned"})).unwrap();
        assert!(Path::new(cloned["path"].as_str().unwrap())
            .join(".git")
            .exists());
        git(path, &["branch", "integration"]).unwrap();
        dispatch(
            &ctx,
            "repo_set",
            json!({"id":id,"integration_branch":"integration"}),
        )
        .unwrap();
        let w = create_worktree(&ctx, &id, None, "lion", None).unwrap();
        git(path, &["checkout", "integration"]).unwrap();
        std::fs::write(path.join("main-change"), "two").unwrap();
        git(path, &["add", "."]).unwrap();
        git(path, &["commit", "-m", "integration update"]).unwrap();
        assert_eq!(worktree_status(&ctx, &w.id).unwrap()["behind"], 1);
        std::fs::write(w.path.join("file"), "changed\n").unwrap();
        let diff = dispatch(&ctx, "diff", json!({"worktree_id":w.id})).unwrap();
        assert!(diff["patch"].as_str().unwrap().contains("+changed"));
        // A file the agent has not added yet is a well-formed hunk, so delta and other diff
        // tools show its lines, and the delta view comes only when asked for.
        std::fs::write(w.path.join("fresh.txt"), "one\ntwo\n").unwrap();
        let diff = dispatch(&ctx, "diff", json!({"worktree_id":w.id})).unwrap();
        assert!(diff["patch"].as_str().unwrap().contains("+++ b/fresh.txt\n@@ -0,0 +1,2 @@\n+one\n+two\n"), "{}", diff["patch"]);
        assert!(diff["delta"].is_null() && diff["delta_notice"].is_null());
        let shown = dispatch(&ctx, "diff", json!({"worktree_id":w.id,"render":"delta"})).unwrap();
        assert!(shown["delta"].as_str().is_some_and(|d| d.contains("two")) || shown["delta_notice"].is_string(), "{shown}");
        std::fs::remove_file(w.path.join("fresh.txt")).unwrap();
        assert!(
            dispatch(&ctx, "branches", json!({"repo_id":id}))
                .unwrap()
                .as_array()
                .unwrap()
                .len()
                >= 3
        );
        assert_eq!(
            dispatch(&ctx, "log", json!({"worktree_id":w.id,"limit":1}))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        remove_worktree(&ctx, &w.id, true).unwrap();
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn pushed_but_unmerged_still_requires_confirmation() {
        let (ctx, id) = setup();
        let r = repo(&ctx, &id).unwrap();
        let path = Path::new(r["path"].as_str().unwrap());
        let remote = ctx.root.join("remote.git");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "--bare"]).unwrap();
        git(path, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        git(path, &["push", "origin", "main"]).unwrap();
        let w = create_worktree(&ctx, &id, None, "lion", None).unwrap();
        std::fs::write(w.path.join("agent-file"), "work").unwrap();
        git(&w.path, &["add", "."]).unwrap();
        git(&w.path, &["commit", "-m", "work"]).unwrap();
        git(&w.path, &["push", "-u", "origin", &w.branch]).unwrap();
        let status = worktree_status(&ctx, &w.id).unwrap();
        assert_eq!(status["unpushed_commits"], 0);
        assert_eq!(status["unmerged_commits"], 1);
        assert!(remove_worktree(&ctx, &w.id, false).is_err());
        remove_worktree(&ctx, &w.id, true).unwrap();
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn recover_orphan_and_missing_checkout() {
        let (ctx, id) = setup();
        let w = create_worktree(&ctx, &id, None, "lion", None).unwrap();
        ctx.db
            .exec("DELETE FROM worktrees WHERE id=?1", [&w.id])
            .unwrap();
        let recovered = recover_worktree(&ctx, &w.path).unwrap();
        assert_ne!(recovered, w.id);
        std::fs::remove_dir_all(&w.path).unwrap();
        assert!(remove_worktree(&ctx, &recovered, false).is_err());
        remove_worktree(&ctx, &recovered, true).unwrap();
        let r = repo(&ctx, &id).unwrap();
        assert!(git(
            Path::new(r["path"].as_str().unwrap()),
            &["show-ref", "--verify", &format!("refs/heads/{}", w.branch)]
        )
        .is_err());
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[tokio::test]
    async fn auto_teardown_asks_for_dirty_work_and_isolates_peer() {
        let (ctx, id) = setup();
        for (agent, name) in [("a", "lion"), ("b", "otter")] {
            ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES(?1,?2,'test/model','done',?3,?3)",params![agent,name,now()]).unwrap();
        }
        ctx.db.kv_set("setting.teardown.mode", "auto").unwrap();
        let w = create_worktree(&ctx, &id, Some("a"), "lion", None).unwrap();
        let peer = create_worktree(&ctx, &id, Some("b"), "otter", None).unwrap();
        std::fs::write(w.path.join("precious"), "unsaved").unwrap();
        let scratch = ctx.agent_dir("lion").join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("tmp"), "throwaway").unwrap();
        crate::reaper::register(
            &ctx,
            Some("a"),
            "scratch_dir",
            scratch.to_str().unwrap(),
            json!({}),
        );
        let plan = crate::reaper::teardown_agent(&ctx, "a", false).unwrap();
        assert_eq!(plan["needs_confirmation"], true);
        assert!(!scratch.exists());
        assert!(w.path.join("precious").exists());
        assert!(peer.path.exists());
        let proposals = plan["proposals"].as_array().unwrap();
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0]["unsaved"], 1);
        let result = crate::reaper::call(&ctx, "approve", json!({"ids":[proposals[0]["id"]]}))
            .await
            .unwrap();
        assert_eq!(result[0]["state"], "released");
        assert!(!w.path.exists());
        assert!(peer.path.exists());
        remove_worktree(&ctx, &peer.id, false).unwrap();
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }
    #[test]
    fn capped_unicode_diff_is_valid() {
        let (s, truncated) = cap("🦁".repeat(DIFF_CAP));
        assert!(truncated);
        assert!(s.len() <= DIFF_CAP);
        assert!(s.ends_with('🦁'));
    }
    #[test]
    fn porcelain_v2_and_landscape_ahead_behind() {
        let sample = "# branch.oid 0123456789abcdef\n\
                      # branch.head feat/perf\n\
                      # branch.upstream origin/feat/perf\n\
                      # branch.ab +3 -2\n\
                      1 .M N... 100644 100644 100644 abc def src/lib.rs\n\
                      ? untracked.txt\n";
        let st = parse_porcelain_v2(sample);
        assert_eq!(st.branch, "feat/perf");
        assert_eq!(st.upstream.as_deref(), Some("origin/feat/perf"));
        assert_eq!((st.ahead, st.behind), (Some(3), Some(2)));
        assert_eq!(st.dirty_files, vec![" M src/lib.rs", "?? untracked.txt"]);

        let detached = parse_porcelain_v2("# branch.oid abc\n# branch.head (detached)\n");
        assert_eq!(detached.branch, "");
        assert!(detached.upstream.is_none());

        let (ctx, id) = setup();
        let w = create_worktree(&ctx, &id, None, "lion", None).unwrap();
        std::fs::write(w.path.join("feat.txt"), "hello").unwrap();
        git(&w.path, &["add", "."]).unwrap();
        git(&w.path, &["commit", "-m", "feat commit"]).unwrap();
        let land = repo_landscape(&ctx, &id).unwrap();
        let brs = land["branches"].as_array().unwrap();
        let feat = brs.iter().find(|b| b["name"] == w.branch).expect("worktree branch in landscape");
        assert_eq!((feat["ahead"].as_u64(), feat["behind"].as_u64()), (Some(1), Some(0)));
        remove_worktree(&ctx, &w.id, true).unwrap();
        std::fs::remove_dir_all(ctx.root.parent().unwrap()).unwrap();
    }

    #[test]
    fn overview_counts_every_agent_and_keeps_leaks_of_removed_agents() {
        let ctx = Ctx::test();
        crate::board::init(&ctx).unwrap();
        ctx.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('r1','r1','/tmp/philium-overview-r1',0)", []).unwrap();
        for i in 0..25 {
            let state = if i == 24 { "waiting" } else { "done" };
            let role = if i == 23 { "orchestrator" } else { "worker" };
            ctx.db.exec("INSERT INTO agents(id,name,role,model_ref,state,repo_id,created_at,last_active_at) VALUES(?1,?1,?2,'m',?3,'r1',?4,?4)", params![format!("a{i}"), role, state, i]).unwrap();
        }
        crate::reaper::register(&ctx, Some("a0"), "process", "4242", json!({}));
        ctx.db.exec("UPDATE resources SET state='leaked'", []).unwrap();
        ctx.db.exec("DELETE FROM agents WHERE id='a0'", []).unwrap();
        let o = dispatch(&ctx, "overview", json!({"repo_id":"r1"})).unwrap();
        assert_eq!(o["agents"].as_array().unwrap().len(), 21, "preview stays capped");
        assert_eq!(o["agent_total"], 24);
        assert_eq!(o["attention"].as_array().unwrap().len(), 1, "the waiting agent counts even outside the preview");
        assert_eq!(o["coordinators"].as_array().unwrap().len(), 1);
        let res = o["resources"].as_array().unwrap();
        assert_eq!(res.len(), 1, "leak survives its agent: {res:?}");
        assert_eq!(res[0]["owner"], "a0");
    }
}
