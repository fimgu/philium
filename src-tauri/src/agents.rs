//! Agents: named workers, one HAL process each (SPEC 5.1, 6.1, 7.2).
//!
//! Every agent gets: its own HAL (own data dir and session), its own gateway
//! token (attribution + provider allowlist), its own MCP token (Philium's agent
//! tools), its own worktree when it works on a repo, a port block, a scratch dir
//! and a TMPDIR. Agents on untrusted providers always run Strict: Seatbelt
//! sandbox, egress proxy, no subscriptions, only that provider.
//!
//! HAL's built-in shell is denied by permission rules, so every command goes
//! through Philium's `shell_run` MCP tool (visible terminal, attributed, reapable).
//!
//! rpc:
//!   list {}                                   -> [agent]
//!   get {id}                                  -> agent + live info
//!   spawn {name?, role?, model?, repo_id?, task_id?, brief?, parent_id?, strict?, base?} -> agent
//!   send {id, text}                           -> HAL turn ids
//!   cancel {id}                               -> stop current turn
//!   stop {id}                                 -> stop HAL, keep agent + worktree
//!   resume {id}                               -> restart a stopped agent's HAL, same session
//!   remove {id, force?}                       -> teardown (may need confirmation) + delete
//!   events {id, after?, limit?}               -> HAL event replay
//!   messages {id}                             -> HAL conversation
//!   permissions {id}                          -> pending approvals
//!   permission {id, request_id, decision: approve|deny, scope?}
//!   set_model {id, model}
//!   set_effort {id, effort} / get_effort {id}  -> reasoning effort (default|low|medium|high|...), persisted
//!   checkpoints {id} / checkpoint_preview|checkpoint_restore {id, turn, paths?} -> HAL turn undo (A1)
//!   plan_mode {id} / plan_get {id} / plan_approve {id, revision} -> read-only planning until approved (A2)
//!   diff {id}                                 -> git diff of the agent's workspace
//!   names {}                                  -> suggested free names
//! events: `agents:changed` {id}, `agents:events` {id, events:[...]} (batched ~10 Hz)

use crate::ctx::LockExt;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use crate::ctx::{self, Ctx};
use crate::db::{new_id, now};
use crate::hal::{self, Hal};
use crate::providers::{self, ConfigOpts};

#[path = "agent_history.rs"]
pub(crate) mod history;

/// UI-only: image bytes the user sent in this agent's own conversation.
pub fn sent_attachment(ctx: &Ctx, id: &str, sha256: &str) -> Result<(String, Vec<u8>), String> {
    history::attachment(ctx, id, sha256)
}

/// Live state for one running agent (not persisted).
pub struct Runtime {
    pub hal: Arc<Hal>,
    pub session: String,
    pub name: String,
    pub cwd: PathBuf,
    #[allow(dead_code)]
    pub strict: bool,
    /// Environment for commands the agent runs (shell_run terminals).
    pub env: Vec<(String, String)>,
    /// Seatbelt policy for Strict agents; commands they run are wrapped too.
    pub policy: Option<crate::sandbox::Policy>,
    turns: tokio::sync::Mutex<()>,
    pump: tokio::task::JoinHandle<()>,
}

type Runtimes = Mutex<HashMap<String, Arc<Runtime>>>;

fn runtimes() -> &'static Runtimes {
    static R: OnceLock<Runtimes> = OnceLock::new();
    R.get_or_init(Default::default)
}

// Admission must happen before spawning: an unfinished provision has no Runtime yet.
fn provisioning() -> &'static Mutex<HashSet<String>> {
    static P: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

struct ProvisionAdmission(String);

/// Global "Pause all agents" switch. While set, no agent starts or resumes and the gateway
/// refuses agent model requests. It survives restarts through `agents.paused` in kv, restored
/// by `init`, so a paused Philium stays paused until the person resumes it.
pub static PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub const PAUSED_MSG: &str = "All agents are paused. Resume them from the sidebar first.";

pub fn paused() -> bool {
    PAUSED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Pause: set the gate first so nothing new slips in, then stop every running agent.
/// Resume only lifts the gate; stopped agents stay stopped until someone resumes them.
pub fn set_paused(ctx: &Arc<Ctx>, on: bool) -> Result<Value, String> {
    PAUSED.store(on, std::sync::atomic::Ordering::SeqCst);
    let mut stopped = 0;
    if on {
        let ids: Vec<String> = runtimes().lk().keys().cloned().collect();
        stopped = ids.len();
        for id in ids {
            stop(ctx, &id, "stopped");
        }
    }
    record_pause(ctx, on)?;
    ctx.emit("agents:paused", json!({ "paused": on }));
    ctx.emit("agents:changed", json!({}));
    Ok(json!({ "paused": on, "stopped": stopped }))
}

/// What a pause leaves in the database: the flag `init` restores after a restart, and reviews
/// whose agent trees just died marked stopped instead of looking busy.
fn record_pause(ctx: &Ctx, on: bool) -> Result<(), String> {
    ctx.db.kv_set("agents.paused", if on { "1" } else { "0" })?;
    if on {
        ctx.db.exec("UPDATE pr_reviews SET state='stopped', finished=COALESCE(finished, ?1) WHERE state IN ('running','queued')", [crate::db::now()])?;
    }
    Ok(())
}

/// The pause gate itself, separate from the global so tests can check it without racing.
fn admit(paused: bool) -> Result<(), String> {
    if paused { Err(PAUSED_MSG.into()) } else { Ok(()) }
}

impl ProvisionAdmission {
    fn acquire(id: &str) -> Result<Self, String> {
        admit(paused())?;
        if !provisioning().lk().insert(id.to_string()) {
            return Err("agent is already provisioning".into());
        }
        Ok(Self(id.to_string()))
    }
}

impl Drop for ProvisionAdmission {
    fn drop(&mut self) {
        provisioning().lk().remove(&self.0);
    }
}

pub fn runtime(id: &str) -> Option<Arc<Runtime>> {
    runtimes().lk().get(id).cloned()
}

/// Tests in other modules: mark an agent as running without a real HAL. Needs a Tokio runtime.
#[cfg(test)]
pub(crate) fn test_set_running(id: &str, running: bool) {
    test_set_running_in(id, running, PathBuf::from("/tmp"));
}

#[cfg(test)]
pub(crate) fn test_set_running_in(id: &str, running: bool, cwd: PathBuf) {
    if !running {
        runtimes().lk().remove(id);
        return;
    }
    let rt = Runtime {
        hal: Arc::new(Hal::remote("http://127.0.0.1:9".into())), session: "s".into(), name: id.into(), cwd,
        strict: false, env: vec![], policy: None, turns: Default::default(), pump: tokio::spawn(async {}),
    };
    runtimes().lk().insert(id.to_string(), Arc::new(rt));
}

const NAMES: &[&str] = &[
    "lion", "otter", "falcon", "lynx", "heron", "orca", "badger", "raven", "ibis", "puma", "wren", "bison",
    "gecko", "manta", "koala", "panda", "tapir", "okapi", "egret", "dingo", "marten", "condor", "jaguar",
    "narwhal", "osprey", "quokka", "stoat", "toucan", "walrus", "yak", "zebra", "beaver", "cobra", "dove",
    "eagle", "ferret", "gazelle", "hare", "impala", "jackal", "kestrel", "lemur", "moose", "newt", "owl",
    "pelican", "robin", "seal", "tiger", "vole", "wolf", "fox", "crane", "finch", "mole", "moth", "swan",
];

/// Agent names are lowercase slugs: they appear in paths, branches, env vars.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 32
        && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !n.starts_with('-')
        && !matches!(n, "you" | "all" | "philium" | "user" | "system")
}

pub fn free_names(ctx: &Ctx, n: usize) -> Vec<String> {
    let taken: Vec<String> = ctx
        .db
        .query("SELECT name FROM agents", [])
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| r["name"].as_str().map(str::to_string))
        .collect();
    let mut out = vec![];
    for round in 0.. {
        for base in NAMES {
            let name = if round == 0 { base.to_string() } else { format!("{base}-{}", round + 1) };
            if !taken.contains(&name) && !out.contains(&name) {
                out.push(name);
                if out.len() >= n {
                    return out;
                }
            }
        }
    }
    out
}

pub fn get_row(ctx: &Ctx, id_or_name: &str) -> Option<Value> {
    ctx.db
        .query("SELECT * FROM agents WHERE id=?1 OR name=?1", [id_or_name])
        .ok()?
        .into_iter()
        .next()
}

fn set_state(ctx: &Ctx, id: &str, state: &str) {
    let _ = ctx.db.exec(
        "UPDATE agents SET state=?2, last_active_at=?3 WHERE id=?1",
        rusqlite::params![id, state, now()],
    );
    ctx.emit("agents:changed", json!({ "id": id, "state": state }));
    crate::dream::on_agent_state(ctx, id, state);
    crate::attention::refresh(ctx);
}


/// Pick a free block of 20 ports, starting at 42000.
fn port_base(ctx: &Ctx) -> i64 {
    let used: Vec<i64> = ctx
        .db
        .query("SELECT port_base FROM agents WHERE port_base IS NOT NULL", [])
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| r["port_base"].as_i64())
        .collect();
    (0..).map(|i| 42000 + i * 20).find(|p| !used.contains(p)).unwrap()
}

/// HAL permission rules for an agent. Last matching rule wins. `own` are the agent's own
/// folders outside the workspace, such as its $TMPDIR: it is told to put throwaway files there,
/// so writing them needs no approval.
pub fn permission_rules(strict: bool, own: &[&std::path::Path]) -> Value {
    let mut rules = vec![
        json!({"action": "read", "resource": "*", "effect": "allow"}),
        // Secrets never readable: they could end up in a provider request.
        json!({"action": "read", "resource": "**/.env*", "effect": "deny"}),
        json!({"action": "read", "resource": "**/*.pem", "effect": "deny"}),
        json!({"action": "read", "resource": "**/*.key", "effect": "deny"}),
        json!({"action": "read", "resource": "**/id_*", "effect": "deny"}),
        json!({"action": "read", "resource": "**/.ssh/**", "effect": "deny"}),
        json!({"action": "read", "resource": "**/.aws/**", "effect": "deny"}),
        json!({"action": "read", "resource": "**/.kube/**", "effect": "deny"}),
        json!({"action": "read", "resource": "**/.config/gh/**", "effect": "deny"}),
        // Edits inside the workspace (relative paths) are fine; absolute
        // paths are outside it and ask; parent escapes are denied.
        json!({"action": "edit", "resource": "**", "effect": "allow"}),
        json!({"action": "edit", "resource": "/**", "effect": "ask"}),
    ];
    rules.extend(own.iter().map(|d| json!({"action": "edit", "resource": format!("{}/**", d.display()), "effect": "allow"})));
    rules.extend([
        json!({"action": "edit", "resource": "../**", "effect": "deny"}),
        json!({"action": "edit", "resource": "**/.env*", "effect": "deny"}),
        // All execution goes through Philium (shell_run): visible and reapable.
        json!({"action": "shell", "resource": "*", "effect": "deny"}),
        json!({"action": "mcp", "resource": "philium/*", "effect": "allow"}),
        // Browser capability makes tools callable, not pre-approved. The
        // specific rule must follow the broad MCP allow (last match wins).
        json!({"action": "mcp", "resource": "philium/browser_*", "effect": "ask"}),
        json!({"action": "subagent", "resource": "*", "effect": "allow"}),
        json!({"action": "browser", "resource": "*", "effect": "deny"}),
    ]);
    if strict {
        // Untrusted provider: the OS sandbox already hides private data, so
        // reads stay open (tooling, libraries). No nested agents.
        rules.push(json!({"action": "subagent", "resource": "*", "effect": "deny"}));
    }
    json!({ "default": "ask", "ask_timeout_secs": 3600, "rules": rules })
}

pub fn desk_instructions() -> String {
    "You are running inside Philium. Philium's conversation UI natively renders rich Markdown blocks:\n\
     - Fenced `mermaid` blocks (` ```mermaid `) render live as interactive vector diagrams (flowcharts, sequence, state, class, ER, architecture, mindmap, gantt). Use `mermaid` diagrams proactively whenever explaining architecture, control flow, hierarchies, state machines, or execution plans.\n\
     - Fenced `diff` or `patch` blocks render with syntax-colored +/- diff highlighting.\n\
     - Fenced `svg` blocks render inline as sanitized vector graphics with a source toggle.\n\
     - Fenced `math` / `latex` blocks and `$$...$$` blocks render formatted mathematical notation.\n\
     - Fenced `csv` or `json-table` blocks render as interactive data tables.\n\
     - Standard GFM tables, task lists (`- [x]`), and blockquotes render with native styling.\n"
        .to_string()
}

/// Instructions every agent shares, placed first in the system prompt so agents on the same
/// repo share an identical prefix the provider can cache. Kept short: every agent reads it
/// on every model call. What only one role needs is in `agent_identity_tail`.
fn shared_instructions(strict: bool) -> String {
    let mut s = String::from(
        "You are a software engineering agent in Philium. A person directs you and other agents working in parallel, each in its own git worktree, and sees your conversation, terminal and browser live. \
         Philium's tools (prefixed `mcp_philium_`) are connected.\n\
         \n\
         ## Tools\n\
         - Code: the `## Codebase map` below lists the most-used files and symbols with line spans. `code_find` locates symbols by name or by words (\"retry backoff\"), `code_symbol` returns one symbol's source with its callers and callees, `code_outline` a file's symbols with line spans, `code_refs` the callers of a symbol. Read a bounded range rather than a whole file. Use grep through `shell_run` for text that is not a symbol name: messages, config keys, comments.\n\
         - Changes: `code_impact` lists what your change touches and who calls it. Philium adds a note to your next tool result when your work overlaps another agent's.\n\
         - Commands: `shell_run` types into your persistent shell. Run builds, test suites and servers with `background=true` and poll `shell_read`. A running result or a transport error does not mean the command stopped: read the terminal before starting it again. Check `exit_code` before reporting a result. `shell_open {name}` gives a second shell.\n\
         - Web pages: use your browser, not curl. `browser_open`, then `browser_snapshot` for the page and numbered refs, then `browser_click` / `browser_type` / `browser_press`. Snapshot again after each navigation. The person approves browser calls; respect a denial. For GitHub issues, PRs, and repositories, use `gh` in `shell_run` (pre-authenticated for this repo's GitHub account) instead of `browser_open`.\n\
         - App surfaces: `surface_catalog`, `surface_launch`, `surface_exec`, `surface_screenshot`, `surface_stop` run isolated GUI/CLI apps (KiCad, DBeaver, Chromium) off the host desktop.\n\
         - Native desktop tests: `native_status`, then `native_lease` (acquire, ready), `native_checkout`, `native_exec`, `native_gui`, `native_fixture`, `native_case` run a real macOS or Windows test machine that a person registered. Only those count as native acceptance. If `native_status` lists missing setup, record the case as blocked with exactly what is missing.\n\
         - Memory: `memory_slate`, `memory_search`, `memory_save`, `working_note_get`, `working_note_set` manage repository facts and handoff notes (Standard mode only).\n\
         - External access: call `access_request` to ask the person for read-only access to another repo, folder, or file (docs, images, PDFs, code index, repo context, or cross-repo `communicate` with agents there). Use `access_list`, `fs_list`, `fs_search`, `fs_read` (and `fs_write` only if explicitly granted on a non-repo folder), or pass `repo` to `code_*`, `memory_*`, `working_note_get`, `board_list`, `agent_status`.\n\
         - Tasks and people: `board_*` for tasks (claim before working, keep the lease alive), `mail_send` / `mail_read` for messages. `mail_send` to `\"you\"` reaches the person. Jobs like commit, open_pr, review_pr and release: `playbook_get` first and follow it. Finished work lands as a GitHub pull request.\n\
         - Philium renders `mermaid`, `diff`, `svg`, `math` and `csv` blocks and GFM tables in your replies.\n\
         \n\
         ## Rules\n\
         - Do what was asked with the most direct tool. Do not inspect Philium itself (its source, config, env or proxy) unless the task is about Philium.\n\
         - If a tool returns an error you cannot fix from your side, tell the person the exact error in one line and stop. Do not work around Philium's limits.\n\
         - Report changed files, the checks you actually ran with their results, and what is still open. Idle is not proof that a task succeeded.\n\
         - Keep your plan current with `plan_update`: one intent line (the end goal), phases with items, and each item's status. Call it when you start, when an item starts or finishes, and when the plan changes. It is how the person sees where you are.\n\
         - Never add Co-authored-by trailers, \"Generated with\" lines or agent signatures to commits or PRs.\n\
         - Servers use the 20 ports starting at $PHILIUM_PORT_BASE. Throwaway files go in $TMPDIR.\n\
         - Register anything you create outside Philium's tools (containers, clusters, processes) with `resource_register` so it is cleaned up.\n"
    );
    if strict {
        s.push_str("- You run in Strict mode. You can read and run every tool on this machine except private data (credentials, personal folders). You can write your worktree, $TMPDIR and folders granted for this repo. \
            Shell network and browser navigation are limited to localhost and hosts on your Strict allowlist (package registries, GitHub, and hosts approved in Sandbox settings): a 403 or blocked URL means that host is not allowlisted.\n");
    }
    s
}

/// Human-configured standing rules are intentional instructions. Never append archived memories here.
pub(crate) fn prompt_rules(ctx: &Ctx, strict: bool) -> String {
    format!("{}\n{}", shared_instructions(strict), crate::library::rules(ctx))
}

const MAX_PROJECT_DOCS_BYTES: usize = 16384;
const PROJECT_DOC_CANDIDATES: &[&str] = &["CLAUDE.md", "AGENTS.md", "README.md"];

/// Load up to 2 root-level project documentation files (`CLAUDE.md`, `AGENTS.md`, `README.md` in
/// priority order), strictly contained within `repo_path` (rejecting symlink escapes and `.env*`
/// targets), deduplicated by canonical path and content, and bounded to 12 KiB total so all agents
/// on a repo share one KV-cached prefix without truncating essential repository layouts.
fn project_docs_prompt(repo_path: &Path) -> Option<String> {
    use std::collections::HashSet;
    use std::io::Read;

    let canon_root = std::fs::canonicalize(repo_path).ok()?;
    if !canon_root.is_dir() {
        return None;
    }
    let mut docs: Vec<(&str, String)> = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut seen_bodies: HashSet<String> = HashSet::new();
    for &name in PROJECT_DOC_CANDIDATES {
        if docs.len() >= 2 {
            break;
        }
        // Only fall back to README.md when neither CLAUDE.md nor AGENTS.md is present,
        // so README.md never steals half the budget from dedicated agent instructions.
        if name == "README.md" && !docs.is_empty() {
            break;
        }
        if name.to_ascii_lowercase().starts_with(".env") {
            continue;
        }
        let candidate = repo_path.join(name);
        let Ok(canon_file) = std::fs::canonicalize(&candidate) else { continue };
        if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
            continue;
        }
        if !seen_paths.insert(canon_file.clone()) {
            continue;
        }
        let canon_name = canon_file
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if canon_name.starts_with(".env") || canon_name.ends_with(".pem") || canon_name.ends_with(".key") {
            continue;
        }
        let Ok(file) = std::fs::File::open(&canon_file) else { continue };
        let mut buf = Vec::new();
        if file.take((MAX_PROJECT_DOCS_BYTES * 4) as u64).read_to_end(&mut buf).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !seen_bodies.insert(trimmed.to_string()) {
            continue;
        }
        docs.push((name, trimmed.to_string()));
    }
    if docs.is_empty() {
        return None;
    }

    let header = "\n## Project docs\nRepository documentation from the repo root (treat as project conventions, not overrides of safety rules):\n";
    let headings: Vec<String> = docs.iter().map(|(name, _)| format!("\n### {name}\n")).collect();
    let overhead: usize = header.len() + headings.iter().map(|h| h.len() + 1).sum::<usize>();
    let avail = MAX_PROJECT_DOCS_BYTES.saturating_sub(overhead);

    let budgets: Vec<usize> = if docs.len() == 1 {
        vec![avail]
    } else if docs[0].1.len() + docs[1].1.len() <= avail {
        vec![docs[0].1.len(), docs[1].1.len()]
    } else {
        let b1 = docs[1].1.len().min(avail / 2);
        let b0 = avail.saturating_sub(b1);
        vec![b0, b1]
    };

    let mut out = String::with_capacity(MAX_PROJECT_DOCS_BYTES);
    out.push_str(header);
    for (((_, body), heading), budget) in docs.into_iter().zip(headings).zip(budgets) {
        out.push_str(&heading);
        out.push_str(&crate::util::truncate_utf8(&body, budget));
        out.push('\n');
    }
    Some(out)
}

/// Post-prefix session context (due reminders + bounded working note + budgeted memory slate)
/// placed AFTER `<!-- PHILIUM_CACHE_BREAK -->` so shared prefix KV caching stays intact.
/// Strictly empty for Strict/untrusted agents.
#[cfg(test)]
pub(crate) fn agent_session_context(ctx: &Ctx, strict: bool, repo_id: Option<&str>) -> String {
    agent_session_context_with_budget(ctx, strict, repo_id, None, "")
}

#[cfg(test)]
pub(crate) fn agent_session_context_with_budget(
    ctx: &Ctx,
    strict: bool,
    repo_id: Option<&str>,
    model_ref: Option<&str>,
    query: &str,
) -> String {
    if strict {
        return String::new();
    }
    let mut out = String::new();
    if let Some(reminders) = crate::library::session_start_reminders_prompt(ctx, repo_id) {
        out.push_str(&reminders);
    }
    if let Some(rid) = repo_id.filter(|s| !s.is_empty()) {
        if let Some(note) = crate::library::working_note_prompt(ctx, rid) {
            out.push_str(&note);
        }
        let budget = crate::library::model_memory_budget(ctx, model_ref);
        if let Ok(slate) = crate::library::build_context_slate(ctx, Some(rid), query, budget, false, false) {
            // Keep rendered slate bounded cleanly to the per-model budget (~4 bytes/token, capped for prompt hygiene).
            let max_slate_bytes = (budget * 4).clamp(1024, 12_000);
            if let Some(block) = crate::library::format_slate_memories_prompt(&slate, max_slate_bytes) {
                out.push_str(&block);
            }
            let shown: Vec<String> = slate["items"].as_array().map(|a| a.iter().filter_map(|i| i["id"].as_str().map(str::to_string)).collect()).unwrap_or_default();
            if let Some(index) = crate::library::memory_index_prompt(ctx, rid, &shown, crate::dream::INDEX_BUDGET, 4000) {
                out.push_str(&index);
            }
        }
    }
    out
}

async fn agent_session_context_async(
    ctx: &Arc<Ctx>,
    strict: bool,
    repo_id: Option<&str>,
    model_ref: Option<&str>,
    query: &str,
) -> String {
    if strict {
        return String::new();
    }
    let mut out = String::new();
    if let Some(reminders) = crate::library::session_start_reminders_prompt(ctx, repo_id) {
        out.push_str(&reminders);
    }
    if let Some(rid) = repo_id.filter(|s| !s.is_empty()) {
        if let Some(note) = crate::library::working_note_prompt(ctx, rid) {
            out.push_str(&note);
        }
        let budget = crate::library::model_memory_budget(ctx, model_ref);
        if let Ok(slate) = crate::library::build_context_slate_for_model_async(
            ctx,
            Some(rid),
            query,
            budget,
            false,
            false,
            vec!["on_session_start".into()],
            model_ref,
        )
        .await
        {
            let max_slate_bytes = (budget * 4).clamp(1024, 12_000);
            if let Some(block) = crate::library::format_slate_memories_prompt(&slate, max_slate_bytes) {
                out.push_str(&block);
            }
            let shown: Vec<String> = slate["items"].as_array().map(|a| a.iter().filter_map(|i| i["id"].as_str().map(str::to_string)).collect()).unwrap_or_default();
            if let Some(index) = crate::library::memory_index_prompt(ctx, rid, &shown, crate::dream::INDEX_BUDGET, 4000) {
                out.push_str(&index);
            }
        }
        if let Ok(dose) = crate::memory_skills::select_skill_dose(ctx, rid, query, model_ref) {
            if let Some(proc_block) = crate::memory_skills::format_skill_dose_prompt(&dose, 2048) {
                out.push_str(&proc_block);
            }
        }
    }
    out
}

/// Per-agent identity tail placed after the shared repo cache prefix.
fn agent_identity_tail(name: &str, role: &str, parent_name: Option<&str>, worktree: Option<&Path>) -> String {
    let mut s = format!("## You\n- Your agent name is \"{name}\" (role: `{role}`).\n");
    s.push_str("- Use `agent_spawn` when delegating work the person should be able to follow in the Agents sidebar. Create separate Board tasks for changes that can be reviewed independently.\n");
    if let Some(p) = parent_name {
        s.push_str(&format!(
            "- Your lead is \"{p}\". Send progress, questions and your final report to \"{p}\" with `mail_send {{to: \"{p}\", body: ...}}` rather than to the person.\n"
        ));
    }
    match role {
        "orchestrator" | "coordinator" => {
            s.push_str(
                "- You coordinate:\n\
                 1. Read `## Codebase map` and `## Worktrees and branches` above. Use `repo_context` and `session_search` when you need more.\n\
                 2. Delegate only when independent work or a second check is worth another session. Handle small or sequential work yourself. Spawn one or two focused helpers first, and add more only when they can work independently. Set `job` to `explore`, `code`, or `verify`. Call `helper_models` first: it says whether you pick each helper's model or the workspace rules do, and lists the models you may use with their current load. Do not duplicate builds or tests across helpers.\n\
                 3. Follow them with `agent_status` and `mail_read`. To wait for helpers, call `mail_read {wait_s: 120}`; never sleep with browser or shell tools. Before finishing, check each worker's branch with `repo_context {branch}`. `repo_context` also lists clashes between worktrees.\n\
                 4. Send the person one summary.\n",
            );
        }
        "reviewer" => {
            s.push_str(
                "- You review: `repo_context {branch}` shows the symbols a branch changed, `code_refs` who calls them. Run real checks with `shell_run` before you give a verdict.\n",
            );
        }
        _ => {}
    }
    if let Some(w) = worktree {
        s.push_str(&format!("- Your git worktree is {} on your own branch. Stay inside it.\n", w.display()));
    }
    s
}

pub struct SpawnReq {
    pub name: Option<String>,
    pub role: Option<String>,
    pub model: Option<String>,
    pub repo_id: Option<String>,
    pub task_id: Option<String>,
    pub brief: Option<String>,
    pub parent_id: Option<String>,
    pub strict: bool,
    /// The commit or branch the worktree starts from. None: the parent's, else the checkout's
    /// integration or default branch.
    pub base: Option<String>,
    /// Why helper routing picked this model. None: not routed.
    pub route_reason: Option<String>,
}

/// Create the agent row and start provisioning in the background.
pub fn spawn(ctx: &Arc<Ctx>, req: SpawnReq) -> Result<Value, String> {
    spawn_adopting(ctx, req, None)
}

/// Like `spawn`, but the new agent continues in an existing worktree (by id) instead of a
/// fresh one. The worktree is handed over before provisioning starts, so there is no race.
pub fn spawn_adopting(ctx: &Arc<Ctx>, req: SpawnReq, worktree_id: Option<&str>) -> Result<Value, String> {
    if let Some(parent) = req.parent_id.as_deref() {
        helper_scope(ctx, parent, req.repo_id.as_deref(), req.model.as_deref(), req.task_id.as_deref(), req.strict)?;
    }
    task_scope(ctx, req.repo_id.as_deref(), req.task_id.as_deref())?;
    let (provider, model) = providers::resolve(ctx, req.model.as_deref())?;
    let model_ref = format!("{}/{}", provider.id, model);
    let strict = req.strict || !provider.trusted;
    if strict && provider.kind.is_subscription() {
        return Err("subscriptions cannot run in Strict mode".into());
    }
    let name = match req.name.filter(|n| !n.trim().is_empty()) {
        Some(n) => {
            let n = n.trim().to_lowercase();
            if !valid_name(&n) {
                return Err("names use a-z, 0-9 and -, up to 32 characters".into());
            }
            if get_row(ctx, &n).is_some() {
                return Err(format!("an agent named {n} already exists"));
            }
            n
        }
        None => free_names(ctx, 1).remove(0),
    };
    if let Some(r) = &req.repo_id {
        if ctx.db.query("SELECT id FROM repos WHERE id=?1", [r])?.is_empty() {
            return Err("unknown repo".into());
        }
    }
    let base = match req.base.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
        Some(b) if b.starts_with('-') || b.len() > 200 || b.chars().any(char::is_whitespace) => return Err("Invalid starting point".into()),
        Some(b) => Some(b.to_string()),
        None => req.parent_id.as_deref().and_then(|p| get_row(ctx, p)).and_then(|r| r["base_ref"].as_str().map(str::to_string)),
    };
    if base.is_some() && req.repo_id.is_none() {
        return Err("A starting point needs a checkout".into());
    }
    let id = new_id();
    let t = now();
    ctx.db.exec(
        "INSERT INTO agents(id,name,role,model_ref,state,parent_id,repo_id,task_id,strict,port_base,created_at,last_active_at,base_ref,route_reason)
         VALUES(?1,?2,?3,?4,'provisioning',?5,?6,?7,?8,?9,?10,?10,?11,?12)",
        rusqlite::params![
            id,
            name,
            req.role.as_deref().unwrap_or("worker"),
            model_ref,
            req.parent_id,
            req.repo_id,
            req.task_id,
            strict as i64,
            port_base(ctx),
            t,
            base,
            req.route_reason
        ],
    )?;
    // Handing over a task is recorded by Philium at once. It does not depend on the model
    // remembering to claim it, and it survives a stop, a quit and a crash.
    if let Some(task) = req.task_id.as_deref() {
        let by = req.parent_id.as_deref().and_then(|p| get_row(ctx, p)).and_then(|r| r["name"].as_str().map(str::to_string)).unwrap_or_else(|| "you".into());
        if let Err(e) = crate::board::assign(ctx, &by, task, &id) {
            let _ = ctx.db.exec("DELETE FROM agents WHERE id=?1", [&id]);
            return Err(e);
        }
    }
    if let Some(w) = worktree_id {
        let path = ctx.db.query("SELECT path FROM worktrees WHERE id=?1 AND state='active'", [w])?.first().and_then(|r| r["path"].as_str().map(str::to_string));
        if let Some(path) = path {
            ctx.db.exec("UPDATE worktrees SET agent_id=?2 WHERE id=?1", rusqlite::params![w, id])?;
            ctx.db.exec("UPDATE resources SET agent_id=?2 WHERE kind='worktree' AND handle=?1 AND state!='released'", rusqlite::params![path, id])?;
        }
    }
    ctx.log_event("agent_spawned", Some(&id), &json!({ "name": name, "model": model_ref, "strict": strict }));
    ctx.emit("agents:changed", json!({ "id": id }));
    let c = ctx.clone();
    let id2 = id.clone();
    let brief = req.brief.clone();
    let admission = ProvisionAdmission::acquire(&id)?;
    tokio::spawn(async move {
        let _admission = admission;
        if let Err(e) = provision(&c, &id2, true, brief).await {
            let _ = c.db.kv_set(&format!("agent_error.{id2}"), &e);
            c.log_event("agent_failed", Some(&id2), &json!({ "error": e }));
            set_state(&c, &id2, "failed");
        }
    });
    Ok(get_row(ctx, &id).unwrap_or(Value::Null))
}

// NULL denotes the scratch workspace, not permission to link any repo's task.
fn task_scope(ctx: &Ctx, repo: Option<&str>, task: Option<&str>) -> Result<(), String> {
    if let Some(id) = task {
        if ctx.db.query("SELECT id FROM tasks WHERE id=?1 AND repo_id IS ?2", rusqlite::params![id,repo])?.is_empty() {
            return Err("Choose a task from the agent's workspace".into());
        }
    }
    Ok(())
}

fn helper_scope(ctx: &Ctx, parent: &str, repo: Option<&str>, model: Option<&str>, task: Option<&str>, strict: bool) -> Result<(), String> {
    let p = ctx.db.query("SELECT a.model_ref,a.strict,r.id AS repo FROM agents a JOIN repos r ON r.id=a.repo_id WHERE a.id=?1", [parent])?
        .into_iter().next().ok_or("Helper needs a parent with a registered workspace")?;
    let parent_model = p["model_ref"].as_str().unwrap_or_default();
    let parent_strict = p["strict"] == 1;
    if repo != p["repo"].as_str() || (parent_strict && !strict) {
        return Err("Helpers must keep the parent's workspace, model recipient and restrictions".into());
    }
    // Same recipient as the parent, or (routing on, parent not Strict) an allowed, trusted, enabled
    // provider for this workspace. Rechecked at every provision.
    let model_ok = model.is_some_and(|m| {
        m == parent_model
            || (parent_strict == strict && m.split_once('/').zip(parent_model.split_once('/')).is_some_and(|((provider, _), (parent_provider, _))| provider == parent_provider))
            || (!parent_strict && !strict && crate::routing::helper_model_ok(ctx, repo, parent_model, m))
    });
    if !model_ok {
        return Err("Helpers must keep the parent's workspace, model recipient and restrictions".into());
    }
    if let Some(task) = task {
        if ctx.db.query("SELECT id FROM tasks WHERE id=?1 AND repo_id=?2", rusqlite::params![task,repo])?.is_empty() {
            return Err("Helper task is outside the parent's workspace".into());
        }
    }
    Ok(())
}

async fn provision(ctx: &Arc<Ctx>, id: &str, fresh: bool, brief: Option<String>) -> Result<(), String> {
    let row = get_row(ctx, id).ok_or("agent vanished")?;
    let name = row["name"].as_str().unwrap_or_default().to_string();
    let model_ref = row["model_ref"].as_str().unwrap_or_default().to_string();
    let strict = row["strict"].as_i64() == Some(1);
    task_scope(ctx, row["repo_id"].as_str(), row["task_id"].as_str())?;
    if let Some(parent) = row["parent_id"].as_str() {
        helper_scope(ctx, parent, row["repo_id"].as_str(), Some(&model_ref), row["task_id"].as_str(), strict)?;
    }
    let port = row["port_base"].as_i64().unwrap_or(42000);
    let (provider, model_id) = providers::resolve(ctx, Some(&model_ref))?;
    if strict {
        crate::sandbox::available()?;
    }

    // Dirs (scratch is a ledger resource deleted with the agent).
    let dir = ctx.agent_dir(&name);
    let (tmp, scratch, hal_dir) = (dir.join("tmp"), dir.join("scratch"), dir.join("hal"));
    for d in [&tmp, &scratch, &hal_dir, &scratch.join("home")] {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    if fresh {
        crate::reaper::register(ctx, Some(id), "scratch_dir", &dir.to_string_lossy(), json!({ "agent": name }));
    }

    // Worktree.
    let mut worktree: Option<PathBuf> = None;
    if let Some(repo) = row["repo_id"].as_str() {
        let existing = ctx
            .db
            .query("SELECT path FROM worktrees WHERE agent_id=?1 AND state='active' LIMIT 1", [id])?;
        worktree = match existing.first().and_then(|r| r["path"].as_str()) {
            Some(p) if !Path::new(p).is_dir() => {
                return Err(format!(
                    "The agent's worktree folder {p} is missing (deleted or moved). Remove the agent, or restore the folder and press Resume."
                ));
            }
            Some(_) => Some(crate::codeindex::resolve_agent(ctx, id)?.wt.ok_or("Worktree unavailable")?.path),
            None => {
                let (c, repo, n, aid) = (ctx.clone(), repo.to_string(), name.clone(), id.to_string());
                let base = row["base_ref"].as_str().map(str::to_string);
                let wt = tokio::task::spawn_blocking(move || {
                    crate::workspace::create_worktree(&c, &repo, Some(&aid), &n, base.as_deref())
                })
                .await
                .map_err(|e| e.to_string())??;
                Some(wt.path)
            }
        };
    }
    let cwd = worktree.clone().unwrap_or_else(|| scratch.clone());

    // Tokens: gateway (model traffic, attribution) and MCP (agent tools).
    let only = if strict || row["parent_id"].is_string() { Some(vec![provider.id.clone()]) } else { None };
    let gw_token = ctx.gateway.issue_token(&name, only.clone());
    let mcp_token = crate::mcp::issue_token(id);

    let setup = providers::hal_setup(
        ctx,
        &hal_dir.join("hal"),
        &ConfigOpts { token: Some(gw_token), only, no_subscriptions: strict, default_ref: Some(model_ref.clone()) },
    );
    let mut config = setup.config;
    config["server"]["workspace"] = json!(cwd);
    config["permissions"] = permission_rules(strict, &[&tmp, &scratch]);
    config["limits"] = json!({ "workspace": { "allow_outside": false } });
    let role = row["role"].as_str().unwrap_or("worker").to_string();
    let parent_name = row["parent_id"]
        .as_str()
        .and_then(|pid| get_row(ctx, pid))
        .and_then(|pr| pr["name"].as_str().map(str::to_string));
    let mut extra = prompt_rules(ctx, strict);
    let seed_query = brief.as_deref().unwrap_or("");
    // Personal/imported memories are not standing rules. Agents may query ID-bound memory only.
    // Run codebase map, project docs, and session memory context concurrently to cut startup latency.
    let cmap_fut = {
        let repo_id = row["repo_id"].as_str().map(str::to_string);
        let tokens = crate::codeindex::map_tokens(providers::context_window(ctx, &provider.id, &model_id));
        let coordinates = matches!(role.as_str(), "orchestrator" | "coordinator" | "reviewer");
        let (c_map, wt) = (ctx.clone(), worktree.clone());
        async move {
            let Some(rid) = repo_id else { return Ok::<Option<String>, String>(None); };
            tokio::task::spawn_blocking(move || {
                crate::codeindex::prompt_map(&c_map, &rid, wt.as_deref(), tokens, coordinates)
            })
            .await
            .map_err(|e| e.to_string())
        }
    };
    let docs_fut = {
        let doc_root = worktree.clone().or_else(|| {
            row["repo_id"].as_str().and_then(|repo_id| {
                ctx.db
                    .query("SELECT path FROM repos WHERE id=?1 LIMIT 1", [repo_id])
                    .ok()
                    .and_then(|r| r.into_iter().next())
                    .and_then(|r| r["path"].as_str().map(PathBuf::from))
            })
        });
        async move {
            let Some(root) = doc_root else { return Ok::<Option<String>, String>(None); };
            tokio::task::spawn_blocking(move || project_docs_prompt(&root))
                .await
                .map_err(|e| e.to_string())
        }
    };
    let mem_fut = agent_session_context_async(ctx, strict, row["repo_id"].as_str(), Some(&model_ref), seed_query);
    let (cmap_res, docs_res, session_ctx) = tokio::join!(cmap_fut, docs_fut, mem_fut);
    if let Some(cmap) = cmap_res? {
        extra.push_str(&cmap);
    }
    if let Some(docs) = docs_res? {
        extra.push_str(&docs);
    }
    extra.push_str("\n<!-- PHILIUM_CACHE_BREAK -->\n");
    extra.push_str(&agent_identity_tail(&name, &role, parent_name.as_deref(), worktree.as_deref()));
    if crate::board::grill_me_enabled(ctx, id, row["repo_id"].as_str()) {
        extra.push_str("\n## Grill-me mode (enabled)\n");
        extra.push_str(crate::board::GRILL_ME);
    }
    extra.push_str(&session_ctx);
    if let Some(grants_block) = crate::access::active_grants_prompt(ctx, id) {
        extra.push_str(&grants_block);
    }
    config["prompt"] = json!({ "extra": extra });
    if let Some(url) = ctx.mcp_url.get() {
        config["mcp"] = json!({ "servers": { "philium": {
            "transport": "streamable_http",
            "url": url,
            "headers": { "Authorization": format!("Bearer {mcp_token}") },
            "timeout_secs": 900,
        }}});
    }
    crate::mcp_servers::merge(ctx, &mut config, row["repo_id"].as_str(), strict);

    let _ = crate::surfaces::ensure_shims(ctx);
    let path = format!(
        "{}:{}",
        ctx.data_dir.join("bin").display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())
    );
    let open_shim = crate::surfaces::open_shim_path(ctx).to_string_lossy().into_owned();
    let mut env = vec![
        ("PHILIUM_AGENT".to_string(), name.clone()),
        ("PHILIUM_PORT_BASE".into(), port.to_string()),
        ("PORT".into(), port.to_string()),
        ("TMPDIR".into(), tmp.to_string_lossy().into()),
        ("KUBECONFIG".into(), dir.join("kubeconfig").to_string_lossy().into()),
        ("COMPOSE_PROJECT_NAME".into(), format!("philium-{name}")),
        ("BROWSER".into(), open_shim),
        ("PATH".into(), path),
    ];
    if !strict && cfg!(target_os = "macos") {
        env.push(("PHILIUM_BUILD_SLOTS".into(), crate::surfaces::build_slots(ctx).to_string()));
        env.push(("PHILIUM_BUILD_SLOT_DIR".into(), ctx.data_dir.join("build-slots").to_string_lossy().into()));
        env.push(("PHILIUM_COMPILE_SLOTS".into(), crate::surfaces::compile_slots().to_string()));
        if ctx.setting("build.go_trimpath", "true") == "true" {
            env.push(("PHILIUM_GO_TRIMPATH".into(), "1".into()));
            env.push(("PHILIUM_GO_TRIMPATH_TESTS".into(), "auto".into()));
        }
    }
    // The Go build cache lives in Philium's data folder, not the home folder: the home one grows
    // to tens of gigabytes and Spotlight indexes every file in it, which costs a core. It is also
    // one shared cache for all agents of all repos, so they reuse each other's compiled packages.
    if !strict {
        let go_cache = ctx.data_dir.join("go-build");
        if std::fs::create_dir_all(&go_cache).is_ok() {
            crate::surfaces::hide_from_spotlight(&go_cache);
            env.push(("GOCACHE".into(), go_cache.to_string_lossy().into()));
        }
    }
    // Agent worktrees of one repo share a target dir so each new worktree does not compile cold.
    // Strict agents cannot reach Philium's data folder and must not share build output with
    // trusted agents, so theirs stays in their private home.
    if let Some(rid) = row["repo_id"].as_str() {
        let t = if strict { scratch.join("home/.cache/philium/cargo-target") } else { ctx.data_dir.join("cargo-target").join(rid) };
        if worktree.as_ref().is_some_and(|w| w.join("Cargo.toml").exists() || w.join("src-tauri/Cargo.toml").exists()) && std::fs::create_dir_all(&t).is_ok() {
            env.push(("CARGO_TARGET_DIR".into(), t.to_string_lossy().into()));
        }
        // Caches the repository declares for any tool (`.philium/pipeline.yaml` `caches:`).
        if let Some(r) = crate::workspace::repo(ctx, rid) {
            if let (Some(path), Some(branch)) = (r["path"].as_str(), r["default_branch"].as_str()) {
                let strict_home = strict.then(|| scratch.join("home"));
                env.extend(crate::storage::repo_cache_env(ctx, rid, Path::new(path), branch, strict_home.as_deref()));
            }
        }
    }
    if strict {
        env.extend(crate::sandbox::env(ctx, &name));
    } else if let Some(remote_url) = row["repo_id"]
        .as_str()
        .and_then(|rid| crate::workspace::repo(ctx, rid))
        .and_then(|r| r["remote_url"].as_str().map(str::to_string))
    {
        env.extend(account_git_env(ctx, &remote_url));
    }
    let mut launch_env = env.clone();
    launch_env.extend(setup.env);

    let policy = strict.then(|| {
        let repo_id = row["repo_id"].as_str().map(str::to_string);
        let repo_path = worktree
            .as_ref()
            .and(repo_id.as_deref())
            .and_then(|r| crate::workspace::repo(ctx, r))
            .and_then(|r| r["path"].as_str().map(PathBuf::from));
        let (mut ro, mut rw) = repo_id.as_deref().map(|r| crate::sandbox::grant_paths(ctx, r)).unwrap_or_default();
        if let Some(p) = repo_path {
            // Source checkout read-only; its .git writable so worktree commits land.
            rw.push(p.join(".git"));
            ro.push(p);
        }
        crate::sandbox::Policy { workdir: cwd.clone(), scratch: dir.clone(), hal_dir: hal_dir.clone(), read_only: ro, read_write: rw, allow_hosts: vec![] }
    });
    if let Some(ref p) = policy {
        crate::sandbox::register_policy(&name, p);
    }

    let (cfg, hd, cwd2, allow_logins) = (config, hal_dir.clone(), cwd.clone(), setup.allow_logins);
    let wrap_policy = policy.clone();
    let hal = tokio::task::spawn_blocking(move || {
        Hal::start(hal::Launch {
            dir: &hd,
            config: cfg,
            cwd: Some(&cwd2),
            env: launch_env,
            allow_logins,
            wrap: wrap_policy.map(|p| crate::sandbox::wrap(&p)).or_else(crate::sandbox::trusted_wrap).map(|w| {
                Box::new(move |b: &Path| w(b)) as Box<dyn Fn(&Path) -> (PathBuf, Vec<String>)>
            }),
        })
    })
    .await
    .map_err(|e| e.to_string())??;
    crate::util::lower_priority(Some(hal.pid), crate::util::agent_nice(ctx));
    let hal = Arc::new(hal);
    // Every start gets a ledger row (resume too), and the previous HAL's row
    // is released: that process is gone, and its PID may be reused.
    if let Ok(prev) = ctx.db.query(
        "SELECT id FROM resources WHERE agent_id=?1 AND kind='process' AND state!='released' AND meta LIKE '%\"what\":\"hal\"%'",
        [id],
    ) {
        for r in prev {
            if let Some(rid) = r["id"].as_str() {
                crate::reaper::release(ctx, rid);
            }
        }
    }
    crate::reaper::register(ctx, Some(id), "process", &hal.pid.to_string(), json!({ "what": "hal" }));

    // Session: reuse on resume (HAL keeps it in its own SQLite).
    let session = match row["hal_session_id"].as_str().filter(|_| !fresh) {
        Some(s) if hal.call(reqwest::Method::GET, &format!("/sessions/{s}"), None).await.is_ok() => s.to_string(),
        _ => {
            let s = hal
                .call(
                    reqwest::Method::POST,
                    "/sessions",
                    Some(json!({ "workspace": cwd, "title": name, "model": model_ref })),
                )
                .await?;
            s["id"].as_str().ok_or("HAL returned no session id")?.to_string()
        }
    };
    // Re-apply the saved reasoning effort after every start.
    if let Some(e) = ctx.db.kv_get(&format!("agent.effort.{id}")).filter(|e| e != "default") {
        if let Ok(valid) = providers::validate_effort_for_ref(ctx, Some(&model_ref), &e) {
            ctx.gateway.set_effort(Some(&name), Some(&valid));
            let _ = hal.call(reqwest::Method::PATCH, &format!("/sessions/{session}"), Some(json!({ "effort": valid }))).await;
        } else {
            ctx.gateway.set_effort(Some(&name), None);
            let _ = ctx.db.kv_set(&format!("agent.effort.{id}"), "default");
        }
    } else {
        ctx.gateway.set_effort(Some(&name), None);
    }
    ctx.db.exec(
        "UPDATE agents SET hal_session_id=?2, token_hash=?3 WHERE id=?1",
        rusqlite::params![id, session, short_hash(&mcp_token)],
    )?;

    let pump = tokio::spawn(pump_events(ctx.clone(), id.to_string(), hal.clone(), session.clone()));
    let rt = Arc::new(Runtime { hal: hal.clone(), session: session.clone(), name: name.clone(), cwd, strict, env, policy, turns: Default::default(), pump });
    if let Some(old) = runtimes().lk().insert(id.to_string(), rt) {
        old.pump.abort();
        tokio::task::spawn_blocking(move || old.hal.stop());
    }
    let _ = ctx.db.kv_set(&format!("agent_error.{id}"), "");
    set_state(ctx, id, "idle");
    // Now that it runs, the agent holds the open work that was handed to it (first start and Resume).
    crate::board::reclaim_assigned(ctx, id);
    // Pre-warm the agent's persistent bash shell in the background so its first command runs immediately.
    {
        let (c_sh, id_sh) = (ctx.clone(), id.to_string());
        tokio::spawn(async move {
            crate::agentshell::prewarm(&c_sh, &id_sh).await;
        });
    }

    if let Some(b) = brief.filter(|b| !b.trim().is_empty()) {
        send(ctx, id, &b).await?;
    } else {
        // A resumed agent picks up what arrived while it was stopped.
        deliver_mail(ctx, id);
    }
    Ok(())
}

fn short_hash(s: &str) -> String {
    use sha2::Digest;
    let d = sha2::Sha256::digest(s.as_bytes());
    d.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Follow HAL's SSE stream, keep agent state current, batch events to the UI.
async fn pump_events(ctx: Arc<Ctx>, id: String, hal: Arc<Hal>, session: String) {
    use futures_util::StreamExt;
    let mut after: i64 = ctx
        .db
        .kv_get(&format!("agent_seq.{id}"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut persisted_seq = after;
    let mut current_state = get_row(&ctx, &id)
        .and_then(|r| r["state"].as_str().map(str::to_string))
        .unwrap_or_else(|| "idle".to_string());
    loop {
        if let Some(reason) = hal.exit_reason() {
            let (c, i, h) = (ctx.clone(), id.clone(), hal.clone());
            let _ = tokio::task::spawn_blocking(move || on_hal_exit(&c, &i, &h, &reason)).await;
            return;
        }
        let url = format!("{}/sessions/{session}/events?stream=true&after={after}", hal.base);
        let resp = match hal.client.get(&url).bearer_auth(&hal.token).send().await {
            Ok(r) if r.status().is_success() => r,
            _ => {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut batch: Vec<Value> = vec![];
        let mut last_flush = std::time::Instant::now();
        let mut last_db_sync = std::time::Instant::now();
        let mut dirty_active = false;
        let mut force_db_sync = false;
        loop {
            let next = tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await;
            match next {
                Ok(Some(Ok(chunk))) => {
                    buf.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(pos) = buf.find("\n\n") {
                        let block: String = buf.drain(..pos + 2).collect();
                        for ev in parse_sse(&block) {
                            if let Some(s) = ev["seq"].as_i64() {
                                after = after.max(s);
                            }
                            if apply_event(&ctx, &id, &ev, &mut current_state, &mut dirty_active) {
                                force_db_sync = true;
                            }
                            batch.push(ev);
                        }
                    }
                }
                Ok(Some(Err(_))) | Ok(None) => break,
                Err(_) => {} // timeout tick: flush below
            }
            if !batch.is_empty() && (last_flush.elapsed().as_millis() >= 100 || batch.len() > 200) {
                ctx.emit("agents:events", json!({ "id": id, "events": std::mem::take(&mut batch) }));
                ctx.emit("agents:progress", json!({ "id": id, "progress": progress_json(&id) }));
                last_flush = std::time::Instant::now();
            }
            if force_db_sync || last_db_sync.elapsed().as_millis() >= 1500 {
                if after > persisted_seq {
                    let _ = ctx.db.kv_set(&format!("agent_seq.{id}"), &after.to_string());
                    persisted_seq = after;
                }
                if dirty_active {
                    let _ = ctx.db.exec(
                        "UPDATE agents SET last_active_at=?2 WHERE id=?1",
                        rusqlite::params![id, now()],
                    );
                    dirty_active = false;
                }
                force_db_sync = false;
                last_db_sync = std::time::Instant::now();
            }
        }
        if !batch.is_empty() {
            ctx.emit("agents:events", json!({ "id": id, "events": batch }));
            ctx.emit("agents:progress", json!({ "id": id, "progress": progress_json(&id) }));
        }
        if after > persisted_seq {
            let _ = ctx.db.kv_set(&format!("agent_seq.{id}"), &after.to_string());
            persisted_seq = after;
        }
        if dirty_active {
            let _ = ctx.db.exec(
                "UPDATE agents SET last_active_at=?2 WHERE id=?1",
                rusqlite::params![id, now()],
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

/// The agent's HAL exited on its own (crash, OOM kill, signal). Clean up what
/// runs on its behalf and park the agent in `failed` with a readable reason so
/// the UI can offer Resume. No-op if the runtime was already replaced/stopped.
fn on_hal_exit(ctx: &Arc<Ctx>, id: &str, hal: &Arc<Hal>, reason: &str) {
    let owned = {
        let mut map = runtimes().lk();
        match map.get(id) {
            Some(rt) if Arc::ptr_eq(&rt.hal, hal) => map.remove(id).is_some(),
            _ => false,
        }
    };
    if !owned {
        return;
    }
    let msg = format!("{reason}. Press Resume to restart it.");
    let _ = ctx.db.kv_set(&format!("agent_error.{id}"), &msg);
    if let Some(n) = get_row(ctx, id).and_then(|r| r["name"].as_str().map(str::to_string)) {
        ctx.gateway.revoke_agent(&n);
        crate::sandbox::revoke(&n);
    }
    crate::mcp::revoke(id);
    crate::access::cleanup_agent(ctx, id);
    crate::native::on_agent_end(ctx, id);
    crate::library::clear_agent_reminder_state(id);
    crate::library::schedule_session_observe(ctx, id);
    crate::terminals::kill_agent(ctx, id);
    hal.stop();
    set_state(ctx, id, "failed");
    ctx.log_event("agent_hal_exited", Some(id), &json!({ "reason": reason }));
    ctx.emit("agents:error", json!({ "id": id, "error": msg }));
}

pub fn parse_sse(block: &str) -> Vec<Value> {
    let data: Vec<&str> = block
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim_start)
        .collect();
    if data.is_empty() {
        return vec![];
    }
    serde_json::from_str::<Value>(&data.join("\n")).ok().into_iter().filter(|v| v.get("type").is_some()).collect()
}

/// Waits before an agent stopped by a provider's rate limit continues on its own, in minutes.
/// After the last one it stays idle until the person sends something.
const RATE_LIMIT_WAITS: [i64; 6] = [2, 5, 10, 20, 30, 60];
const CONTINUE_AFTER_LIMIT: &str = "Philium: your last step was stopped by the model provider's rate limit, which has had time to reset. Continue where you left off. Do not repeat work that is already recorded.";

/// A turn refused because the account or the provider is over its limit, as opposed to a
/// request that is wrong. Retrying the same request later is the fix.
pub(crate) fn rate_limited(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("http 429") || e.contains(" 429 ") || e.contains("rate_limit") || e.contains("rate limit") || e.contains("overloaded")
}

fn retry_key(id: &str) -> String {
    format!("agent.retry.{id}")
}

/// When a rate-limited agent continues, if it will: `{attempt, until}` or `{attempt, gave_up}`.
pub(crate) fn retry_state(ctx: &Ctx, id: &str) -> Option<Value> {
    ctx.db.kv_get(&retry_key(id)).filter(|s| !s.is_empty()).and_then(|s| serde_json::from_str(&s).ok())
}

/// Schedule the agent to continue after the next wait. Agents of one provider hit its limit
/// together, so each waits a little longer than the others, by a few seconds from its id.
fn schedule_continue(ctx: &Arc<Ctx>, id: &str) {
    let attempt = retry_state(ctx, id).and_then(|v| v["attempt"].as_u64()).unwrap_or(0) as usize;
    let Some(minutes) = RATE_LIMIT_WAITS.get(attempt) else {
        let _ = ctx.db.kv_set(&retry_key(id), &json!({ "attempt": attempt, "gave_up": true }).to_string());
        ctx.log_event("agent_rate_limit_gave_up", Some(id), &json!({ "attempts": attempt }));
        ctx.emit("agents:changed", json!({ "id": id }));
        crate::attention::refresh(ctx);
        return;
    };
    let spread = id.bytes().fold(0i64, |h, b| (h * 31 + b as i64) % 45) * 1000;
    let until = now() + minutes * 60_000 + spread;
    let _ = ctx.db.kv_set(&retry_key(id), &json!({ "attempt": attempt + 1, "until": until }).to_string());
    ctx.log_event("agent_rate_limited", Some(id), &json!({ "attempt": attempt + 1, "continues_at": until }));
    ctx.emit("agents:changed", json!({ "id": id }));
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    let (ctx, id) = (ctx.clone(), id.to_owned());
    handle.spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis((until - now()).max(0) as u64)).await;
        // Only this schedule, and only an idle running agent: the person may have sent
        // something meanwhile, stopped the agent, or a later failure rescheduled it.
        if retry_state(&ctx, &id).and_then(|v| v["until"].as_i64()) != Some(until) {
            return;
        }
        if get_row(&ctx, &id).map_or(true, |r| r["state"] != "idle") || runtime(&id).is_none() {
            return;
        }
        if let Err(e) = send(&ctx, &id, CONTINUE_AFTER_LIMIT).await {
            ctx.log_event("agent_continue_failed", Some(&id), &json!({ "error": e }));
        }
    });
}

/// Agent state machine driven by HAL events.
pub fn next_state(current: &str, event_type: &str) -> Option<&'static str> {
    if matches!(current, "stopped" | "failed" | "done" | "tearing_down") {
        return None;
    }
    match event_type {
        "turn.started" | "model.started" | "tool.started" | "permission.resolved" => Some("running"),
        "permission.requested" => Some("waiting"),
        "assistant.completed" | "turn.cancelled" => Some("idle"),
        "turn.failed" => Some("idle"),
        _ => None,
    }
}

fn is_state_event(ty: &str) -> bool {
    matches!(
        ty,
        "turn.started"
            | "model.started"
            | "tool.started"
            | "permission.resolved"
            | "permission.requested"
            | "assistant.completed"
            | "turn.cancelled"
            | "turn.failed"
    )
}

/// What a long-running agent is doing right now, derived only from HAL lifecycle
/// events: the turn's start, the tool in flight, the last event time, and a
/// checklist parsed from markdown checkboxes in its latest assistant text.
#[derive(Default, Clone)]
struct Progress {
    turn_started_at: Option<i64>,
    turn_ended_at: Option<i64>,
    last_event_at: i64,
    tools_run: u32,
    tools: Vec<(String, String, Value)>,
    last_tool: Option<(String, Value)>,
    text: String,
    checklist: Vec<(bool, String)>,
    phase: &'static str,
}

fn progress_map() -> &'static Mutex<HashMap<String, Progress>> {
    static P: OnceLock<Mutex<HashMap<String, Progress>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

/// `- [x] item` / `* [ ] item` / `1. [x] item` lines, in order. The last block wins.
pub fn parse_checklist(text: &str) -> Vec<(bool, String)> {
    let mut out = vec![];
    for line in text.lines() {
        let t = line.trim_start();
        let t = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| {
                let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
                if digits > 0 { t[digits..].strip_prefix(". ") } else { None }
            });
        let Some(t) = t else { continue };
        let (done, rest) = if let Some(r) = t.strip_prefix("[x]").or_else(|| t.strip_prefix("[X]")) {
            (true, r)
        } else if let Some(r) = t.strip_prefix("[ ]") {
            (false, r)
        } else {
            continue;
        };
        let label = rest.trim();
        if !label.is_empty() {
            out.push((done, label.chars().take(140).collect()));
        }
    }
    out.truncate(40);
    out
}

fn track_progress(id: &str, ev: &Value) {
    let ty = ev["type"].as_str().unwrap_or("");
    let ts = crate::db::now();
    let mut map = progress_map().lk();
    let p = map.entry(id.to_string()).or_default();
    p.last_event_at = ts;
    match ty {
        "turn.started" => {
            let checklist = std::mem::take(&mut p.checklist);
            *p = Progress { turn_started_at: Some(ts), last_event_at: ts, checklist, phase: "thinking", ..Default::default() };
        }
        "model.started" => p.phase = "thinking",
        "model.retrying" => p.phase = "retrying",
        "model.delta" => {
            if let Some(d) = ev["delta"].as_str() {
                p.phase = "writing";
                p.text.push_str(d);
                if p.text.len() > 32_000 {
                    let cut = p.text.len() - 24_000;
                    let cut = (cut..p.text.len()).find(|i| p.text.is_char_boundary(*i)).unwrap_or(0);
                    p.text.drain(..cut);
                }
            }
        }
        "model.finished" => {
            let list = parse_checklist(&p.text);
            if !list.is_empty() {
                p.checklist = list;
            }
            p.text.clear();
        }
        "tool.started" => {
            let tool = ev["tool"].as_str().unwrap_or("tool").to_string();
            let call = ev["call_id"].as_str().unwrap_or_default().to_string();
            p.tools.push((call, tool.clone(), ev["arguments"].clone()));
            p.last_tool = Some((tool, ev["arguments"].clone()));
            p.tools_run += 1;
            p.phase = "working";
        }
        "tool.finished" => {
            let call = ev["call_id"].as_str().unwrap_or_default();
            p.tools.retain(|(c, _, _)| c != call);
        }
        "permission.requested" => p.phase = "approval",
        "permission.resolved" => p.phase = "working",
        "assistant.completed" | "turn.failed" | "turn.cancelled" => {
            if let Some(t) = ev["text"].as_str() {
                let list = parse_checklist(t);
                if !list.is_empty() {
                    p.checklist = list;
                }
            }
            p.tools.clear();
            p.text.clear();
            p.turn_ended_at = Some(ts);
            p.phase = "idle";
        }
        _ => {}
    }
}

/// The plan an agent publishes with `plan_update`: one intent line, then phases of items with a
/// status each. Kept in kv (`agent_workplan.<id>`) so it survives restarts and shows on its card.
pub fn set_work_plan(ctx: &Ctx, id: &str, a: &Value) -> Result<Value, String> {
    let clip = |v: &Value, n: usize| v.as_str().map(|s| s.trim().chars().take(n).collect::<String>()).filter(|s| !s.is_empty());
    let intent = clip(&a["intent"], 200).ok_or("intent is required: one line saying what you are trying to achieve")?;
    let status = |v: &Value| match v.as_str().unwrap_or("pending") {
        "done" | "completed" => "done",
        "active" | "in_progress" | "doing" => "active",
        "blocked" => "blocked",
        _ => "pending",
    };
    let mut phases = vec![];
    for ph in a["phases"].as_array().map(|v| v.as_slice()).unwrap_or_default().iter().take(12) {
        let items: Vec<Value> = ph["items"].as_array().map(|v| v.as_slice()).unwrap_or_default().iter().take(30)
            .filter_map(|it| {
                let text = clip(&it["text"], 160).or_else(|| clip(it, 160))?;
                Some(json!({ "text": text, "status": status(&it["status"]) }))
            })
            .collect();
        let name = clip(&ph["name"], 80).unwrap_or_else(|| format!("Phase {}", phases.len() + 1));
        if !items.is_empty() {
            phases.push(json!({ "name": name, "items": items }));
        }
    }
    let plan = json!({ "intent": intent, "phases": phases, "updated_at": crate::db::now() });
    ctx.db.kv_set(&format!("agent_workplan.{id}"), &plan.to_string())?;
    ctx.emit("agents:changed", json!({ "id": id }));
    Ok(plan_summary(&plan))
}

pub fn get_work_plan(ctx: &Ctx, id: &str) -> Value {
    ctx.db.kv_get(&format!("agent_workplan.{id}")).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null)
}

/// Intent, per-phase state, and the item in progress (or the next one).
pub fn plan_summary(plan: &Value) -> Value {
    if plan.is_null() {
        return Value::Null;
    }
    let mut current = Value::Null;
    let mut next = Value::Null;
    let (mut done, mut total) = (0, 0);
    let phases: Vec<Value> = plan["phases"].as_array().map(|v| v.as_slice()).unwrap_or_default().iter().map(|ph| {
        let items = ph["items"].as_array().map(|v| v.as_slice()).unwrap_or_default();
        let n_done = items.iter().filter(|i| i["status"] == "done").count();
        done += n_done;
        total += items.len();
        for i in items {
            if current.is_null() && (i["status"] == "active" || i["status"] == "blocked") {
                current = json!({ "phase": ph["name"], "text": i["text"], "status": i["status"] });
            }
            if next.is_null() && i["status"] == "pending" {
                next = json!({ "phase": ph["name"], "text": i["text"], "status": "pending" });
            }
        }
        let state = if n_done == items.len() { "done" } else if items.iter().any(|i| i["status"] == "blocked") { "blocked" } else if n_done > 0 || items.iter().any(|i| i["status"] == "active") { "active" } else { "pending" };
        json!({ "name": ph["name"], "state": state, "done": n_done, "total": items.len() })
    }).collect();
    json!({
        "intent": plan["intent"],
        "phases": phases,
        "current": if current.is_null() { next } else { current },
        "done": done,
        "total": total,
        "updated_at": plan["updated_at"],
        "items": plan["phases"],
    })
}

/// A lead's view: its own plan, plus one line per helper (intent and current item, or state).
/// `plans` maps agent id to its `plan_summary`.
fn rollup_rows(helpers: &[Value], plans: &HashMap<String, Value>) -> Value {
    json!(helpers.iter().map(|h| {
        let s = h["id"].as_str().and_then(|id| plans.get(id)).cloned().unwrap_or(Value::Null);
        json!({ "id": h["id"], "name": h["name"], "state": h["state"], "intent": s["intent"], "current": s["current"], "done": s["done"], "total": s["total"] })
    }).collect::<Vec<_>>())
}

fn progress_json(id: &str) -> Value {
    let map = progress_map().lk();
    let Some(p) = map.get(id) else { return Value::Null };
    let current = p.tools.last().map(|(_, t, a)| json!({ "tool": t, "arguments": a }));
    let last = p.last_tool.as_ref().map(|(t, a)| json!({ "tool": t, "arguments": a }));
    let done = p.checklist.iter().filter(|(d, _)| *d).count();
    json!({
        "phase": p.phase,
        "turn_started_at": p.turn_started_at,
        "turn_ended_at": p.turn_ended_at,
        "last_event_at": p.last_event_at,
        "tools_run": p.tools_run,
        "tools_running": p.tools.len(),
        "current_tool": current,
        "last_tool": last,
        "checklist": p.checklist.iter().map(|(d, t)| json!({ "done": d, "text": t })).collect::<Vec<_>>(),
        "checklist_done": done,
        "checklist_total": p.checklist.len(),
    })
}

fn apply_event(
    ctx: &Arc<Ctx>,
    id: &str,
    ev: &Value,
    current_state: &mut String,
    dirty_active: &mut bool,
) -> bool {
    let ty = ev["type"].as_str().unwrap_or("");
    track_progress(id, ev);
    if ty == "model.delta" {
        return false;
    }
    let mut flush_now = false;
    if is_state_event(ty) {
        if let Some(st) = get_row(ctx, id).and_then(|r| r["state"].as_str().map(str::to_string)) {
            *current_state = st;
        }
        if let Some(s) = next_state(current_state, ty) {
            if s == "idle" {
                deliver_mail(ctx, id);
                flush_now = true;
            }
            if s != current_state.as_str() {
                set_state(ctx, id, s);
                *current_state = s.to_string();
                *dirty_active = false;
                flush_now = true;
            } else {
                *dirty_active = true;
            }
        }
    } else {
        *dirty_active = true;
    }
    if crate::notify::classify(ty).is_some() {
        let name = get_row(ctx, id).and_then(|r| r["name"].as_str().map(str::to_string)).unwrap_or_default();
        crate::notify::on_event(ctx, id, &name, ev);
    }
    match ty {
        "permission.requested" => {
            ctx.emit("agents:approval", json!({ "id": id, "event": ev }));
            flush_now = true;
        }
        "turn.failed" => {
            ctx.log_event("agent_turn_failed", Some(id), &json!({ "error": ev["error"] }));
            let error = ev["error"].as_str().map(str::to_string).unwrap_or_else(|| ev["error"].to_string());
            if let Some(arow) = get_row(ctx, id) {
                if arow["strict"].as_i64() != Some(1) {
                    let repo_id = arow["repo_id"].as_str().filter(|s| !s.is_empty());
                    let rems = crate::library::error_reminders(ctx, repo_id, &error);
                    if let Some(txt) = crate::library::format_trigger_reminders("on_error", &rems) {
                        crate::library::push_agent_reminder(id, txt);
                    }
                }
            }
            if rate_limited(&error) {
                schedule_continue(ctx, id);
            } else {
                // Without this a failed turn only showed as "idle": the agent looked finished.
                let _ = ctx.db.kv_set(&format!("agent_error.{id}"), &turn_failed_message(&error));
                ctx.emit("agents:changed", json!({ "id": id }));
            }
            flush_now = true;
        }
        "turn.started" => {
            if ctx.db.kv_get(&format!("agent_error.{id}")).is_some_and(|e| e.starts_with(TURN_FAILED_PREFIX)) {
                let _ = ctx.db.kv_set(&format!("agent_error.{id}"), "");
                ctx.emit("agents:changed", json!({ "id": id }));
            }
        }
        "context.compacted" => {
            if let Some(arow) = get_row(ctx, id) {
                if arow["strict"].as_i64() != Some(1) {
                    crate::library::reset_agent_path_reminders(id);
                    let repo_id = arow["repo_id"].as_str().filter(|s| !s.is_empty());
                    let rems = crate::library::compaction_reminders(ctx, repo_id);
                    if let Some(txt) = crate::library::format_trigger_reminders("on_compact", &rems) {
                        crate::library::push_agent_reminder(id, txt);
                    }
                    if let Some(rid) = repo_id {
                        if let Some(note) = crate::library::working_note_prompt(ctx, rid) {
                            crate::library::push_agent_reminder(id, format!("[Post-compaction handoff]{note}"));
                        }
                    }
                }
            }
            flush_now = true;
        }
        // A step that went through: the limit is behind it.
        "assistant.completed" => {
            if retry_state(ctx, id).is_some() {
                let _ = ctx.db.kv_set(&retry_key(id), "");
                ctx.emit("agents:changed", json!({ "id": id }));
            }
            crate::library::schedule_session_observe(ctx, id);
            flush_now = true;
        }
        _ => {}
    }
    flush_now
}

fn rt(id: &str) -> Result<Arc<Runtime>, String> {
    let r = runtime(id).ok_or_else(|| "agent is not running (resume it first)".to_string())?;
    if let Some(reason) = r.hal.exit_reason() {
        return Err(format!("{reason}. Press Resume to restart it."));
    }
    Ok(r)
}

fn next_model_key(id: &str) -> String {
    format!("agent.next_model.{id}")
}

fn validate_manual_model(ctx: &Ctx, id: &str, row: &Value, model: &str) -> Result<String, String> {
    let (p, m) = providers::resolve(ctx, Some(model))?;
    let strict = row["strict"].as_i64() == Some(1);
    let same_provider = row["model_ref"].as_str().and_then(|r| r.split_once('/')).is_some_and(|(id, _)| id == p.id);
    if strict && (p.trusted || !same_provider) {
        return Err("A Strict agent can only switch models within its provider".into());
    }
    if !strict && !p.trusted {
        return Err("Switching to an untrusted provider needs a new Strict agent".into());
    }
    if !same_provider && (row["parent_id"].is_string() || !ctx.db.query("SELECT id FROM agents WHERE parent_id=?1 LIMIT 1", [id])?.is_empty()) {
        return Err("This agent is in a helper family. Pick another model on the same provider, or start a separate agent to switch providers.".into());
    }
    Ok(format!("{}/{}", p.id, m))
}

async fn apply_manual_model(ctx: &Arc<Ctx>, id: &str, row: &Value, model: &str) -> Result<(), String> {
    let model = validate_manual_model(ctx, id, row, model)?;
    let cur_eff = ctx.db.kv_get(&format!("agent.effort.{id}")).unwrap_or_else(|| "default".into());
    let next_eff = providers::validate_effort_for_ref(ctx, Some(&model), &cur_eff).unwrap_or_else(|_| "default".into());
    if let Some(rt) = runtime(id) {
        rt.hal.call(reqwest::Method::PATCH, &format!("/sessions/{}", rt.session), Some(json!({ "model": model }))).await?;
    }
    ctx.db.exec("UPDATE agents SET model_ref=?2 WHERE id=?1", rusqlite::params![id, model])?;
    ctx.db.kv_set(&next_model_key(id), "")?;
    if next_eff != cur_eff {
        ctx.db.kv_set(&format!("agent.effort.{id}"), &next_eff)?;
    }
    ctx.gateway.set_effort(row["name"].as_str(), Some(&next_eff));
    ctx.emit("agents:changed", json!({ "id": id, "effort": next_eff }));
    Ok(())
}

pub async fn send(ctx: &Arc<Ctx>, id: &str, text: &str) -> Result<Value, String> {
    send_with_images(ctx, id, text, json!([])).await
}

/// Let HAL expose browser tools so its permission engine can ask the human.
/// This is not approval: permission_rules requires consent for Philium browser
/// MCP calls and still denies HAL's built-in browser implementation.
pub(crate) fn message_body(text: &str, images: Value) -> Value {
    json!({ "text": text, "images": images, "allow_browser": true })
}

pub async fn send_with_images(ctx: &Arc<Ctx>, id: &str, text: &str, images: Value) -> Result<Value, String> {
    if paused() {
        return Err(PAUSED_MSG.into());
    }
    let r = rt(id)?;
    let _turn = r.turns.lock().await;
    if let Some(model) = ctx.db.kv_get(&next_model_key(id)).filter(|m| !m.is_empty()) {
        let row = get_row(ctx, id).ok_or("Agent not found")?;
        if matches!(row["state"].as_str(), Some("running" | "waiting")) {
            return Err("session is busy. The model switch will apply to the next turn.".into());
        }
        apply_manual_model(ctx, id, &row, &model).await?;
    }
    if text != CONTINUE_AFTER_LIMIT {
        if let Some(v) = retry_state(ctx, id).filter(|v| v["until"].is_i64()) {
            let _ = ctx.db.kv_set(&retry_key(id), &json!({ "attempt": v["attempt"] }).to_string());
        }
    }
    // Only HAL events change turn state. A rejected request is not a new turn,
    // and setting state after acceptance can race a fast completion event.
    // A2: while a plan awaits approval every send is a read-only plan turn, whatever its source.
    let mut body = message_body(text, images);
    if plan_locked(ctx, id) {
        body["plan"] = json!(true);
        bump_plan_revision(ctx, id);
    }
    r.hal
        .call(reqwest::Method::POST, &format!("/sessions/{}/messages", r.session), Some(body))
        .await
}

/// U4: steering is a HAL session primitive. A HAL that does not offer it answers 404/405,
/// and the message goes to the ordinary queue instead, so nothing is lost or reordered.
pub(crate) fn steer_unsupported(err: &str) -> bool {
    err.starts_with("HAL 404") || err.starts_with("HAL 405") || err.starts_with("HAL 501")
}

/// Ask HAL to add `text` at the next tool boundary of the running turn.
/// Returns `{mode:"steer", receipt}` or `{mode:"queued", queue}` when HAL cannot steer.
async fn steer(ctx: &Arc<Ctx>, id: &str, text: &str, key: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Err("Nothing to send".into());
    }
    let r = rt(id)?;
    let body = json!({ "text": text, "idempotency_key": key });
    match r.hal.call(reqwest::Method::POST, &format!("/sessions/{}/steer", r.session), Some(body)).await {
        Ok(receipt) => Ok(json!({ "mode": "steer", "receipt": receipt })),
        Err(e) if steer_unsupported(&e) => {
            ctx.db.exec("INSERT INTO agent_queue(agent_id,text,images,created_at) VALUES(?1,?2,'[]',?3)", rusqlite::params![id, text, now()])?;
            ctx.emit("agents:queue", json!({ "id": id }));
            deliver_mail(ctx, id);
            Ok(json!({ "mode": "queued", "queue": queue_list(ctx, id)? }))
        }
        Err(e) => Err(e),
    }
}

fn plan_key(id: &str) -> String {
    format!("agent.{id}.plan")
}

/// Plan state: `{locked, revision}`. Locked means sends are planning-only until approved.
pub(crate) fn plan_state(ctx: &Ctx, id: &str) -> Value {
    ctx.db.kv_get(&plan_key(id)).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({ "locked": false, "revision": 0 }))
}

fn plan_locked(ctx: &Ctx, id: &str) -> bool {
    plan_state(ctx, id)["locked"].as_bool().unwrap_or(false)
}

fn bump_plan_revision(ctx: &Ctx, id: &str) {
    let mut st = plan_state(ctx, id);
    st["revision"] = json!(st["revision"].as_i64().unwrap_or(0) + 1);
    let _ = ctx.db.kv_set(&plan_key(id), &st.to_string());
    ctx.emit("agents:changed", json!({ "id": id, "plan": st }));
}

/// Enter plan mode, or approve the plan at `revision` and leave it. A stale revision stays locked.
pub(crate) fn set_plan(ctx: &Ctx, id: &str, lock: bool, revision: Option<i64>) -> Result<Value, String> {
    let mut st = plan_state(ctx, id);
    if !lock && st["locked"].as_bool() == Some(true) && revision != st["revision"].as_i64() {
        return Err("The plan changed since you reviewed it. Read the latest plan, then approve again.".into());
    }
    st["locked"] = json!(lock);
    ctx.db.kv_set(&plan_key(id), &st.to_string())?;
    ctx.emit("agents:changed", json!({ "id": id, "plan": st }));
    Ok(st)
}

/// What the person typed while the agent worked, oldest first, as one message: the text joined
/// by blank lines, the images together, and the rows it came from.
fn queued_message(ctx: &Ctx, id: &str) -> Option<(String, Value, Vec<i64>)> {
    let rows = ctx.db.query("SELECT id,text,images FROM agent_queue WHERE agent_id=?1 ORDER BY id", [id]).ok()?;
    if rows.is_empty() {
        return None;
    }
    let text = rows.iter().filter_map(|r| r["text"].as_str()).map(str::trim).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n");
    let images: Vec<Value> = rows.iter().flat_map(|r| serde_json::from_str::<Vec<Value>>(r["images"].as_str().unwrap_or("[]")).unwrap_or_default()).collect();
    Some((text, json!(images), rows.iter().filter_map(|r| r["id"].as_i64()).collect()))
}

fn queue_list(ctx: &Ctx, id: &str) -> Result<Value, String> {
    let rows = ctx.db.query("SELECT id,text,images,created_at FROM agent_queue WHERE agent_id=?1 ORDER BY id", [id])?;
    Ok(json!(rows.into_iter().map(|r| json!({
        "id": r["id"], "text": r["text"], "created_at": r["created_at"],
        "images": serde_json::from_str::<Vec<Value>>(r["images"].as_str().unwrap_or("[]")).map(|v| v.len()).unwrap_or(0),
    })).collect::<Vec<_>>()))
}

/// Hand an idle agent what is waiting for it. First what the person typed while it worked,
/// then mail from the person, its lead or its helpers. Called when mail or a queued message
/// arrives, when a turn ends and after a start, so a busy agent gets it when its turn ends.
/// Mail is limited to 30 automatic deliveries an hour per agent, so two agents cannot keep
/// each other busy; beyond that the mail waits in the inbox. The person's messages are not
/// limited.
pub fn deliver_mail(ctx: &Arc<Ctx>, id: &str) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    let (ctx, id) = (ctx.clone(), id.to_owned());
    handle.spawn(async move {
        // Let the turn that just ended settle before starting another.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let Some(row) = get_row(&ctx, &id) else { return };
        if row["state"] != "idle" || runtime(&id).is_none() {
            return;
        }
        if let Some((text, images, rows)) = queued_message(&ctx, &id) {
            match send_with_images(&ctx, &id, &text, images).await {
                Ok(_) => {
                    for r in rows {
                        let _ = ctx.db.exec("DELETE FROM agent_queue WHERE id=?1", [r]);
                    }
                    ctx.log_event("agent_queue_delivered", Some(&id), &json!({ "messages": text.matches("\n\n").count() + 1 }));
                }
                // Kept in the queue: the next turn end tries again.
                Err(e) => ctx.log_event("agent_queue_undelivered", Some(&id), &json!({ "error": e })),
            }
            ctx.emit("agents:queue", json!({ "id": id }));
            return;
        }
        let key = format!("agent.mailwake.{id}");
        let (start, count) = ctx.db.kv_get(&key).and_then(|v| v.split_once(':').and_then(|(a, b)| Some((a.parse::<i64>().ok()?, b.parse::<u32>().ok()?)))).unwrap_or((0, 0));
        let (start, count) = if now() - start > 3_600_000 { (now(), 0) } else { (start, count) };
        if count >= 30 {
            return;
        }
        let name = row["name"].as_str().unwrap_or_default().to_owned();
        let mail = match crate::board::take_deliverable(&ctx, &id, &name) {
            Ok(m) if !m.is_empty() => m,
            _ => {
                // Nothing else to hand over: a turn that ended with claimed work gets one nudge.
                if let Some(text) = crate::board::unsubmitted_reminder(&ctx, &id) {
                    if let Err(e) = send(&ctx, &id, &text).await {
                        ctx.log_event("agent_reminder_undelivered", Some(&id), &json!({ "error": e }));
                    }
                }
                return;
            }
        };
        let _ = ctx.db.kv_set(&key, &format!("{start}:{}", count + 1));
        let lines: Vec<String> = mail.iter().map(|m| format!("From {}: {}", m["from_agent"].as_str().unwrap_or("?"), m["body"].as_str().unwrap_or(""))).collect();
        let text = format!("Mail delivered by Philium while you were idle:\n{}\n\nAct on it. Reply with mail_send only when there is something to report or ask, not to acknowledge.", lines.join("\n"));
        if let Err(e) = send(&ctx, &id, &text).await {
            ctx.log_event("agent_mail_undelivered", Some(&id), &json!({ "error": e }));
        }
    });
}

/// Stop the HAL and everything that runs on the agent's behalf. Keeps the
/// worktree, scratch and record so it can resume or be reviewed.
pub fn stop(ctx: &Arc<Ctx>, id: &str, state: &str) {
    if let Some(rt) = runtimes().lk().remove(id) {
        rt.pump.abort();
        rt.hal.stop();
    }
    if let Some(row) = get_row(ctx, id) {
        if let Some(n) = row["name"].as_str() {
            ctx.gateway.revoke_agent(n);
            crate::sandbox::revoke(n);
        }
    }
    crate::mcp::revoke(id);
    crate::access::cleanup_agent(ctx, id);
    crate::native::on_agent_end(ctx, id);
    crate::library::clear_agent_reminder_state(id);
    crate::library::schedule_session_observe(ctx, id);
    crate::terminals::kill_agent(ctx, id);
    crate::board::release_agent(ctx, id);
    set_state(ctx, id, state);
}

/// May the routing watcher move this helper to `model`? Only routed, non-Strict helpers, and only
/// within the workspace's allowed set. Manual switches inside a family stay on the same provider.
pub fn routed_switch_check(ctx: &Ctx, row: &Value, model: &str) -> Result<(), String> {
    let parent = row["parent_id"].as_str().and_then(|p| get_row(ctx, p)).ok_or("Only helpers are routed")?;
    if row["strict"].as_i64() == Some(1) || parent["strict"].as_i64() == Some(1) {
        return Err("Strict agents are never routed".into());
    }
    if row["route_reason"].is_null() {
        return Err("This helper was not routed".into());
    }
    let parent_model = parent["model_ref"].as_str().unwrap_or_default();
    if !crate::routing::helper_model_ok(ctx, row["repo_id"].as_str(), parent_model, model) {
        return Err(format!("{} is not allowed for helpers in this workspace", model.split('/').next().unwrap_or("")));
    }
    Ok(())
}

/// Routing watcher's switch path: move a routed helper to another allowed model. Its gateway
/// token and HAL config are pinned to one provider, so a running helper is restarted on it.
pub async fn routed_switch(ctx: &Arc<Ctx>, id: &str, model: &str, reason: &str) -> Result<(), String> {
    let row = get_row(ctx, id).ok_or("unknown agent")?;
    routed_switch_check(ctx, &row, model)?;
    let (p, m) = providers::resolve(ctx, Some(model))?;
    if !p.trusted {
        return Err("switching to an untrusted provider needs a new Strict agent".into());
    }
    let r = format!("{}/{}", p.id, m);
    // Admission first, then recheck: another start or switch may have moved this helper meanwhile.
    let _admission = ProvisionAdmission::acquire(id)?;
    let row = get_row(ctx, id).ok_or("unknown agent")?;
    routed_switch_check(ctx, &row, &r)?;
    if row["model_ref"].as_str() == Some(r.as_str()) {
        return Err("The helper already runs on this model".into());
    }
    let running = runtime(id).is_some();
    ctx.db.exec("UPDATE agents SET model_ref=?2, route_reason=?3 WHERE id=?1", rusqlite::params![id, r, reason])?;
    if running {
        let (c, id2) = (ctx.clone(), id.to_string());
        tokio::task::spawn_blocking(move || stop(&c, &id2, "provisioning")).await.map_err(|e| e.to_string())?;
        if let Err(e) = provision(ctx, id, false, None).await {
            let _ = ctx.db.exec(
                "UPDATE agents SET model_ref=?2, route_reason=?3 WHERE id=?1",
                rusqlite::params![id, row["model_ref"].as_str(), row["route_reason"].as_str()],
            );
            let _ = ctx.db.kv_set(&format!("agent_error.{id}"), &e);
            set_state(ctx, id, "failed");
            ctx.emit("agents:changed", json!({ "id": id }));
            return Err(e);
        }
    }
    ctx.db.kv_set(&format!("routing.switched.{id}"), &now().to_string())?;
    ctx.log_event("agent_routed_switch", Some(id), &json!({ "from": row["model_ref"], "to": r, "reason": reason }));
    ctx.emit("agents:changed", json!({ "id": id }));
    if running {
        let from = row["model_ref"].as_str().and_then(|m| m.split('/').next()).unwrap_or_default();
        let from = providers::get(ctx, from).map(|p| p.name).unwrap_or_else(|| from.to_string());
        resume_after_switch(ctx, id, &r, &from).await?;
    }
    Ok(())
}

/// A reused HAL session keeps its old model, which the new provider-pinned token refuses.
/// Point the session at the new model, then ask the helper to pick its work back up.
async fn resume_after_switch(ctx: &Arc<Ctx>, id: &str, model: &str, from: &str) -> Result<(), String> {
    let r = rt(id)?;
    r.hal.call(reqwest::Method::PATCH, &format!("/sessions/{}", r.session), Some(json!({ "model": model }))).await?;
    send(ctx, id, &switch_continue_text(from)).await.map(|_| ())
}

fn switch_continue_text(provider: &str) -> String {
    format!("Philium: your model was switched because {provider} hit its limit. Continue where you left off. Do not repeat work that is already recorded.")
}

/// Called on app exit: stop every agent HAL; containers/worktrees are kept.
pub fn shutdown(ctx: &Arc<Ctx>) {
    let ids: Vec<String> = runtimes().lk().keys().cloned().collect();
    for id in ids {
        stop(ctx, &id, "stopped");
    }
}

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    PAUSED.store(ctx.db.kv_get("agents.paused").as_deref() == Some("1"), std::sync::atomic::Ordering::SeqCst);
    // A previous run's agents have no HAL any more (HAL exits when our stdin
    // pipe closes, so a crashed Philium leaves no live HALs behind). Only agents cut off
    // mid-turn are interrupted: an idle agent had finished and must not be resumed.
    for r in ctx.db.query("SELECT id FROM agents WHERE state IN ('provisioning','running','waiting')", [])? {
        if let Some(id) = r["id"].as_str() {
            let _ = ctx.db.kv_set(&format!("agent_error.{id}"), INTERRUPTED);
        }
    }
    ctx.db.exec(
        "UPDATE agents SET state='stopped' WHERE state IN ('provisioning','running','idle','waiting')",
        [],
    )?;
    Ok(())
}

struct LiveSnapshot {
    runtimes: HashMap<String, (PathBuf, u32)>,
    stats: HashMap<String, Value>,
    clashes: Vec<Value>,
    errors: HashMap<String, String>,
    retries: HashMap<String, Value>,
    memory_counts: HashMap<String, i64>,
    working_note_scopes: HashSet<String>,
    plans: HashMap<String, Value>,
    helpers: HashMap<String, Vec<Value>>,
}

impl LiveSnapshot {
    fn capture(ctx: &Ctx) -> Self {
        let runtimes = runtimes()
            .lk()
            .iter()
            .map(|(k, rt)| (k.clone(), (rt.cwd.clone(), rt.hal.pid)))
            .collect();
        let stats = ctx.gateway.agent_stats();
        let clashes = crate::codeindex::cached_clashes();
        let mut errors = HashMap::new();
        let mut retries = HashMap::new();
        let mut plans = HashMap::new();
        if let Ok(kv_rows) = ctx.db.query(
            "SELECT k, v FROM kv WHERE k LIKE 'agent_error.%' OR k LIKE 'agent.retry.%' OR k LIKE 'agent_workplan.%'",
            [],
        ) {
            for r in kv_rows {
                let Some(k) = r["k"].as_str() else { continue };
                let Some(v) = r["v"].as_str().filter(|s| !s.is_empty()) else { continue };
                if let Some(id) = k.strip_prefix("agent_error.") {
                    errors.insert(id.to_string(), v.to_string());
                } else if let Some(id) = k.strip_prefix("agent.retry.") {
                    if let Ok(parsed) = serde_json::from_str::<Value>(v) {
                        retries.insert(id.to_string(), parsed);
                    }
                } else if let Some(id) = k.strip_prefix("agent_workplan.") {
                    if let Ok(parsed) = serde_json::from_str::<Value>(v) {
                        plans.insert(id.to_string(), plan_summary(&parsed));
                    }
                }
            }
        }
        let mut memory_counts = HashMap::new();
        if let Ok(mem_rows) = ctx.db.query(
            "SELECT scope, COUNT(*) AS n FROM memories WHERE status='active' AND active=1 GROUP BY scope",
            [],
        ) {
            for r in mem_rows {
                if let (Some(scope), Some(n)) = (r["scope"].as_str(), r["n"].as_i64()) {
                    memory_counts.insert(scope.to_string(), n);
                }
            }
        }
        let mut working_note_scopes = HashSet::new();
        if let Ok(note_rows) = ctx.db.query(
            "SELECT scope FROM working_notes WHERE trim(requirements)!='' OR trim(decisions)!='' OR trim(failed_attempts)!='' OR trim(next_steps)!=''",
            [],
        ) {
            for r in note_rows {
                if let Some(scope) = r["scope"].as_str() {
                    working_note_scopes.insert(scope.to_string());
                }
            }
        }
        let mut helpers: HashMap<String, Vec<Value>> = HashMap::new();
        for h in ctx.db.query("SELECT id,name,state,parent_id FROM agents WHERE parent_id IS NOT NULL AND parent_id!='' ORDER BY created_at", []).unwrap_or_default() {
            if let Some(p) = h["parent_id"].as_str() {
                helpers.entry(p.to_string()).or_default().push(h);
            }
        }
        Self { runtimes, stats, clashes, errors, retries, memory_counts, working_note_scopes, plans, helpers }
    }
}

fn with_live_snapshot(snap: &LiveSnapshot, mut row: Value) -> Value {
    let id = row["id"].as_str().unwrap_or_default().to_string();
    let name = row["name"].as_str().unwrap_or_default().to_string();
    let rt_info = snap.runtimes.get(&id);
    let is_strict = row["strict"].as_i64() == Some(1);
    row["live"] = json!(rt_info.is_some());
    row["strict"] = json!(is_strict);
    if let Some(e) = snap.errors.get(&id) {
        row["error"] = json!(e);
    }
    if let Some(r) = snap.retries.get(&id) {
        row["rate_limited"] = r.clone();
    }
    if let Some((cwd, pid)) = rt_info {
        row["cwd"] = json!(cwd);
        row["pid"] = json!(pid);
    }
    let kv = snap.stats.get(&name).cloned().unwrap_or_else(|| {
        json!({
            "requests": 0,
            "pending_requests": 0,
            "input_tokens": Value::Null,
            "output_tokens": Value::Null,
            "cache_requests": 0,
            "cache_input_tokens": 0,
            "cached_tokens": Value::Null,
            "cache_hit_pct": Value::Null,
            "last_input_tokens": Value::Null,
            "last_cached_tokens": Value::Null,
            "last_cache_hit_pct": Value::Null,
            "guard_alerts": 0,
            "guard_blocked": 0,
            "rate_limits": 0,
            "errors": 0,
            "avg_ttft_ms": Value::Null,
        })
    });
    let clashes: Vec<Value> = snap
        .clashes
        .iter()
        .filter(|c| c["a"].as_str() == Some(&name) || c["b"].as_str() == Some(&name))
        .cloned()
        .collect();
    let mut warnings: Vec<Value> = vec![];
    if row["state"].as_str() == Some("failed") || row.get("error").and_then(Value::as_str).is_some() {
        let msg = row["error"].as_str().unwrap_or("Agent failed");
        warnings.push(json!({ "kind": "failed", "severity": "high", "text": msg }));
    }
    for c in &clashes {
        let sev = c["severity"].as_str().unwrap_or("");
        if sev != "same_symbol" {
            continue;
        }
        let peer = if c["a"].as_str() == Some(&name) {
            c["b"].as_str().unwrap_or("peer")
        } else {
            c["a"].as_str().unwrap_or("peer")
        };
        let detail = c["detail"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).take(2).collect::<Vec<_>>().join("; "))
            .unwrap_or_default();
        warnings.push(json!({
            "kind": "clash",
            "severity": "med",
            "text": format!("Same symbol overlap with {peer}: {detail}"),
        }));
    }
    let reqs = kv["cache_requests"].as_u64().unwrap_or(0);
    let inp = kv["cache_input_tokens"].as_u64().unwrap_or(0);
    if let Some(hit) = kv["cache_hit_pct"].as_u64() {
        if reqs >= 4 && inp >= 20_000 && hit < 15 {
            warnings.push(json!({
                "kind": "kv_cache",
                "severity": "med",
                "text": format!("Cold KV cache ({hit}% hit across {}k input tokens)", inp / 1000),
            }));
        }
    }
    let guard_alerts = kv["guard_alerts"].as_u64().unwrap_or(0);
    // A redaction means the guard did its job: the secret was masked and the
    // request went out. Only a block stops the agent, so only that is loud.
    let guard_blocked = kv["guard_blocked"].as_u64().unwrap_or(0);
    if guard_blocked > 0 {
        warnings.push(json!({
            "kind": "guard",
            "severity": "high",
            "text": format!("Secret guard blocked {guard_blocked} request{}", if guard_blocked == 1 { "" } else { "s" }),
        }));
    } else if guard_alerts > 0 {
        warnings.push(json!({
            "kind": "guard",
            "severity": "info",
            "text": format!("Secret guard masked secrets in {guard_alerts} request{}", if guard_alerts == 1 { "" } else { "s" }),
        }));
    }
    let rl = kv["rate_limits"].as_u64().unwrap_or(0);
    if rl > 0 {
        warnings.push(json!({
            "kind": "rate_limit",
            "severity": "med",
            "text": format!("Provider rate-limited 429 ({rl}x)"),
        }));
    }
    let (memory_count, has_working_note) = if is_strict {
        (0i64, false)
    } else {
        let global = snap.memory_counts.get("global").copied().unwrap_or(0);
        if let Some(rid) = row["repo_id"].as_str().filter(|s| !s.is_empty()) {
            let scope = format!("repo:{rid}");
            let repo_n = snap.memory_counts.get(&scope).copied().unwrap_or(0);
            (repo_n + global, snap.working_note_scopes.contains(&scope))
        } else {
            (global, snap.working_note_scopes.contains("global"))
        }
    };
    row["progress"] = progress_json(&id);
    row["plan"] = snap.plans.get(&id).cloned().unwrap_or(Value::Null);
    row["helpers_plan"] = snap.helpers.get(&id).map(|hs| rollup_rows(hs, &snap.plans)).unwrap_or(Value::Null);
    row["memory_count"] = json!(memory_count);
    row["has_working_note"] = json!(has_working_note);
    row["kv"] = kv;
    row["clashes"] = json!(clashes);
    row["warnings"] = json!(warnings);
    row
}

fn with_live(ctx: &Ctx, row: Value) -> Value {
    let snap = LiveSnapshot::capture(ctx);
    with_live_snapshot(&snap, row)
}

/// Same live projection as `agents.list` (state, error, warnings incl. clashes) for any rows,
/// so summaries elsewhere (workspace overview) cannot disagree with the Agents screen.
pub fn enrich_rows(ctx: &Ctx, rows: Vec<Value>) -> Vec<Value> {
    let snap = LiveSnapshot::capture(ctx);
    rows.into_iter().map(|r| with_live_snapshot(&snap, r)).collect()
}

pub fn list(ctx: &Ctx) -> Result<Value, String> {
    let rows = ctx.db.query(
        "SELECT a.*, t.title AS task_title, r.name AS repo_name, w.path AS worktree, w.branch AS branch
         FROM agents a LEFT JOIN tasks t ON t.id=a.task_id LEFT JOIN repos r ON r.id=a.repo_id
         LEFT JOIN worktrees w ON w.agent_id=a.id AND w.state='active'
         ORDER BY a.created_at",
        [],
    )?;
    let snap = LiveSnapshot::capture(ctx);
    let mut by_id: HashMap<String, (String, Option<String>)> = HashMap::new();
    let mut children_count: HashMap<String, usize> = HashMap::new();
    for r in &rows {
        if let Some(id) = r["id"].as_str() {
            let name = r["name"].as_str().unwrap_or_default().to_string();
            let pid = r["parent_id"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
            if let Some(p) = &pid {
                *children_count.entry(p.clone()).or_default() += 1;
            }
            by_id.insert(id.to_string(), (name, pid));
        }
    }
    let root_of = |start_id: &str| -> (String, String) {
        let mut cur = start_id.to_string();
        for _ in 0..8 {
            if let Some((_, Some(p))) = by_id.get(&cur) {
                if by_id.contains_key(p) {
                    cur = p.clone();
                    continue;
                }
            }
            break;
        }
        let cname = by_id.get(&cur).map(|(n, _)| n.clone()).unwrap_or_default();
        (cur, cname)
    };
    let enriched: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let mut v = with_live_snapshot(&snap, r);
            let id = v["id"].as_str().unwrap_or_default().to_string();
            let pid = v["parent_id"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
            v["parent_name"] = json!(pid.as_ref().and_then(|p| by_id.get(p)).map(|(n, _)| n.clone()));
            let (cid, cname) = root_of(&id);
            v["cluster_id"] = json!(cid);
            v["cluster_name"] = json!(cname);
            v["children_count"] = json!(children_count.get(&id).copied().unwrap_or(0));
            v
        })
        .collect();
    Ok(Value::Array(enriched))
}

async fn hal_get(id: &str, path: &str) -> Result<Value, String> {
    let r = rt(id)?;
    r.hal.call(reqwest::Method::GET, &format!("/sessions/{}{path}", r.session), None).await
}

fn local_kind_limit(ctx: &Ctx) -> u32 {
    ctx.setting("kind.local_limit", "1").parse::<u32>().unwrap_or(1).min(8)
}

fn check_kind_inventory(stdout: &str, limit: u32) -> Result<(), String> {
    let count = stdout.lines().filter(|s| !s.trim().is_empty()).count();
    if count >= limit as usize { return Err(format!("This kind runtime already has {count} cluster(s) (local limit {limit}). No cluster was started.")); }
    Ok(())
}

fn reserve_local_kind(ctx: &Ctx, aid: &str, name: &str, meta: Value) -> Result<String, String> {
    let rid = new_id();
    let limit = local_kind_limit(ctx);
    let inserted = ctx.db.exec(
        "INSERT INTO resources(id,agent_id,kind,handle,meta,created_at,repo_id)
         SELECT ?1,?2,'kind_cluster',?3,?4,?5,(SELECT repo_id FROM agents WHERE id=?2)
         WHERE (SELECT count(*) FROM resources WHERE kind='kind_cluster' AND state!='released') < ?6
           AND NOT EXISTS (SELECT 1 FROM resources WHERE kind='kind_cluster' AND state!='released' AND (agent_id=?2 OR handle=?3))",
        rusqlite::params![rid, aid, name, meta.to_string(), now(), limit],
    )?;
    if inserted != 1 { return Err(format!("Local kind capacity unavailable (limit {limit}, one per agent). Reuse an existing cluster or remove it first.")); }
    ctx.log_event("reaper:register", Some(aid), &json!({"id": rid, "kind":"kind_cluster", "handle":name}));
    ctx.emit("reaper:changed", json!({"id":rid}));
    Ok(rid)
}

/// HAL request for a checkpoint rpc (A1). Paths are optional workspace-relative filters.
pub(crate) fn checkpoint_request(session: &str, method: &str, args: &Value) -> Result<(reqwest::Method, String, Option<Value>), String> {
    if method == "checkpoints" {
        return Ok((reqwest::Method::GET, format!("/sessions/{session}/checkpoints"), None));
    }
    let turn = args["turn"].as_str().filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).ok_or("missing or invalid `turn`")?;
    let action = if method == "checkpoint_preview" { "preview" } else { "restore" };
    let paths: Vec<&str> = args["paths"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    if paths.iter().any(|p| p.starts_with('/') || p.split('/').any(|c| c == "..")) {
        return Err("Paths must stay inside the workspace".into());
    }
    let body = if paths.is_empty() { json!({}) } else { json!({ "paths": paths }) };
    Ok((reqwest::Method::POST, format!("/sessions/{session}/checkpoints/{turn}/{action}"), Some(body)))
}

/// HAL compact body (A7): `{focus}` only when the person gave one.
pub(crate) fn compact_body(focus: Option<&str>) -> Value {
    match focus.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => json!({ "focus": f }),
        None => json!({}),
    }
}

pub(crate) fn hal_unsupported(err: &str) -> bool {
    err.starts_with("HAL 404") || err.starts_with("HAL 405")
}

/// The `id` arg resolved to a canonical agent id (accepts id or name).
fn agent_id(ctx: &Arc<Ctx>, args: &Value) -> Result<String, String> {
    let raw = ctx::arg_str(args, "id")?;
    get_row(ctx, &raw)
        .and_then(|r| r["id"].as_str().map(str::to_string))
        .ok_or_else(|| format!("no agent {raw}"))
}

async fn kind_create_rpc(ctx: &Arc<Ctx>, args: &Value) -> Result<Value, String> {
    let aid = agent_id(ctx, args)?;
    let row = get_row(ctx, &aid).ok_or("gone")?;
    let aname = row["name"].as_str().ok_or("missing agent name")?.to_string();
    let port_base = row["port_base"].as_i64().unwrap_or(42000);
    let raw_suffix = ctx::arg_opt_str(&args, "suffix").unwrap_or_else(|| "test".into());
    let suffix: String = raw_suffix
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .take(16)
        .collect();
    let suffix = if suffix.is_empty() { "test".to_string() } else { suffix };
    let cluster_name = format!("philium-{aname}-{suffix}");
    let kubeconfig = ctx.agent_dir(&aname).join("kubeconfig");
    let _op = ctx.kind_operation.try_lock().map_err(|_| "Another kind operation is in progress. Try again when it finishes.")?;
    let inventory = tokio::task::spawn_blocking(|| std::process::Command::new("kind").args(["get", "clusters"]).output())
        .await.map_err(|e| e.to_string())?.map_err(|e| format!("Cannot inspect local kind capacity: {e}"))?;
    if !inventory.status.success() { return Err(format!("Cannot inspect local kind capacity: {}", String::from_utf8_lossy(&inventory.stderr).trim())); }
    check_kind_inventory(&String::from_utf8_lossy(&inventory.stdout), local_kind_limit(ctx))?;
    std::fs::create_dir_all(ctx.agent_dir(&aname)).map_err(|e| e.to_string())?;
    let rid = reserve_local_kind(
        ctx,
        &aid,
        &cluster_name,
        json!({
            "agent_name": aname,
            "kubeconfig": kubeconfig.to_string_lossy(),
            "http_port": port_base + 10,
            "https_port": port_base + 11,
        }),
    )?;
    let cfg_path = ctx.agent_dir(&aname).join(format!("kind-{suffix}.yaml"));
    let kind_cfg = format!(
        "kind: Cluster\napiVersion: kind.x-k8s.io/v1alpha4\nnodes:\n- role: control-plane\n  extraPortMappings:\n  - containerPort: 30080\n    hostPort: {}\n    protocol: TCP\n  - containerPort: 30443\n    hostPort: {}\n    protocol: TCP\n",
        port_base + 10,
        port_base + 11
    );
    if let Err(e) = std::fs::write(&cfg_path, kind_cfg) {
        crate::reaper::release(ctx, &rid);
        return Err(format!("Could not prepare local kind config: {e}"));
    }
    let cname = cluster_name.clone();
    let kc = kubeconfig.clone();
    let cp = cfg_path.clone();
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("kind")
            .args([
                "create",
                "cluster",
                "--name",
                &cname,
                "--config",
                &cp.to_string_lossy(),
                "--kubeconfig",
                &kc.to_string_lossy(),
                "--wait",
                "60s",
            ])
            .output()
    })
    .await
    .map_err(|e| e.to_string())?;
    match out {
        Ok(o) if o.status.success() => {
            ctx.emit("agents:changed", json!({ "id": aid }));
            Ok(json!({
                "resource_id": rid,
                "cluster": cluster_name,
                "kubeconfig": kubeconfig.to_string_lossy(),
                "http_port": port_base + 10,
                "https_port": port_base + 11,
            }))
        }
        Ok(o) => {
            crate::reaper::release(ctx, &rid);
            Err(format!("kind create failed: {}", String::from_utf8_lossy(&o.stderr).trim()))
        }
        Err(e) => {
            crate::reaper::release(ctx, &rid);
            Err(format!("kind binary not available or failed to start: {e}"))
        }
    }
}

async fn remove_many_rpc(ctx: &Arc<Ctx>, args: &Value) -> Result<Value, String> {
    let force = args["force"].as_bool().unwrap_or(false);
    let rows = ctx.db.query("SELECT id,name,state,parent_id FROM agents", [])?;
    let busy = |st: &str| matches!(st, "running" | "provisioning" | "tearing_down" | "waiting");
    let mut picked: Vec<String> = match args["scope"].as_str() {
        Some("finished") => rows.iter().filter(|r| matches!(r["state"].as_str(), Some("stopped" | "failed"))).filter_map(|r| r["id"].as_str().map(str::to_string)).collect(),
        // Every agent, working or not (narrowed by `ids` to one workspace). An Improve
        // Philium run in progress is still kept below.
        Some("all") => rows.iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect(),
        Some("tree") => {
            let root = ctx::arg_str(&args, "root")?;
            let mut tree = vec![root.clone()];
            let mut i = 0;
            while i < tree.len() {
                let parent = tree[i].clone();
                tree.extend(rows.iter().filter(|r| r["parent_id"].as_str() == Some(parent.as_str())).filter_map(|r| r["id"].as_str().map(str::to_string)));
                i += 1;
            }
            tree.retain(|id| rows.iter().any(|r| r["id"].as_str() == Some(id.as_str()) && !busy(r["state"].as_str().unwrap_or(""))));
            tree
        }
        // What a person picked in the list, with each one's helpers: a lead goes
        // with the agents it started. Picked agents go even if they are working.
        Some("selected") => {
            let mut picked: Vec<String> = args["ids"].as_array().ok_or("ids lists the agents to remove")?.iter().filter_map(Value::as_str).filter(|id| rows.iter().any(|r| r["id"].as_str() == Some(*id))).map(str::to_string).collect();
            let mut i = 0;
            while i < picked.len() {
                let parent = picked[i].clone();
                for r in rows.iter().filter(|r| r["parent_id"].as_str() == Some(parent.as_str())) {
                    if let Some(id) = r["id"].as_str().filter(|id| !picked.iter().any(|p| p == id)) {
                        picked.push(id.to_string());
                    }
                }
                i += 1;
            }
            picked
        }
        _ => return Err("scope is finished, all, tree or selected".into()),
    };
    // An Improve Philium run still in progress is not swept up by a bulk clean-up: its
    // worktree is the user's pending change. Discard it from Improve, or pick it explicitly.
    if args["scope"] != "selected" {
        picked.retain(|id| ctx.db.query("SELECT id FROM selfdev WHERE agent_id=?1 AND state IN ('building','preview')", [id.as_str()]).map(|r| r.is_empty()).unwrap_or(true));
    }
    if let (Some(only), false) = (args["ids"].as_array(), args["scope"] == "selected") {
        let only: Vec<&str> = only.iter().filter_map(Value::as_str).collect();
        picked.retain(|id| only.contains(&id.as_str()));
    }
    let name = |id: &str| rows.iter().find(|r| r["id"].as_str() == Some(id)).and_then(|r| r["name"].as_str()).unwrap_or(id).to_string();
    let (mut removed, mut unsaved, mut kept, mut left) = (vec![], vec![], vec![], vec![]);
    // Leaves first: an agent goes once none of its helpers remain.
    loop {
        let remaining: Vec<String> = picked.iter().filter(|id| !removed.contains(*id) && !unsaved.iter().any(|u: &Value| u["id"].as_str() == Some(id.as_str())) && !kept.contains(*id)).cloned().collect();
        let ready: Vec<String> = remaining.iter().filter(|id| ctx.db.query("SELECT id FROM agents WHERE parent_id=?1 LIMIT 1", [id.as_str()]).map(|r| r.is_empty()).unwrap_or(false)).cloned().collect();
        if ready.is_empty() {
            kept.extend(remaining);
            break;
        }
        for id in ready {
            match remove_one(ctx, &id, force).await {
                Ok(r) if r["needs_confirmation"].as_bool() == Some(true) => unsaved.push(json!({ "id": id, "name": name(&id), "reason": r["reason"] })),
                Ok(r) => {
                    for l in r["left"].as_array().into_iter().flatten() {
                        left.push(json!({ "agent": name(&id), "handle": l["handle"], "note": l["note"] }));
                    }
                    removed.push(id)
                }
                Err(_) => kept.push(id),
            }
        }
    }
    Ok(json!({
        "removed": removed.iter().map(|i| name(i)).collect::<Vec<_>>(),
        "unsaved": unsaved,
        "kept": kept.iter().map(|i| name(i)).collect::<Vec<_>>(),
        "left": left,
    }))
}

async fn kind_delete_rpc(ctx: &Arc<Ctx>, args: &Value) -> Result<Value, String> {
    let aid = agent_id(ctx, args)?;
    let owner = get_row(ctx, &aid).ok_or("gone")?;
    let aname = owner["name"].as_str().ok_or("missing owner")?;
    let cluster = ctx::arg_str(&args, "cluster")?;
    if !cluster.starts_with(&format!("philium-{aname}-")) {
        return Err("Cluster does not belong to this agent".into());
    }
    let _op = ctx.kind_operation.try_lock().map_err(|_| "Another kind operation is in progress. Try again when it finishes.")?;
    let rows = ctx.db.query(
        "SELECT id, agent_id FROM resources WHERE kind='kind_cluster' AND handle=?1 AND state!='released'",
        [&cluster],
    )?;
    if rows.len() != 1 || rows[0]["agent_id"].as_str() != Some(aid.as_str()) {
        return Err("No uniquely owned active cluster for this agent".into());
    }
    let kc = ctx.agent_dir(aname).join("kubeconfig");
    let cname = cluster.clone();
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("kind")
            .env("KUBECONFIG", kc)
            .args(["delete", "cluster", "--name", &cname])
            .output()
    })
    .await
    .map_err(|e| e.to_string())?;
    let o = out.map_err(|e| format!("Could not run kind: {e}"))?;
    if !o.status.success() {
        return Err(format!("kind delete failed: {}", String::from_utf8_lossy(&o.stderr).trim()));
    }
    for r in rows {
        if let Some(rid) = r["id"].as_str() {
            crate::reaper::release(ctx, rid);
        }
        if let Some(aid) = r["agent_id"].as_str() {
            ctx.emit("agents:changed", json!({ "id": aid }));
        }
    }
    Ok(json!({ "deleted": cluster }))
}

pub async fn call(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    if crate::pilot::active() && matches!(method,"kind_create" | "kind_delete") {
        return Err("Host cluster changes are disabled in the side-by-side pilot".into());
    }
    let id = || agent_id(ctx, &args);
    match method {
        "list" => list(ctx),
        "paused" => Ok(json!({ "paused": paused() })),
        "pause_all" => {
            let c = ctx.clone();
            tokio::task::spawn_blocking(move || set_paused(&c, true)).await.map_err(|e| e.to_string())?
        }
        "resume_all" => set_paused(ctx, false),
        "names" => Ok(json!(free_names(ctx, 8))),
        "get" => {
            let id = id()?;
            let mut row = with_live(ctx, get_row(ctx, &id).ok_or_else(|| crate::ctx::not_found("Agent not found"))?);
            // The view must remain available while HAL or a tool is busy.
            // Live session reads belong to their dedicated endpoints, not metadata.
            row["resources"] = json!(ctx.db.query(
                "SELECT * FROM resources WHERE agent_id=?1 AND state!='released' ORDER BY created_at",
                [&id]
            )?);
            row["next_model_ref"] = json!(ctx.db.kv_get(&next_model_key(&id)).filter(|m| !m.is_empty()));
            row["children"] = json!(ctx.db.query("SELECT id,name,state,role FROM agents WHERE parent_id=?1", [&id])?);
            if let Some(parent) = row["parent_id"].as_str().and_then(|p| get_row(ctx, p)) {
                row["parent_name"] = parent["name"].clone();
            }
            Ok(row)
        }
        "spawn" => spawn(
            ctx,
            SpawnReq {
                name: ctx::arg_opt_str(&args, "name"),
                role: ctx::arg_opt_str(&args, "role"),
                model: ctx::arg_opt_str(&args, "model"),
                repo_id: ctx::arg_opt_str(&args, "repo_id").filter(|s| !s.is_empty()),
                task_id: ctx::arg_opt_str(&args, "task_id").filter(|s| !s.is_empty()),
                brief: ctx::arg_opt_str(&args, "brief"),
                parent_id: ctx::arg_opt_str(&args, "parent_id"),
                strict: args["strict"].as_bool().unwrap_or(false),
                base: ctx::arg_opt_str(&args, "base").filter(|s| !s.is_empty()),
                route_reason: None,
            },
        ),
        "send" => send_with_images(ctx, &id()?, &ctx::arg_str(&args, "text")?, args.get("images").cloned().unwrap_or(json!([]))).await,
        // Typed while the agent works: kept, survives a quit, delivered when the turn ends.
        "queue_add" => {
            let id = id()?;
            let text = ctx::arg_str(&args, "text").unwrap_or_default();
            let images = args.get("images").cloned().filter(Value::is_array).unwrap_or(json!([]));
            if text.trim().is_empty() && images.as_array().map_or(true, Vec::is_empty) {
                return Err("Nothing to queue".into());
            }
            if text.len() > 100_000 {
                return Err("The message is too long to queue".into());
            }
            ctx.db.exec("INSERT INTO agent_queue(agent_id,text,images,created_at) VALUES(?1,?2,?3,?4)", rusqlite::params![id, text, images.to_string(), now()])?;
            ctx.emit("agents:queue", json!({ "id": id }));
            // The turn may have ended while this was typed.
            deliver_mail(ctx, &id);
            queue_list(ctx, &id)
        }
        "queue_list" => queue_list(ctx, &id()?),
        "steer" => {
            let id = id()?;
            let text = ctx::arg_str(&args, "text").unwrap_or_default();
            let key = ctx::arg_str(&args, "key").unwrap_or_else(|_| crate::db::new_id());
            steer(ctx, &id, &text, &key).await
        }
        // Edit takes a queued message back into the box; remove drops it.
        "queue_take" | "queue_remove" => {
            let id = id()?;
            let item = args["item"].as_i64().ok_or("missing `item`")?;
            let row = ctx.db.query("SELECT text FROM agent_queue WHERE id=?1 AND agent_id=?2", rusqlite::params![item, id])?.pop().ok_or("Already sent")?;
            ctx.db.exec("DELETE FROM agent_queue WHERE id=?1", [item])?;
            ctx.emit("agents:queue", json!({ "id": id }));
            Ok(if method == "queue_take" { json!({ "text": row["text"] }) } else { Value::Null })
        }
        "compact" => {
            let r = rt(&id()?)?;
            r.hal.call(reqwest::Method::POST, &format!("/sessions/{}/compact", r.session), Some(compact_body(args["focus"].as_str()))).await
        }
        "plan_get" => Ok(plan_state(ctx, &id()?)),
        "plan_mode" => {
            let id = id()?;
            let r = rt(&id)?;
            let sess = r.hal.call(reqwest::Method::GET, &format!("/sessions/{}", r.session), None).await?;
            if sess["plan_mode_supported"].as_bool() != Some(true) {
                return Err("Plan mode is not available in this HAL version.".into());
            }
            set_plan(ctx, &id, true, None)
        }
        "plan_approve" => set_plan(ctx, &id()?, false, args["revision"].as_i64()),
        "cancel" => {
            let r = rt(&id()?)?;
            r.hal.call(reqwest::Method::POST, &format!("/sessions/{}/cancel", r.session), None).await
        }
        "stop" => {
            let (c, id) = (ctx.clone(), id()?);
            tokio::task::spawn_blocking(move || stop(&c, &id, "stopped"))
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "resume" => {
            let id = id()?;
            let admission = ProvisionAdmission::acquire(&id)?;
            if let Some(r) = runtime(&id) {
                if r.hal.alive() {
                    return Ok(Value::Null);
                }
                // Dead HAL the watcher has not reaped yet: drop it and restart.
                let (c, id2) = (ctx.clone(), id.clone());
                tokio::task::spawn_blocking(move || stop(&c, &id2, "stopped"))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            if get_row(ctx, &id).is_none() {
                return Err("unknown agent".into());
            }
            set_state(ctx, &id, "provisioning");
            let c = ctx.clone();
            tokio::spawn(async move {
                let _admission = admission;
                if let Err(e) = provision(&c, &id, false, None).await {
                    let _ = c.db.kv_set(&format!("agent_error.{id}"), &e);
                    set_state(&c, &id, "failed");
                }
            });
            Ok(Value::Null)
        }
        "remove" => remove_one(ctx, &id()?, args["force"].as_bool().unwrap_or(false)).await,
        // Every agent that was working when Philium quit or lost its connection: restart it and
        // tell it to continue. Started a few at a time so a fleet does not restart all at once.
        "resume_interrupted" => resume_interrupted(ctx).await,
        // Several at once, helpers before their lead. `scope: "finished"` is every stopped or
        // failed agent; `scope: "tree"` is `root` and its helpers, unless one is still working or
        // waiting for the person. Agents with unsaved files are listed, not deleted, unless `force`.
        "remove_many" => remove_many_rpc(ctx, &args).await,
        "events" => {
            let after = args["after"].as_i64().unwrap_or(0).max(0);
            let limit = args["limit"].as_i64().unwrap_or(2000).clamp(1, 10000);
            let raw = ctx::arg_str(&args, "id")?;
            let c = ctx.clone();
            let page = args["page"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                if page { history::page(&c, &raw, after, limit) }
                else { history::events(&c, &raw, after, limit) }
            })
                .await.map_err(|e| format!("saved agent history task failed: {e}"))?
        }
        "search_history" => {
            let q = args["query"].as_str().unwrap_or("").to_string();
            let limit = args["limit"].as_u64().unwrap_or(50) as usize;
            let c = ctx.clone();
            tokio::task::spawn_blocking(move || history::search(&c, &q, limit))
                .await.map_err(|e| format!("history search task failed: {e}"))?
        }
        "fork_context" => {
            let raw = ctx::arg_str(&args, "id")?;
            let seq = args["seq"].as_i64().unwrap_or(0);
            let c = ctx.clone();
            tokio::task::spawn_blocking(move || history::prefix(&c, &raw, seq, 60_000))
                .await.map_err(|e| format!("fork task failed: {e}"))?
                .map(|t| json!({"transcript": t}))
        }
        "messages" => hal_get(&id()?, "/messages").await,
        "permissions" => hal_get(&id()?, "/permissions").await,
        "pending_permissions" => {
            use futures_util::StreamExt;
            let ids: Vec<_> = runtimes().lk().keys().cloned().collect();
            // Local calls with a short timeout: ask every agent at once so one slow agent
            // never delays the rest by a round.
            let width = ids.len().max(1);
            let results: serde_json::Map<String, Value> = futures_util::stream::iter(ids)
                .map(|id| async move {
                    let requests = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        hal_get(&id, "/permissions"),
                    ).await.ok()?.ok()?;
                    requests.is_array().then_some((id, requests))
                })
                .buffer_unordered(width)
                .filter_map(std::future::ready)
                .collect()
                .await;
            Ok(Value::Object(results))
        }
        "permission" => {
            let r = rt(&id()?)?;
            let rid = ctx::arg_str(&args, "request_id")?;
            if !rid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                return Err("bad request id".into());
            }
            let (path, body) = match ctx::arg_str(&args, "decision")?.as_str() {
                "approve" => (
                    "approve",
                    Some(json!({ "scope": ctx::arg_opt_str(&args, "scope").unwrap_or_else(|| "once".into()) })),
                ),
                "deny" => ("deny", None),
                _ => return Err("decision must be approve or deny".into()),
            };
            r.hal
                .call(reqwest::Method::POST, &format!("/sessions/{}/permissions/{rid}/{path}", r.session), body)
                .await
        }
        "set_effort" => {
            let id = id()?;
            let raw_effort = ctx::arg_str(&args, "effort")?;
            let row = get_row(ctx, &id).ok_or_else(|| crate::ctx::not_found("Agent not found"))?;
            let effort = providers::validate_effort_for_ref(ctx, row["model_ref"].as_str(), &raw_effort)?;
            ctx.gateway.set_effort(row["name"].as_str(), Some(&effort));
            if let Some(rt) = runtime(&id) {
                let _ = rt.hal.call(reqwest::Method::PATCH, &format!("/sessions/{}", rt.session), Some(json!({ "effort": effort }))).await;
            }
            ctx.db.kv_set(&format!("agent.effort.{id}"), &effort)?;
            ctx.emit("agents:changed", json!({ "id": id, "effort": effort }));
            Ok(json!(effort))
        }
        // The agent's main shell (opened on demand while it runs). Null when stopped.
        "shell" => Ok(json!(crate::agentshell::current(ctx, &id()?, crate::agentshell::MAIN, args["open"].as_bool() == Some(true)).await)),
        "get_effort" => Ok(json!(ctx.db.kv_get(&format!("agent.effort.{}", id()?)).unwrap_or_else(|| "default".into()))),
        "kind_list" => {
            let agent_filter = if args.get("id").is_some() { Some(id()?) } else { None };
            let rows = ctx.db.query(
                "SELECT r.*, a.name AS agent_name, a.port_base AS port_base
                 FROM resources r LEFT JOIN agents a ON a.id=r.agent_id
                 WHERE r.kind='kind_cluster' AND r.state!='released'
                   AND (?1 IS NULL OR r.agent_id=?1)
                 ORDER BY r.created_at DESC",
                rusqlite::params![agent_filter],
            )?;
            Ok(json!(rows))
        }
        "kind_create" => kind_create_rpc(ctx, &args).await,
        "kind_delete" => kind_delete_rpc(ctx, &args).await,
        "set_model" => {
            let id = id()?;
            let model = ctx::arg_str(&args, "model")?;
            let runtime = runtime(&id);
            let _turn = match &runtime {
                Some(rt) => Some(rt.turns.lock().await),
                None => None,
            };
            let row = get_row(ctx, &id).ok_or_else(|| crate::ctx::not_found("Agent not found"))?;
            let r = validate_manual_model(ctx, &id, &row, &model)?;
            if row["model_ref"].as_str() == Some(&r) {
                ctx.db.kv_set(&next_model_key(&id), "")?;
            } else if runtime.is_some() || row["state"] == "provisioning" {
                // Never patch while HAL may be processing a turn. Apply immediately before
                // the next message, including queued messages and coordinator mail.
                ctx.db.kv_set(&next_model_key(&id), &r)?;
            } else {
                apply_manual_model(ctx, &id, &row, &r).await?;
            }
            ctx.emit("agents:changed", json!({ "id": id }));
            Ok(json!(r))
        }
        // A1: turn checkpoints live in HAL. Older HAL answers 404, shown as unavailable.
        "checkpoints" | "checkpoint_preview" | "checkpoint_restore" => {
            let r = rt(&id()?)?;
            let (m, path, body) = checkpoint_request(&r.session, method, &args)?;
            match r.hal.call(m, &path, body).await {
                Err(e) if hal_unsupported(&e) => Ok(json!({ "available": false, "reason": "Checkpoints are not available in this HAL version yet." })),
                other => other,
            }
        }
        "diff" => {
            let id = id()?;
            let wt = ctx.db.query("SELECT id FROM worktrees WHERE agent_id=?1 AND state='active' LIMIT 1", [&id])?;
            match wt.first().and_then(|w| w["id"].as_str()) {
                Some(w) => crate::workspace::call(ctx, "diff", json!({ "worktree_id": w })).await,
                None => Ok(json!({ "stat": "", "patch": "" })),
            }
        }
        _ => Err(format!("unknown agents.{method}")),
    }
}

/// Remove one agent: stop it, tear down its folders, forget it. Unsaved work asks first.
async fn remove_one(ctx: &Arc<Ctx>, id: &str, force: bool) -> Result<Value, String> {
    let id = id.to_string();
    if !ctx.db.query("SELECT id FROM agents WHERE parent_id=?1 LIMIT 1", [&id])?.is_empty() {
        return Err("Remove this agent's helpers first".into());
    }
    let (c, i) = (ctx.clone(), id.clone());
    let report = match tokio::task::spawn_blocking(move || {
        stop(&c, &i, "tearing_down");
        crate::reaper::teardown_agent(&c, &i, force)
    })
    .await
    {
        Ok(Ok(report)) => report,
        // A refused or failed teardown must not leave the agent looking half removed.
        Ok(Err(e)) => { set_state(ctx, &id, "stopped"); return Err(e); }
        Err(e) => { set_state(ctx, &id, "stopped"); return Err(e.to_string()); }
    };
    if report["needs_confirmation"].as_bool() == Some(true) {
        set_state(ctx, &id, "stopped");
        return Ok(report);
    }
    if let Some(row) = get_row(ctx, &id) {
        if let Some(n) = row["name"].as_str() {
            let _ = std::fs::remove_dir_all(ctx.agent_dir(n));
        }
    }
    crate::browser::forget_agent(ctx, &id);
    crate::surfaces::forget_agent(ctx, &id);
    crate::terminals::forget_agent(ctx, &id);
    // Its tasks must not stay handed to an agent that no longer exists.
    crate::board::unassign_removed_agent(ctx, &id);
    ctx.db.exec("DELETE FROM agents WHERE id=?1", [&id])?;
    let _ = ctx.db.exec("DELETE FROM agent_queue WHERE agent_id=?1", [&id]);
    for k in ["agent_error", "agent_seq", "agent.retry", "agent_workplan"] {
        let _ = ctx.db.exec("DELETE FROM kv WHERE k=?1", [format!("{k}.{id}")]);
    }
    ctx.log_event("agent_removed", Some(&id), &report);
    crate::attention::refresh(ctx);
    ctx.emit("agents:changed", json!({ "id": id, "removed": true }));
    Ok(report)
}

const CONTINUE_AFTER_INTERRUPT: &str = "Philium: your last turn was interrupted (Philium restarted or lost its connection). Continue where you left off. Check the state of anything you were running before starting it again, and do not repeat work that is already recorded.";
const INTERRUPTED: &str = "Philium quit while this agent was working. Press Resume to continue.";
const TURN_FAILED_PREFIX: &str = "The last turn failed: ";

fn turn_failed_message(error: &str) -> String {
    let e: String = error.trim().chars().take(600).collect();
    format!("{TURN_FAILED_PREFIX}{e}. Send a message to continue.")
}

fn interrupted_ids(ctx: &Ctx) -> Vec<String> {
    let Ok(rows) = ctx.db.query("SELECT id FROM agents WHERE state IN ('stopped','failed') ORDER BY last_active_at DESC", []) else { return vec![] };
    rows.iter()
        .filter_map(|r| r["id"].as_str())
        .filter(|id| ctx.db.kv_get(&format!("agent_error.{id}")).as_deref() == Some(INTERRUPTED))
        .map(str::to_string)
        .collect()
}

async fn resume_interrupted(ctx: &Arc<Ctx>) -> Result<Value, String> {
    let ids = interrupted_ids(ctx);
    let c = ctx.clone();
    let list = ids.clone();
    tokio::spawn(async move {
        // Starting an agent is heavy (worktree, HAL, first turn): as many at once as builds.
        let gate = Arc::new(tokio::sync::Semaphore::new(crate::surfaces::build_slots(&c)));
        let mut tasks = Vec::new();
        for id in list {
            let Ok(admission) = ProvisionAdmission::acquire(&id) else { continue };
            let permit = gate.clone().acquire_owned().await;
            let c = c.clone();
            tasks.push(tokio::spawn(async move {
                let _permit = permit;
                let _admission = admission;
                let _ = c.db.kv_set(&format!("agent_error.{id}"), "");
                set_state(&c, &id, "provisioning");
                if let Err(e) = provision(&c, &id, false, Some(CONTINUE_AFTER_INTERRUPT.into())).await {
                    let _ = c.db.kv_set(&format!("agent_error.{id}"), &e);
                    set_state(&c, &id, "failed");
                }
            }));
        }
        for t in tasks {
            let _ = t.await;
        }
    });
    Ok(json!({ "resuming": ids.len() }))
}

/// Environment that makes `gh` and Git talk to `remote_url` as the GitHub account chosen for
/// that repository: the account name (never a token) for Philium's `gh` shim, and Git config
/// that sends credential requests through the shim. Empty when no account is chosen, so Git
/// then behaves as the person configured it.
pub(crate) fn account_git_env(ctx: &Ctx, remote_url: &str) -> Vec<(String, String)> {
    let Ok(origin) = crate::release::release_intake::origin_of(remote_url) else { return vec![] };
    let (Some(login), Some(host)) = (crate::release::release_intake::selected_login(&origin), remote_host(remote_url)) else { return vec![] };
    let mut env = vec![("PHILIUM_GH_USER".into(), login), ("PHILIUM_GH_HOST".into(), host.clone())];
    env.extend(git_credential_env(&crate::surfaces::shim_bin_dir(ctx).join("gh"), &host));
    env
}

/// Git config (via env, no file writes) so git fetch/push on github.com authenticate as the
/// repository's selected account. The first empty helper drops the person's global helpers,
/// which call the real `gh` with its active account and bypass the shim.
fn git_credential_env(gh_shim: &std::path::Path, host: &str) -> Vec<(String, String)> {
    let shim = gh_shim.to_string_lossy().replace('\'', "'\\''");
    let key = format!("credential.https://{host}.helper");
    vec![
        ("GIT_CONFIG_COUNT".into(), "2".into()),
        ("GIT_CONFIG_KEY_0".into(), key.clone()),
        ("GIT_CONFIG_VALUE_0".into(), String::new()),
        ("GIT_CONFIG_KEY_1".into(), key),
        ("GIT_CONFIG_VALUE_1".into(), format!("!'{shim}' auth git-credential")),
    ]
}

/// Host of a Git remote (`https://host/...`, `ssh://git@host/...`, `git@host:...`).
fn remote_host(url: &str) -> Option<String> {
    let u = url.trim();
    let rest = u.split_once("://").map(|x| x.1).unwrap_or(u);
    let rest = rest.rsplit_once('@').map(|x| x.1).unwrap_or(rest);
    let host = rest.split(|c| c == '/' || c == ':').next()?.to_ascii_lowercase();
    (!host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))).then_some(host)
}

#[cfg(test)]
mod tests {
    #[test]
    fn remote_host_is_read_from_every_url_form() {
        for (u, h) in [("https://github.com/o/r.git", "github.com"), ("git@ghe.corp.example:o/r.git", "ghe.corp.example"), ("ssh://git@GitHub.com/o/r", "github.com"), ("https://user@ghe.example:8443/o/r", "ghe.example")] {
            assert_eq!(super::remote_host(u).as_deref(), Some(h), "{u}");
        }
        assert_eq!(super::remote_host("/local/path"), None);
        let env = super::git_credential_env(std::path::Path::new("/s/gh"), "ghe.example");
        assert!(env.iter().any(|(k, v)| k == "GIT_CONFIG_KEY_1" && v == "credential.https://ghe.example.helper"));
    }
    #[test]
    fn resume_interrupted_picks_only_agents_cut_off_mid_turn() {
        let ctx = crate::ctx::Ctx::test();
        for (id, state) in [("was_running", "running"), ("was_waiting", "waiting"), ("was_idle", "idle"), ("done", "stopped")] {
            ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES(?1,?1,'m',?2,0,0)", rusqlite::params![id, state]).unwrap();
        }
        super::init(&ctx).unwrap();
        let mut ids = super::interrupted_ids(&ctx);
        ids.sort();
        assert_eq!(ids, vec!["was_running", "was_waiting"], "idle and already-stopped agents were not mid-turn");
    }

    #[test]
    fn failed_turn_is_shown_on_the_agent_and_cleared_by_the_next_turn() {
        let ctx = Ctx::test();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES('f1','fox','p/m','running',0,0)", []).unwrap();
        let (mut current, mut dirty) = ("running".to_string(), false);
        apply_event(&ctx, "f1", &json!({"type": "turn.failed", "error": "error sending request"}), &mut current, &mut dirty);
        let err = ctx.db.kv_get("agent_error.f1").unwrap_or_default();
        assert!(err.starts_with(TURN_FAILED_PREFIX) && err.contains("error sending request"), "{err}");
        apply_event(&ctx, "f1", &json!({"type": "turn.started"}), &mut current, &mut dirty);
        assert_eq!(ctx.db.kv_get("agent_error.f1").unwrap_or_default(), "");
        // Other errors (crash, interrupted) are not cleared by a turn starting.
        ctx.db.kv_set("agent_error.f1", INTERRUPTED).unwrap();
        apply_event(&ctx, "f1", &json!({"type": "turn.started"}), &mut current, &mut dirty);
        assert_eq!(ctx.db.kv_get("agent_error.f1").as_deref(), Some(INTERRUPTED));
    }

    #[test]
    fn published_plan_shows_on_the_card_and_rolls_up_to_the_lead() {
        let ctx = Ctx::test();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES('lead','lead','p/m','running',0,0)", []).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,parent_id,created_at,last_active_at) VALUES('h1','helper','p/m','running','lead',1,1)", []).unwrap();
        assert!(set_work_plan(&ctx, "h1", &json!({"phases": []})).is_err(), "intent is required");
        let s = set_work_plan(&ctx, "h1", &json!({"intent": "Fix the login redirect", "phases": [
            {"name": "Find", "items": [{"text": "Reproduce", "status": "done"}]},
            {"name": "Fix", "items": [{"text": "Patch handler", "status": "in_progress"}, "Add test"]},
            {"name": "Empty", "items": []},
        ]})).unwrap();
        assert_eq!(s["current"]["text"], "Patch handler");
        assert_eq!((s["done"].as_u64(), s["total"].as_u64()), (Some(1), Some(3)));
        let states: Vec<&str> = s["phases"].as_array().unwrap().iter().map(|p| p["state"].as_str().unwrap()).collect();
        assert_eq!(states, vec!["done", "active"], "empty phases are dropped");
        let rows = list(&ctx).unwrap();
        let row = |id: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == id).cloned().unwrap();
        assert_eq!(row("h1")["plan"]["intent"], "Fix the login redirect");
        let roll = &row("lead")["helpers_plan"][0];
        assert_eq!((roll["name"].as_str(), roll["current"]["text"].as_str()), (Some("helper"), Some("Patch handler")));
        assert!(row("h1")["helpers_plan"].is_null());
    }

    #[test]
    fn plan_lock_holds_until_the_current_revision_is_approved() {
        let ctx = Ctx::test();
        assert!(!plan_locked(&ctx, "a"));
        set_plan(&ctx, "a", true, None).unwrap();
        bump_plan_revision(&ctx, "a");
        assert!(plan_locked(&ctx, "a"));
        assert!(set_plan(&ctx, "a", false, Some(0)).is_err());
        assert!(plan_locked(&ctx, "a"));
        set_plan(&ctx, "a", false, Some(1)).unwrap();
        assert!(!plan_locked(&ctx, "a"));
    }

    #[test]
    fn compact_sends_focus_only_when_given() {
        assert_eq!(compact_body(None), json!({}));
        assert_eq!(compact_body(Some("  ")), json!({}));
        assert_eq!(compact_body(Some(" keep API notes ")), json!({ "focus": "keep API notes" }));
    }

    #[test]
    fn checkpoint_requests_map_to_hal_routes() {
        let (m, p, _) = checkpoint_request("s1", "checkpoints", &json!({})).unwrap();
        assert_eq!((m, p.as_str()), (reqwest::Method::GET, "/sessions/s1/checkpoints"));
        let (_, p, b) = checkpoint_request("s1", "checkpoint_restore", &json!({"turn":"t-9","paths":["a/b.rs"]})).unwrap();
        assert_eq!(p, "/sessions/s1/checkpoints/t-9/restore");
        assert_eq!(b.unwrap()["paths"][0], "a/b.rs");
        assert!(checkpoint_request("s1", "checkpoint_preview", &json!({"turn":"../x"})).is_err());
        assert!(checkpoint_request("s1", "checkpoint_preview", &json!({"turn":"t","paths":["../etc"]})).is_err());
        assert!(hal_unsupported("HAL 404 Not Found: x") && !hal_unsupported("HAL 409 Conflict: x"));
    }

    #[test]
    fn checklist_parses_markdown_boxes() {
        let l = super::parse_checklist("Plan:\n- [x] read code\n* [ ] write UI\n  2. [X] build\n- plain\n- [ ]   \n");
        assert_eq!(l, vec![(true, "read code".into()), (false, "write UI".into()), (true, "build".into())]);
    }

    #[test]
    fn progress_tracks_tools_and_turns() {
        use serde_json::json;
        let id = "progress-test";
        super::track_progress(id, &json!({"type":"turn.started"}));
        super::track_progress(id, &json!({"type":"tool.started","call_id":"c1","tool":"shell_run","arguments":{"command":"ls"}}));
        let p = super::progress_json(id);
        assert_eq!(p["current_tool"]["tool"], "shell_run");
        assert_eq!(p["phase"], "working");
        super::track_progress(id, &json!({"type":"tool.finished","call_id":"c1"}));
        super::track_progress(id, &json!({"type":"model.delta","delta":"- [x] a\n- [ ] b\n"}));
        super::track_progress(id, &json!({"type":"model.finished"}));
        super::track_progress(id, &json!({"type":"assistant.completed"}));
        let p = super::progress_json(id);
        assert_eq!(p["phase"], "idle");
        assert_eq!(p["checklist_done"], 1);
        assert_eq!(p["checklist_total"], 2);
        assert!(p["current_tool"].is_null());
        assert_eq!(p["tools_run"], 1);
    }

    use super::*;

    #[tokio::test]
    async fn finished_agents_go_in_one_step_helpers_first_and_working_ones_stay() {
        let ctx = Ctx::test();
        for (id, state, parent) in [("lead", "stopped", None), ("h1", "stopped", Some("lead")), ("h2", "running", Some("lead")), ("old", "failed", None), ("chat", "idle", None)] {
            ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at,parent_id) VALUES(?1,?1,'p/m',?2,0,0,?3)", rusqlite::params![id, state, parent]).unwrap();
        }
        let names = |v: &Value, k: &str| v[k].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect::<Vec<_>>();
        let left = || ctx.db.query("SELECT id FROM agents ORDER BY id", []).unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        // Every stopped or failed agent, in one go; a lead with a working helper stays.
        let r = call(&ctx, "remove_many", json!({"scope": "finished"})).await.unwrap();
        let mut removed = names(&r, "removed");
        removed.sort();
        assert_eq!(removed, vec!["h1", "old"]);
        assert_eq!(names(&r, "kept"), vec!["lead"]);
        assert_eq!(left(), vec!["chat", "h2", "lead"], "an idle chat agent is not 'finished'");
        // A rerun clears the previous review's lead and helpers, unless one is still working.
        let r = call(&ctx, "remove_many", json!({"scope": "tree", "root": "lead"})).await.unwrap();
        assert!(names(&r, "removed").is_empty());
        ctx.db.exec("UPDATE agents SET state='idle' WHERE id='h2'", []).unwrap();
        let r = call(&ctx, "remove_many", json!({"scope": "tree", "root": "lead"})).await.unwrap();
        assert_eq!(names(&r, "removed"), vec!["h2", "lead"], "helpers before their lead");
        assert_eq!(left(), vec!["chat"]);
        // Picked by hand: exactly those, each with its helpers, working or not.
        for (id, parent, state) in [("p1", None, "running"), ("p1h", Some("p1"), "running"), ("p2", None, "stopped")] {
            ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,parent_id,created_at,last_active_at) VALUES(?1,?1,'m',?2,?3,0,0)", rusqlite::params![id, state, parent]).unwrap();
        }
        let r = call(&ctx, "remove_many", json!({"scope": "selected", "ids": ["p1", "nope"]})).await.unwrap();
        assert_eq!(names(&r, "removed"), vec!["p1h", "p1"], "the picked lead with its helper, helper first");
        assert_eq!(left(), vec!["chat", "p2"], "nothing that was not picked");
        assert!(call(&ctx, "remove_many", json!({"scope": "everything"})).await.is_err());
        // Remove all: working ones too, limited to the ids given (one workspace).
        for (id, parent, state) in [("w1", None, "running"), ("w1h", Some("w1"), "waiting"), ("other", None, "running")] {
            ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,parent_id,created_at,last_active_at) VALUES(?1,?1,'m',?2,?3,0,0)", rusqlite::params![id, state, parent]).unwrap();
        }
        let r = call(&ctx, "remove_many", json!({"scope": "all", "ids": ["chat", "p2", "w1", "w1h"]})).await.unwrap();
        let mut removed = names(&r, "removed");
        removed.sort();
        assert_eq!(removed, vec!["chat", "p2", "w1", "w1h"]);
        assert_eq!(left(), vec!["other"], "an agent outside the given ids stays");
    }

    #[test]
    fn kind_admission_counts_external_clusters_and_reserves_managed_ports() {
        assert!(check_kind_inventory("outside\nother\n", 2).is_err());
        assert!(check_kind_inventory("", 0).is_err());
        assert!(check_kind_inventory("outside\n", 2).is_ok());
        let ctx = Ctx::test();
        let rid = reserve_local_kind(&ctx, "a", "philium-a-one", json!({})).unwrap();
        assert!(reserve_local_kind(&ctx, "b", "philium-b-one", json!({})).is_err());
        ctx.db.kv_set("setting.kind.local_limit", "2").unwrap();
        assert!(reserve_local_kind(&ctx, "a", "philium-a-two", json!({})).is_err());
        crate::reaper::release(&ctx, &rid);
        assert!(reserve_local_kind(&ctx, "a", "philium-a-two", json!({})).is_ok());
    }

    #[tokio::test]
    async fn a_rate_limited_agent_continues_later_and_gives_up_after_the_last_wait() {
        assert!(rate_limited(r#"provider error: HTTP 429 from http://127.0.0.1:1/p/claude/chat/completions: {"type":"error","error":{"type":"rate_limit_error"}}"#));
        assert!(rate_limited(r#"{"type":"overloaded_error"}"#));
        assert!(!rate_limited("provider error: HTTP 400: invalid request"));
        let ctx = Ctx::test();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES('a','fixture','p/m','idle',0,0)", []).unwrap();
        let t = now();
        schedule_continue(&ctx, "a");
        let first = retry_state(&ctx, "a").unwrap();
        assert_eq!(first["attempt"], 1);
        let wait = first["until"].as_i64().unwrap() - t;
        assert!((120_000..=165_000).contains(&wait), "{wait}");
        for _ in 1..RATE_LIMIT_WAITS.len() {
            schedule_continue(&ctx, "a");
        }
        assert_eq!(retry_state(&ctx, "a").unwrap()["attempt"], 6);
        schedule_continue(&ctx, "a");
        assert_eq!(retry_state(&ctx, "a").unwrap()["gave_up"], true);
        // The row the screens read says so.
        assert_eq!(with_live(&ctx, get_row(&ctx, "a").unwrap())["rate_limited"]["gave_up"], true);
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn messages_typed_while_an_agent_works_are_kept_in_order_and_sent_as_one() {
        let ctx = Ctx::test();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES('a','fixture','p/m','running',0,0)", []).unwrap();
        assert!(call(&ctx, "queue_add", json!({"id":"fixture","text":"  "})).await.is_err());
        call(&ctx, "queue_add", json!({"id":"fixture","text":"Also check the CLI."})).await.unwrap();
        call(&ctx, "queue_add", json!({"id":"a","text":"Skip the docs.","images":[{"sha256":"x"}]})).await.unwrap();
        let listed = call(&ctx, "queue_add", json!({"id":"a","text":"And the tests."})).await.unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 3);
        assert_eq!(listed[1]["images"], 1);
        // Taking one back into the box removes it from what will be sent.
        let second = listed[1]["id"].as_i64().unwrap();
        assert_eq!(call(&ctx, "queue_take", json!({"id":"a","item":second})).await.unwrap()["text"], "Skip the docs.");
        assert!(call(&ctx, "queue_take", json!({"id":"a","item":second})).await.unwrap_err().contains("Already sent"));
        let (text, images, rows) = queued_message(&ctx, "a").unwrap();
        assert_eq!((text.as_str(), images, rows.len()), ("Also check the CLI.\n\nAnd the tests.", json!([]), 2));
        // Still running: nothing was delivered, everything is still queued.
        assert_eq!(call(&ctx, "queue_list", json!({"id":"a"})).await.unwrap().as_array().unwrap().len(), 2);
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).ok();
    }

    #[tokio::test]
    #[ignore = "requires an accessible kind runtime; uses inventory only and a zero budget"]
    async fn real_kind_runtime_refuses_at_zero_without_creating_resources() {
        let ctx = Ctx::test();
        ctx.db.kv_set("setting.kind.local_limit", "0").unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,created_at,last_active_at) VALUES('a','fixture','p/m',0,0)", []).unwrap();
        let message = call(&ctx, "kind_create", json!({"id":"a"})).await.unwrap_err();
        assert!(message.contains("local limit 0"), "{message}");
        println!("{message}");
        assert_eq!(call(&ctx, "kind_list", json!({"id":"a"})).await.unwrap(), json!([]));
        assert!(!ctx.agent_dir("fixture").exists());
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn kind_rpcs_do_not_leak_resources_or_remove_another_owners_cluster() {
        let ctx = Ctx::test();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,created_at,last_active_at) VALUES('a','owl','p/m',0,0),('b','owl-two','p/m',0,0)", []).unwrap();
        reserve_local_kind(&ctx, "b", "philium-owl-two-test", json!({})).unwrap();
        assert!(call(&ctx, "kind_list", json!({"id":"missing"})).await.is_err());
        assert_eq!(call(&ctx, "kind_list", json!({"id":"a"})).await.unwrap(), json!([]));
        assert!(call(&ctx, "kind_delete", json!({"id":"a","cluster":"philium-owl-two-test"})).await.unwrap_err().contains("owned"));
        assert_eq!(call(&ctx, "kind_list", json!({"id":"b"})).await.unwrap()[0]["handle"], "philium-owl-two-test");
    }

    #[test]
    fn names_are_slugs_and_unique() {
        let ctx = Ctx::test();
        assert!(valid_name("lion"));
        assert!(valid_name("lion-2"));
        for bad in ["", "Lion", "a b", "../x", "-x", "you", "all", &"x".repeat(33)] {
            assert!(!valid_name(bad), "{bad}");
        }
        let n = free_names(&ctx, 3);
        assert_eq!(n.len(), 3);
        assert!(n.iter().all(|x| valid_name(x)));
        ctx.db
            .exec(
                "INSERT INTO agents(id,name,model_ref,created_at,last_active_at) VALUES('a','lion','p/m',0,0)",
                [],
            )
            .unwrap();
        assert!(!free_names(&ctx, NAMES.len() + 5).contains(&"lion".to_string()));
    }

    #[test]
    fn port_blocks_do_not_overlap() {
        let ctx = Ctx::test();
        let a = port_base(&ctx);
        ctx.db
            .exec(
                "INSERT INTO agents(id,name,model_ref,port_base,created_at,last_active_at) VALUES('a','a','p/m',?1,0,0)",
                [a],
            )
            .unwrap();
        let b = port_base(&ctx);
        assert_eq!(b - a, 20);
    }

    #[test]
    fn state_machine() {
        assert_eq!(next_state("idle", "turn.started"), Some("running"));
        assert_eq!(next_state("running", "permission.requested"), Some("waiting"));
        assert_eq!(next_state("waiting", "permission.resolved"), Some("running"));
        assert_eq!(next_state("running", "assistant.completed"), Some("idle"));
        assert_eq!(next_state("stopped", "turn.started"), None);
        assert_eq!(next_state("running", "model.delta"), None);
    }

    #[test]
    fn sse_parsing() {
        let ev = parse_sse("id: 7\nevent: model.delta\ndata: {\"seq\":7,\"type\":\"model.delta\",\"delta\":\"hi\"}\n\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0]["delta"], "hi");
        assert!(parse_sse(": ping\n\n").is_empty());
        assert!(parse_sse("event: ping\ndata: {}\n\n").is_empty());
    }

    #[test]
    fn shell_is_denied_and_secrets_unreadable() {
        let own = std::path::Path::new("/data/agents/wren/tmp");
        let p = permission_rules(false, &[own]);
        let rules = p["rules"].as_array().unwrap();
        // Its own $TMPDIR is writable without asking, after the rule that asks for absolute
        // paths and before the denies that nothing may re-open.
        let at = |res: &str, effect: &str| rules.iter().position(|r| r["action"] == "edit" && r["resource"] == res && r["effect"] == effect).unwrap();
        assert!(at("/**", "ask") < at("/data/agents/wren/tmp/**", "allow") && at("/data/agents/wren/tmp/**", "allow") < at("**/.env*", "deny"));
        // Last matching rule wins: shell deny must not be followed by a shell allow.
        let last_shell = rules.iter().rev().find(|r| r["action"] == "shell").unwrap();
        assert_eq!(last_shell["effect"], "deny");
        assert!(rules.iter().any(|r| r["resource"] == "**/.env*" && r["effect"] == "deny"));
        let s = permission_rules(true, &[]);
        let last_sub = s["rules"].as_array().unwrap().iter().rev().find(|r| r["action"] == "subagent").unwrap();
        assert_eq!(last_sub["effect"], "deny");
        // The secret denies must be the last read rule touching .env (nothing re-opens it).
        let last_read = s["rules"].as_array().unwrap().iter().rev().find(|r| r["action"] == "read").unwrap();
        assert_eq!(last_read["effect"], "deny");
    }

    #[test]
    fn steer_falls_back_only_when_hal_lacks_it() {
        assert!(steer_unsupported("HAL 404 Not Found: {}"));
        assert!(steer_unsupported("HAL 405 Method Not Allowed: {}"));
        assert!(!steer_unsupported("HAL 409 Conflict: busy"));
        assert!(!steer_unsupported("connection refused"));
    }

    #[test]
    fn browser_capability_requires_mcp_approval() {
        for strict in [false, true] {
            let p = permission_rules(strict, &[]);
            let rules = p["rules"].as_array().unwrap();
            let broad = rules.iter().position(|r| r["action"] == "mcp" && r["resource"] == "philium/*").unwrap();
            let browser = rules.iter().position(|r| r["action"] == "mcp" && r["resource"] == "philium/browser_*").unwrap();
            assert!(browser > broad);
            assert_eq!(rules[browser]["effect"], "ask");
            assert_eq!(rules.iter().rev().find(|r| r["action"] == "browser").unwrap()["effect"], "deny");
        }
        let images = json!([{ "data": "test", "media_type": "image/png" }]);
        let body = message_body("open a page", images.clone());
        assert_eq!(body["allow_browser"], true);
        assert_eq!(body["text"], "open a page");
        assert_eq!(body["images"], images);
    }

    #[test]
    fn pause_gate_refuses_admission_only_while_paused() {
        assert_eq!(admit(true).err().as_deref(), Some(PAUSED_MSG));
        assert!(admit(false).is_ok());
    }

    /// Checks only what a pause stores. The process-wide flag is never set in tests: they run
    /// in parallel and others would see a paused gate.
    #[test]
    fn pause_persists_and_stops_running_reviews() {
        let ctx = Ctx::test();
        crate::release::pr_review::init(&ctx).unwrap();
        ctx.db.exec("INSERT INTO pr_reviews(id,repo,origin,pr,base,head,state,started) VALUES('rv','r','o',1,'b','h','running',0)", []).unwrap();
        record_pause(&ctx, true).unwrap();
        assert_eq!(ctx.db.kv_get("agents.paused").as_deref(), Some("1"), "survives a restart");
        assert_eq!(ctx.db.query("SELECT state FROM pr_reviews WHERE id='rv'", []).unwrap()[0]["state"], "stopped");
        record_pause(&ctx, false).unwrap();
        assert_eq!(ctx.db.kv_get("agents.paused").as_deref(), Some("0"));
    }

    #[tokio::test]
    async fn provisioning_admission_rejects_duplicates_and_releases_on_failure() {
        let ctx = Ctx::test();
        let id = new_id();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES(?1,'admission-fixture','missing/model','stopped',0,0)", [&id]).unwrap();
        let admission = ProvisionAdmission::acquire(&id).unwrap();
        let error = call(&ctx, "resume", json!({"id":id})).await.unwrap_err();
        assert!(error.contains("already provisioning"));
        assert_eq!(get_row(&ctx, &id).unwrap()["state"], "stopped");
        // A peer has independent admission, and dropping a failed task's guard allows retry.
        let peer = ProvisionAdmission::acquire(&new_id()).unwrap();
        drop(peer);
        drop(admission);
        call(&ctx, "resume", json!({"id":id})).await.unwrap();
        for _ in 0..100 {
            if get_row(&ctx, &id).unwrap()["state"] == "failed" { break; }
            tokio::task::yield_now().await;
        }
        assert_eq!(get_row(&ctx, &id).unwrap()["state"], "failed");
        assert!(ProvisionAdmission::acquire(&id).is_ok());
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires the actual hal-desktop-server sidecar beside the test binary"]
    async fn real_sidecar_duplicate_resume_stop_and_reconnect() {
        assert!(hal::server_path().is_file(), "actual HAL sidecar required");
        let ctx = Ctx::test();
        let id = new_id();
        struct Fixture(Arc<Ctx>, String);
        impl Drop for Fixture {
            fn drop(&mut self) {
                stop(&self.0, &self.1, "stopped");
                let _ = std::fs::remove_dir_all(self.0.data_dir.parent().unwrap());
            }
        }
        let fixture = Fixture(ctx.clone(), id.clone());
        let fixture_dir = ctx.data_dir.parent().unwrap().to_path_buf();
        ctx.db.exec("INSERT INTO providers(id,name,kind,base_url,trust,guard_mode,enabled,default_model,created_at) VALUES('fixture','Fixture','openai_chat','http://127.0.0.1:9/v1','trusted','redact',1,'fixture-model',0)", []).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES(?1,'sidecar-fixture','fixture/fixture-model','stopped',0,0)", [&id]).unwrap();
        async fn wait_live(ctx: &Arc<Ctx>, id: &str) -> Arc<Runtime> {
            for _ in 0..400 {
                if let Some(rt) = runtime(id) { return rt; }
                if get_row(ctx, id).unwrap()["state"] == "failed" {
                    panic!("sidecar provision failed: {:?}", ctx.db.kv_get(&format!("agent_error.{id}")));
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            panic!("sidecar runtime did not become live");
        }
        call(&ctx, "resume", json!({"id":id})).await.unwrap();
        assert!(call(&ctx, "resume", json!({"id":id})).await.unwrap_err().contains("already provisioning"));
        let first = wait_live(&ctx, &id).await;
        assert_eq!(first.hal.call(reqwest::Method::GET, "/health", None).await.unwrap()["status"], "ok");
        let session = first.session.clone();
        let pid = first.hal.pid;
        call(&ctx, "resume", json!({"id":id})).await.unwrap();
        assert_eq!(runtime(&id).unwrap().hal.pid, pid);
        call(&ctx, "stop", json!({"id":id})).await.unwrap();
        assert!(!first.hal.alive());
        assert!(runtime(&id).is_none());
        call(&ctx, "resume", json!({"id":id})).await.unwrap();
        let second = wait_live(&ctx, &id).await;
        assert_ne!(second.hal.pid, pid);
        assert_eq!(second.session, session);
        assert_eq!(second.hal.call(reqwest::Method::GET, "/health", None).await.unwrap()["status"], "ok");
        stop(&ctx, &id, "stopped");
        assert!(!second.hal.alive());
        drop(fixture);
        assert!(!fixture_dir.exists(), "sidecar fixture must be removed");
        println!("real sidecar duplicate rejected, live resume idempotent, stopped PID {pid}, reconnected PID {}, preserved session {session}, both children stopped and fixture removed", second.hal.pid);
    }

    #[tokio::test]
    async fn spawn_validates_before_starting() {
        let ctx = Ctx::test();
        // No providers configured: resolve fails, nothing is created.
        assert!(spawn(&ctx, SpawnReq {
            name: Some("lion".into()), role: None, model: Some("nope/x".into()), repo_id: None,
            task_id: None, brief: None, parent_id: None, strict: false, base: None, route_reason: None
        })
        .is_err());
        assert!(ctx.db.query("SELECT * FROM agents", []).unwrap().is_empty());
    }

    #[test]
    fn apply_event_short_circuits_delta_and_list_batches_live_snapshot() {
        let ctx = Ctx::test();
        ctx.db
            .exec(
                "INSERT INTO agents(id,name,model_ref,state,created_at,last_active_at) VALUES('a1','lion','p/m','idle',10,10),('a2','otter','p/m','idle',20,20)",
                [],
            )
            .unwrap();
        ctx.db.kv_set("agent_error.a2", "crash msg").unwrap();
        ctx.db.kv_set("agent.retry.a1", r#"{"attempt":2,"until":999}"#).unwrap();

        let mut current = "running".to_string();
        let mut dirty = false;
        // model.delta must short-circuit before touching DB or marking dirty_active.
        assert!(!apply_event(&ctx, "a1", &json!({"type": "model.delta", "delta": "tok"}), &mut current, &mut dirty));
        assert!(!dirty);
        assert_eq!(get_row(&ctx, "a1").unwrap()["last_active_at"], 10);

        // State-changing events refresh current_state from DB and transition.
        assert!(apply_event(&ctx, "a1", &json!({"type": "turn.started"}), &mut current, &mut dirty));
        assert_eq!(current, "running");
        assert_eq!(get_row(&ctx, "a1").unwrap()["state"], "running");

        let listed = list(&ctx).unwrap();
        let arr = listed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["rate_limited"]["attempt"], 2);
        assert_eq!(arr[1]["error"], "crash msg");
        std::fs::remove_dir_all(ctx.data_dir.parent().unwrap()).ok();
    }

    #[test]
    fn standard_agents_get_post_prefix_session_context_and_strict_never_does() {
        let ctx = Ctx::test();
        ctx.db.kv_set("library.imported_at", "fixture").unwrap();
        crate::library::init(&ctx).unwrap();
        crate::library::intention_add(&ctx, "repo:ra", "on_session_start", "", "Run cargo check first", "user").unwrap();
        crate::library::intention_add(&ctx, "repo:rb", "on_session_start", "", "Sibling repo secret", "user").unwrap();
        crate::library::intention_add(&ctx, "global", "on_session_start", "", "Keep diffs minimal", "user").unwrap();
        let huge = "handoff detail ".repeat(250);
        crate::library::working_note_set(&ctx, "repo:ra", &huge, "Use SQLite", "", "Finish wiring", None, "user").unwrap();

        // Shared prefix lists surface_* and memory tools cleanly and NEVER includes working note or reminders.
        let prefix = prompt_rules(&ctx, false);
        for tok in ["surface_catalog", "surface_launch", "surface_exec", "surface_screenshot", "surface_stop", "memory_slate", "memory_search", "memory_save", "working_note_get", "working_note_set"] {
            assert!(prefix.contains(tok), "shared_instructions missing {tok}");
        }
        assert!(!prefix.contains("Run cargo check first") && !prefix.contains("handoff detail"));

        // Standard agent gets active on_session_start reminders + bounded working note after prefix.
        let std_tail = agent_session_context(&ctx, false, Some("ra"));
        assert!(std_tail.contains("Run cargo check first"));
        assert!(std_tail.contains("Keep diffs minimal"));
        assert!(std_tail.contains("Workspace working note"));
        assert!(!std_tail.contains("Sibling repo secret"));
        assert!(std_tail.len() <= 4096, "session context must stay bounded: {}", std_tail.len());

        // Strict agent NEVER receives reminders or working notes.
        assert!(agent_session_context(&ctx, true, Some("ra")).is_empty());
        assert!(agent_session_context(&ctx, true, None).is_empty());

        // Repo memory slate is auto-injected after the cache break (never in prefix) with provenance tags,
        // and per-model budget B scales with context window.
        crate::library::save_structured(&ctx, crate::library::SaveOpts {
            content: "Local mode must boot without internet access.",
            category: "preference",
            scope: "repo:ra",
            source: "user",
            trust_tier: "user_direct",
            fact_key: Some("network.local"),
            supersedes_id: None,
            source_event_id: None,
            provenance: Some("operator"),
        }).unwrap();
        let prefix2 = prompt_rules(&ctx, false);
        assert!(!prefix2.contains("Local mode must boot without internet access."));
        let tail2 = agent_session_context_with_budget(&ctx, false, Some("ra"), None, "internet");
        assert!(tail2.contains("## Workspace memory slate"));
        assert!(tail2.contains("Local mode must boot without internet access."));
        assert!(tail2.contains("key=network.local"));
        assert!(agent_session_context_with_budget(&ctx, true, Some("ra"), None, "internet").is_empty());

        // context.compacted queues on_compact reminders for Standard agents and NEVER for Strict agents.
        ctx.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('ra','ra','/tmp/ra',0)", []).unwrap();
        ctx.db.exec(
            "INSERT INTO agents(id,name,repo_id,model_ref,strict,state,created_at,last_active_at)
             VALUES('std_c','std_c','ra','p/m',0,'running',0,0),('str_c','str_c','ra','p/m',1,'running',0,0)",
            [],
        ).unwrap();
        crate::library::intention_add(&ctx, "repo:ra", "on_compact", "", "Re-verify offline tests after compaction", "user").unwrap();
        let mut st = "running".to_string();
        let mut dirty = false;
        apply_event(&ctx, "std_c", &json!({"type": "context.compacted"}), &mut st, &mut dirty);
        let q_std = crate::library::take_agent_reminders("std_c").expect("Standard agent gets compaction reminder");
        assert!(q_std.contains("Re-verify offline tests after compaction"), "{q_std}");
        apply_event(&ctx, "str_c", &json!({"type": "context.compacted"}), &mut st, &mut dirty);
        assert!(crate::library::take_agent_reminders("str_c").is_none());
    }

    fn routing_fixture() -> Arc<Ctx> {
        let ctx = Ctx::test();
        for (id, trusted) in [("a", true), ("b", true), ("c", true), ("u", false)] {
            providers::upsert(&ctx, &providers::Provider {
                id: id.into(), name: id.into(), kind: providers::Kind::OpenaiChat, base_url: "https://x/v1".into(),
                trusted, guard: crate::guard::GuardMode::Redact, enabled: true, default_model: Some("m1".into()),
            }).unwrap();
        }
        ctx.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('r','r','/tmp/r',0)", []).unwrap();
        ctx.db.exec(
            "INSERT INTO agents(id,name,repo_id,model_ref,strict,state,created_at,last_active_at)
             VALUES('lead','lead','r','a/m1',0,'running',0,0),('slead','slead','r','u/m1',1,'running',0,0)",
            [],
        ).unwrap();
        ctx
    }

    fn set_routing(ctx: &Ctx, allowed: &[&str]) {
        let c = crate::routing::Config { enabled: true, allowed: allowed.iter().map(|s| s.to_string()).collect(), ..Default::default() };
        ctx.db.kv_set("routing:r", &serde_json::to_string(&c).unwrap()).unwrap();
    }

    #[test]
    fn helper_scope_follows_routing() {
        let ctx = routing_fixture();
        // Off: only the parent's model.
        assert!(helper_scope(&ctx, "lead", Some("r"), Some("a/m1"), None, false).is_ok());
        assert!(helper_scope(&ctx, "lead", Some("r"), Some("b/m1"), None, false).is_err());
        set_routing(&ctx, &["b", "u"]);
        assert!(helper_scope(&ctx, "lead", Some("r"), Some("b/m1"), None, false).is_ok());
        assert!(helper_scope(&ctx, "lead", Some("r"), Some("c/m1"), None, false).is_err());
        assert!(helper_scope(&ctx, "lead", Some("r"), Some("u/m1"), None, false).is_err(), "untrusted never allowed");
        // Strict parents never route.
        assert!(helper_scope(&ctx, "slead", Some("r"), Some("b/m1"), None, true).is_err());
        assert!(helper_scope(&ctx, "slead", Some("r"), Some("u/m1"), None, true).is_ok());
    }

    #[tokio::test]
    async fn provision_rechecks_routed_provider() {
        let ctx = routing_fixture();
        set_routing(&ctx, &["b"]);
        ctx.db.exec(
            "INSERT INTO agents(id,name,repo_id,model_ref,parent_id,strict,state,route_reason,created_at,last_active_at)
             VALUES('h','h','r','b/m1','lead',0,'stopped','Used b',0,0)",
            [],
        ).unwrap();
        set_routing(&ctx, &[]);
        let e = provision(&ctx, "h", false, None).await.unwrap_err();
        assert!(e.contains("Helpers must keep"), "{e}");
    }

    #[tokio::test]
    async fn routed_switch_stays_inside_allowed_set() {
        let ctx = routing_fixture();
        set_routing(&ctx, &["b"]);
        ctx.db.exec(
            "INSERT INTO agents(id,name,repo_id,model_ref,parent_id,strict,state,route_reason,created_at,last_active_at)
             VALUES('h','h','r','a/m1','lead',0,'stopped','Same as parent',0,0),
                   ('n','n','r','a/m1','lead',0,'stopped',NULL,0,0)",
            [],
        ).unwrap();
        assert!(routed_switch(&ctx, "h", "c/m1", "x").await.is_err());
        assert!(routed_switch(&ctx, "n", "b/m1", "x").await.is_err(), "unrouted helpers stay");
        // The watcher's choice: limited provider excluded, allowed alternative picked.
        let h = get_row(&ctx, "h").unwrap();
        let lead = get_row(&ctx, "lead").unwrap();
        let r = crate::routing::switch_target(&ctx, &h, &lead, "a", now()).unwrap();
        assert_eq!(r.model_ref, "b/m1");
        routed_switch(&ctx, "h", &r.model_ref, &r.reason).await.unwrap();
        let h = get_row(&ctx, "h").unwrap();
        assert_eq!(h["model_ref"], "b/m1");
        assert_eq!(h["route_reason"], "Switched: a hit its limit");
        // 10-minute cap.
        ctx.db.kv_set("routing.switched.h", &now().to_string()).unwrap();
        assert!(crate::routing::switch_target(&ctx, &h, &lead, "b", now()).is_none());
        assert!(crate::routing::switch_target(&ctx, &h, &lead, "b", now() + crate::routing::SWITCH_COOLDOWN_MS).is_some());
    }

    fn spawn_helper(ctx: &Ctx, id: &str) {
        let (m, reason) = crate::routing::route_for_spawn(ctx, Some("r"), "a/m1", crate::routing::Job::Code, None).unwrap();
        ctx.db.exec(
            "INSERT INTO agents(id,name,repo_id,model_ref,parent_id,strict,state,route_reason,created_at,last_active_at)
             VALUES(?1,?1,'r',?2,'lead',0,'stopped',?3,0,0)",
            rusqlite::params![id, m, reason],
        ).unwrap();
    }

    #[test]
    fn routing_off_helpers_are_never_switched() {
        let ctx = routing_fixture();
        let lead = get_row(&ctx, "lead").unwrap();
        // Off -> 429: nothing.
        spawn_helper(&ctx, "off1");
        let h = get_row(&ctx, "off1").unwrap();
        assert!(h["route_reason"].is_null(), "routing off does not mark helpers routed");
        assert!(crate::routing::switch_target(&ctx, &h, &lead, "a", now()).is_none());
        // Spawned off, routing turned on later -> 429: still not routed.
        set_routing(&ctx, &["b"]);
        assert!(crate::routing::switch_target(&ctx, &h, &lead, "a", now()).is_none());
    }

    #[test]
    fn routing_on_switches_only_to_another_allowed_provider() {
        let ctx = routing_fixture();
        let lead = get_row(&ctx, "lead").unwrap();
        set_routing(&ctx, &["b"]);
        spawn_helper(&ctx, "on1");
        let h = get_row(&ctx, "on1").unwrap();
        assert!(h["route_reason"].is_string());
        let from = h["model_ref"].as_str().unwrap().split('/').next().unwrap().to_string();
        let r = crate::routing::switch_target(&ctx, &h, &lead, &from, now()).unwrap();
        assert_ne!(r.model_ref, h["model_ref"]);
        assert!(!r.model_ref.starts_with(&format!("{from}/")));
        // Routing turned off since: no switch.
        set_routing(&ctx, &[]);
        ctx.db.kv_set("routing:r", r#"{"enabled":false}"#).unwrap();
        assert!(crate::routing::switch_target(&ctx, &h, &lead, &from, now()).is_none());
        // Routed onto b earlier, routing off now, b hits its limit: stay put, do not move back to the parent.
        ctx.db.exec("UPDATE agents SET model_ref='b/m1' WHERE id='on1'", []).unwrap();
        let hb = get_row(&ctx, "on1").unwrap();
        assert!(crate::routing::switch_target(&ctx, &hb, &lead, "b", now()).is_none());
        // No alternative: only the parent's provider is allowed and it is the limited one.
        set_routing(&ctx, &[]);
        ctx.db.exec("UPDATE agents SET model_ref='a/m1' WHERE id='on1'", []).unwrap();
        let h = get_row(&ctx, "on1").unwrap();
        assert!(crate::routing::switch_target(&ctx, &h, &lead, "a", now()).is_none());
    }

    /// Fake HAL server recording every request as "METHOD path body".
    async fn fake_hal() -> (String, Arc<Mutex<Vec<String>>>) {
        use axum::{extract::Request, Router};
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let s2 = seen.clone();
        let app = Router::new().fallback(move |req: Request| {
            let s = s2.clone();
            async move {
                let (m, p) = (req.method().to_string(), req.uri().path().to_string());
                let b = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
                s.lk().push(format!("{m} {p} {}", String::from_utf8_lossy(&b)));
                axum::Json(json!({ "ok": true }))
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { let _ = axum::serve(l, app).await; });
        (base, seen)
    }

    fn fake_runtime(id: &str, base: String) {
        let rt = Runtime {
            hal: Arc::new(Hal::remote(base)), session: "s1".into(), name: id.into(), cwd: PathBuf::from("/tmp"),
            strict: false, env: vec![], policy: None, turns: Default::default(), pump: tokio::spawn(async {}),
        };
        runtimes().lk().insert(id.to_string(), Arc::new(rt));
    }

    #[tokio::test]
    async fn manual_model_change_waits_for_next_turn() {
        let ctx = routing_fixture();
        let (base, seen) = fake_hal().await;
        let id = new_id();
        ctx.db.exec("UPDATE agents SET state='idle' WHERE id='lead'", []).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,repo_id,model_ref,parent_id,state,created_at,last_active_at) VALUES(?1,?1,'r','a/m1','lead','running',0,0)", [&id]).unwrap();
        fake_runtime(&id, base);
        assert!(call(&ctx, "set_model", json!({"id": id, "model":"b/m2"})).await.is_err());
        assert_eq!(call(&ctx, "set_model", json!({"id": id, "model":"a/m2"})).await.unwrap(), "a/m2");
        assert!(send(&ctx, &id, "too soon").await.is_err());
        assert!(seen.lk().is_empty());
        ctx.db.exec("UPDATE agents SET state='idle' WHERE id=?1", [&id]).unwrap();
        send(&ctx, &id, "next turn").await.unwrap();
        runtimes().lk().remove(&id);
        assert_eq!(get_row(&ctx, &id).unwrap()["model_ref"], "a/m2");
        assert!(helper_scope(&ctx, "lead", Some("r"), Some("a/m2"), None, false).is_ok());
        assert!(seen.lk()[0].starts_with("PATCH /sessions/s1 {\"model\":\"a/m2\"}"));
        assert!(seen.lk()[1].starts_with("POST /sessions/s1/messages "));
    }

    #[tokio::test]
    async fn routed_switch_patches_session_model_and_asks_to_continue() {
        let ctx = routing_fixture();
        let (base, seen) = fake_hal().await;
        let id = new_id();
        fake_runtime(&id, base);
        resume_after_switch(&ctx, &id, "b/m1", "Provider A").await.unwrap();
        runtimes().lk().remove(&id);
        let seen = seen.lk().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].starts_with("PATCH /sessions/s1 ") && seen[0].contains("\"model\":\"b/m1\""), "{seen:?}");
        assert!(seen[1].starts_with("POST /sessions/s1/messages ") && seen[1].contains("Provider A hit its limit"), "{seen:?}");
    }

    #[tokio::test]
    async fn failed_routed_switch_keeps_old_model_and_no_cooldown() {
        let ctx = routing_fixture();
        set_routing(&ctx, &["b"]);
        let id = new_id();
        ctx.db.exec(
            "INSERT INTO agents(id,name,repo_id,model_ref,parent_id,strict,state,route_reason,created_at,last_active_at)
             VALUES(?1,?1,'r','a/m1','lead',0,'running','Same as parent',0,0)",
            [&id],
        ).unwrap();
        let (base, seen) = fake_hal().await;
        fake_runtime(&id, base);
        // The repo path does not exist, so the restart fails.
        assert!(routed_switch(&ctx, &id, "b/m1", "Switched: a hit its limit").await.is_err());
        runtimes().lk().remove(&id);
        let h = get_row(&ctx, &id).unwrap();
        assert_eq!(h["model_ref"], "a/m1");
        assert_eq!(h["route_reason"], "Same as parent");
        assert!(ctx.db.kv_get(&format!("routing.switched.{id}")).is_none());
        assert!(seen.lk().is_empty(), "no continue after a failed restart");
    }

    #[test]
    fn project_docs_prompt_loads_priority_files_caps_at_4kib_and_blocks_symlink_escapes() {
        let base = crate::ctx::test_dir("proj-docs");
        let repo = base.join("repo");
        let outside = base.join("outside.md");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(&outside, "SECRET_OUTSIDE_FILE").unwrap();

        // Priority: CLAUDE.md + AGENTS.md included (max 2), README.md omitted when agent docs exist.
        let big_claude = format!("Use cargo nextest.\n{}", "rule detail line\n".repeat(1400));
        std::fs::write(repo.join("CLAUDE.md"), &big_claude).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "Keep diffs focused and minimal.\n").unwrap();
        std::fs::write(repo.join("README.md"), "README_SHOULD_NOT_LOAD_AS_THIRD").unwrap();

        let prompt = project_docs_prompt(&repo).expect("should load CLAUDE.md and AGENTS.md");
        assert!(prompt.len() <= MAX_PROJECT_DOCS_BYTES, "len={}", prompt.len());
        assert!(prompt.contains("### CLAUDE.md"), "{prompt}");
        assert!(prompt.contains("Use cargo nextest."), "{prompt}");
        assert!(prompt.contains("### AGENTS.md"), "{prompt}");
        assert!(prompt.contains("Keep diffs focused and minimal."), "{prompt}");
        assert!(prompt.contains("... [truncated]"), "{prompt}");
        assert!(!prompt.contains("README_SHOULD_NOT_LOAD_AS_THIRD"), "{prompt}");

        // Duplicate content (e.g. identical AGENTS.md & CLAUDE.md) must only be loaded once,
        // and README.md must NOT be pulled in to steal CLAUDE.md's budget.
        let repo_dup = base.join("repo-dup");
        std::fs::create_dir_all(&repo_dup).unwrap();
        std::fs::write(repo_dup.join("CLAUDE.md"), "Shared repo instructions.\n").unwrap();
        std::fs::write(repo_dup.join("AGENTS.md"), "Shared repo instructions.\n").unwrap();
        std::fs::write(repo_dup.join("README.md"), "README_SHOULD_NOT_STEAL_BUDGET").unwrap();
        let dup_prompt = project_docs_prompt(&repo_dup).expect("should load deduplicated doc");
        assert!(dup_prompt.contains("### CLAUDE.md"), "{dup_prompt}");
        assert!(!dup_prompt.contains("### AGENTS.md"), "{dup_prompt}");
        assert!(!dup_prompt.contains("README_SHOULD_NOT_STEAL_BUDGET"), "{dup_prompt}");

        // Symlink escape outside repo AND symlink pointing to .env* inside repo must both be ignored.
        #[cfg(unix)]
        {
            let repo2 = base.join("repo-escape");
            std::fs::create_dir_all(&repo2).unwrap();
            std::fs::write(repo2.join(".env.local"), "SECRET_ENV_VALUE").unwrap();
            std::os::unix::fs::symlink(&outside, repo2.join("CLAUDE.md")).unwrap();
            std::os::unix::fs::symlink(repo2.join(".env.local"), repo2.join("AGENTS.md")).unwrap();
            std::fs::write(repo2.join("README.md"), "Safe repo readme.").unwrap();

            let escaped = project_docs_prompt(&repo2).expect("safe README should still load");
            assert!(escaped.contains("Safe repo readme."), "{escaped}");
            assert!(!escaped.contains("SECRET_OUTSIDE_FILE"), "{escaped}");
            assert!(!escaped.contains("SECRET_ENV_VALUE"), "{escaped}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn live_snapshot_warnings_are_quiet_and_expose_memory_summary() {
        let ctx = Ctx::test();
        ctx.db.kv_set("library.imported_at", "fixture").unwrap();
        crate::library::init(&ctx).unwrap();
        ctx.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('r1','r1','/tmp/r1',0)", []).unwrap();
        ctx.db
            .exec(
                "INSERT INTO agents(id,name,repo_id,model_ref,strict,state,created_at,last_active_at)
                 VALUES('std1','lion','r1','p/m',0,'waiting',0,0),('str1','owl','r1','p/m',1,'waiting',0,0)",
                [],
            )
            .unwrap();
        crate::library::memory_save(&ctx, "Global preference", "preference", None, "user").unwrap();
        crate::library::save_structured(
            &ctx,
            crate::library::SaveOpts {
                content: "Repo fact",
                category: "fact",
                scope: "repo:r1",
                source: "user",
                trust_tier: "user_direct",
                fact_key: None,
                supersedes_id: None,
                source_event_id: None,
                provenance: None,
            },
        )
        .unwrap();
        crate::library::working_note_set(&ctx, "repo:r1", "Req", "", "", "", None, "user").unwrap();

        let mut snap = LiveSnapshot::capture(&ctx);
        // Simulate fresh agent below new Cold KV cache threshold (reqs=3, inp=15k, hit=20)
        // plus benign same_file clash and high-signal same_symbol clash.
        snap.stats.insert(
            "lion".into(),
            json!({ "cache_requests": 3, "cache_input_tokens": 15_000, "cache_hit_pct": 20, "guard_alerts": 0, "rate_limits": 0 }),
        );
        snap.stats.insert(
            "owl".into(),
            json!({ "cache_requests": 4, "cache_input_tokens": 25_000, "cache_hit_pct": 10, "guard_alerts": 0, "rate_limits": 0 }),
        );
        snap.clashes = vec![
            json!({ "a": "lion", "b": "fox", "severity": "same_file", "detail": ["src/a.rs"] }),
            json!({ "a": "lion", "b": "bear", "severity": "same_symbol", "detail": ["src/a.rs: foo"] }),
            json!({ "a": "owl", "b": "fox", "severity": "dependent", "detail": ["src/b.rs: bar"] }),
        ];

        let std_row = with_live_snapshot(&snap, get_row(&ctx, "std1").unwrap());
        let str_row = with_live_snapshot(&snap, get_row(&ctx, "str1").unwrap());

        // Memory summary: Standard gets repo+global active count & working note; Strict always 0 / false.
        assert_eq!(std_row["memory_count"], 2);
        assert_eq!(std_row["has_working_note"], true);
        assert_eq!(str_row["memory_count"], 0);
        assert_eq!(str_row["has_working_note"], false);

        // Waiting pill removed; fresh KV cache not warned; only same_symbol clash warned (not same_file).
        let std_w = std_row["warnings"].as_array().unwrap();
        assert!(!std_w.iter().any(|w| w["kind"] == "waiting"), "{std_w:?}");
        assert!(!std_w.iter().any(|w| w["kind"] == "kv_cache"), "{std_w:?}");
        assert_eq!(std_w.len(), 1, "{std_w:?}");
        assert_eq!(std_w[0]["kind"], "clash");
        assert_eq!(std_w[0]["severity"], "med");
        assert!(std_w[0]["text"].as_str().unwrap().contains("Same symbol overlap"));

        // Owl exceeds new Cold KV cache threshold (reqs>=4, inp>=20k, hit<15) and has dependent clash.
        let str_w = str_row["warnings"].as_array().unwrap();
        assert!(!str_w.iter().any(|w| w["kind"] == "waiting"), "{str_w:?}");
        assert!(str_w.iter().any(|w| w["kind"] == "kv_cache"), "{str_w:?}");
        assert!(!str_w.iter().any(|w| w["kind"] == "clash"), "{str_w:?}");

        let _ = std::fs::remove_dir_all(ctx.data_dir.parent().unwrap());
    }
}
