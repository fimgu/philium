//! Philium's agent tools, served over MCP (Streamable HTTP, JSON responses)
//! on a loopback port. Each agent's HAL connects with its own bearer token, so
//! every call is attributed to exactly one agent (SPEC 8).
//!
//! Tools (model-visible as `mcp_philium_<name>`):
//!   board_list, board_get, board_create, board_claim, board_update, board_submit,
//!   mail_send, mail_read, agent_spawn, agent_status, agent_stop,
//!   shell_run, shell_read, shell_write, shell_kill,
//!   browser_open, browser_snapshot, playbook_get, resource_register
//!
//! rpc: status {} -> {url, agents_connected}

use crate::ctx::LockExt;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::ctx::Ctx;

fn tokens() -> &'static Mutex<HashMap<String, String>> {
    static T: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// New MCP bearer token for an agent (replaces any previous one).
pub fn issue_token(agent_id: &str) -> String {
    revoke(agent_id);
    let t = crate::hal::random_token();
    tokens().lk().insert(t.clone(), agent_id.to_string());
    t
}

pub fn revoke(agent_id: &str) {
    tokens().lk().retain(|_, a| a != agent_id);
}

fn who(headers: &HeaderMap) -> Option<String> {
    let presented = headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")?;
    let map = tokens().lk();
    map.iter()
        .find(|(t, _)| {
            t.len() == presented.len() && t.bytes().zip(presented.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
        })
        .map(|(_, a)| a.clone())
}

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let url = format!("http://{}/mcp", listener.local_addr().map_err(|e| e.to_string())?);
    let _ = ctx.mcp_url.set(url);
    let app = router(ctx.clone());
    tauri::async_runtime::spawn(async move {
        let l = tokio::net::TcpListener::from_std(listener).expect("mcp listener");
        if let Err(e) = axum::serve(l, app).await {
            eprintln!("philium: mcp stopped: {e}");
        }
    });
    Ok(())
}

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/mcp", post(handle).get(|| async { StatusCode::METHOD_NOT_ALLOWED }).delete(|| async { StatusCode::OK }))
        .with_state(ctx)
}

async fn handle(State(ctx): State<Arc<Ctx>>, headers: HeaderMap, Json(req): Json<Value>) -> Response {
    // Host header check blocks DNS rebinding from a browser page.
    let host = headers.get("host").and_then(|h| h.to_str().ok()).unwrap_or("");
    if !(host.starts_with("127.0.0.1:") || host.starts_with("localhost:")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(agent) = who(&headers) else {
        return (StatusCode::UNAUTHORIZED, "bad token").into_response();
    };
    if let Value::Array(batch) = req {
        let mut out = vec![];
        for r in batch {
            if let Some(v) = dispatch(&ctx, &agent, r).await {
                out.push(v);
            }
        }
        return Json(Value::Array(out)).into_response();
    }
    match dispatch(&ctx, &agent, req).await {
        Some(v) => Json(v).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// One JSON-RPC message. Notifications (no id) return None.
pub async fn dispatch(ctx: &Arc<Ctx>, agent: &str, req: Value) -> Option<Value> {
    let id = req.get("id").cloned()?;
    let method = req["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or(crate::pins::MCP_PROTOCOL_VERSION),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "philium", "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_list() })),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("").to_string();
            let args = req["params"]["arguments"].clone();
            let args = if args.is_null() { json!({}) } else { args };
            ctx.log_event("tool_call", Some(agent), &json!({ "tool": name }));
            let _ = ctx.db.exec(
                "UPDATE agents SET last_active_at=?2 WHERE id=?1",
                rusqlite::params![agent, crate::db::now()],
            );
            let r = call_tool(ctx, agent, &name, args.clone()).await;
            let res = match r {
                Ok(v) if v.get("__mcp_content").is_some() => {
                    json!({ "content": v["__mcp_content"].clone(), "isError": false })
                }
                Ok(v) => {
                    let text = match v {
                        Value::String(s) => s,
                        v => serde_json::to_string_pretty(&v).unwrap_or_default(),
                    };
                    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
                }
                Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
            };
            Ok(res)
        }
        _ => Err(json!({ "code": -32601, "message": format!("method not found: {method}") })),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    })
}

pub(crate) fn t(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({ "name": name, "description": desc,
            "inputSchema": { "type": "object", "properties": props, "required": required } })
}

pub fn tool_list() -> Vec<Value> {
    let s = json!({ "type": "string" });
    let i = json!({ "type": "integer" });
    let b = json!({ "type": "boolean" });
    vec![
        t("board_list", "List tasks in your registered workspace, or in a granted external repo (`repo`, requires `context` scope). Filter by status, owner name or q (text).",
          json!({ "status": s, "owner": s, "q": s, "repo": s }), &[]),
        t("board_get", "Read one workspace task's description, owner, status and playbook step.", json!({ "id": s }), &["id"]),
        t("board_create", "Add a task to the master board.",
          json!({ "title": s, "detail": s, "priority": { "type": "string", "enum": ["low", "normal", "high", "urgent"] },
                  "depends_on": { "type": "array", "items": s }, "playbook": s }), &["title"]),
        t("board_claim", "Claim a task with an exclusive lease, or renew your lease (heartbeat). Only open tasks whose dependencies are done can be claimed.",
          json!({ "id": s, "lease_secs": i }), &["id"]),
        t("board_update", "Update a task you own: note progress, change status, set the current playbook step or PR URL.",
          json!({ "id": s, "status": s, "note": s, "step": s, "pr_url": s, "detail": s }), &["id"]),
        t("board_submit", "Submit a claimed task for review with a summary, the PR URL and `verified`: what you actually ran or checked and the result. Without a PR URL or `verified` the task is flagged as needing attention. Playbook checks run.",
          json!({ "id": s, "summary": s, "pr_url": s, "verified": s }), &["id", "summary"]),
        t("mail_send", "Message a named agent in your workspace (same model and trust level, or your own Standard helper family: lead, helpers and their siblings), a Standard agent in another repo you hold a `communicate` grant for, or \"you\" for the human. No broadcasts.",
          json!({ "to": s, "body": s }), &["to", "body"]),
        t("mail_read", "Read your inbox (marks messages read). To wait for helpers, pass `wait_s` (max 300): it returns as soon as unread mail arrives or the time passes. Use it instead of sleeping with other tools.", json!({ "unread_only": b, "wait_s": i }), &[]),
        t("agent_spawn", "Start a helper agent. It gets its own worktree of the same repo and its own session.",
          json!({ "name": s, "brief": s, "model": s, "role": s, "task_id": s,
                  "job": { "type": "string", "enum": ["explore", "code", "verify"], "description": "explore: search, read, run tests. code: write code (default). verify: confirm another agent's finding (default for reviewer/verifier roles). Philium may pick the helper's model from it." } }), &["brief"]),
        t("helper_models", "Models you may give a helper in agent_spawn, with each provider's current usage and whether it is busy, plus who picks in this workspace (you, the workspace rules, or nobody). Disabled and untrusted providers never appear.", json!({}), &[]),
        t("plan_update", "Publish your plan so the person (and your lead) can see where you are. Send the whole plan each time: `intent` is one line with the end goal; `phases` are ordered, each with `name` and `items` of `{text, status}` where status is pending, active, done or blocked. Returns the summary shown on your card.",
          json!({ "intent": s, "phases": { "type": "array", "items": { "type": "object", "properties": {
              "name": s, "items": { "type": "array", "items": { "type": "object", "properties": {
                  "text": s, "status": { "type": "string", "enum": ["pending", "active", "done", "blocked"] } }, "required": ["text"] } } }, "required": ["items"] } } }), &["intent", "phases"]),
        t("agent_status", "Status of workspace agents, or agents in a granted external repo (`repo`, requires `communicate` scope), or one by name.", json!({ "name": s, "repo": s }), &[]),
        t("agent_stop", "Stop a helper agent you spawned.", json!({ "name": s }), &["name"]),
        t("shell_run", "Run a command in your persistent interactive shell (bash), visible live to the human. State carries over (cd, exports, venvs). Waits at most 30 seconds, or timeout_secs if shorter, then returns terminal, running, finished, output and exit_code. A running response is NOT failure: do not retry the command. Poll shell_read with the terminal id and wait_s: 60 until finished, and check exit_code. Pass shell to use another shell. Use background=true for builds, test suites, dev servers and watchers to return a terminal id immediately.",
          json!({ "command": s, "cwd": s, "timeout_secs": i, "background": b, "title": s, "shell": s }), &["command"]),
        t("shell_open", "Open another persistent shell by name (for example \"dev\" or \"tests\") when your main shell is busy or you want a separate session. Use the name with shell_run's shell argument. Returns the terminal id.",
          json!({ "name": s }), &["name"]),
        t("shell_list", "Your terminals: shells and background commands, with state.", json!({}), &[]),
        t("shell_read", "Recent terminal output plus running, finished and exit_code. For persistent shells, these describe the command, not the shell process. finished=null means no pending command result. Poll a running command instead of launching it again, and pass wait_s (max 120) so the call waits for new output or the command to finish instead of returning the same thing. A finished command with nonzero exit_code failed.", json!({ "id": s, "max_bytes": i, "wait_s": i }), &["id"]),
        t("shell_write", "Send input to one of your terminals (include \\n to press Enter).", json!({ "id": s, "data": s }), &["id", "data"]),
        t("shell_kill", "Stop one of your terminals.", json!({ "id": s }), &["id"]),
        t("playbook_get", "The standard steps and checks for a job: commit, open_pr, test_pr, review_pr, docs, release, teardown.",
          json!({ "job": s }), &["job"]),
        t("skill_list", "Your skills (reusable procedures like review-pr, make-plan, babysit): name and when to use each.", json!({}), &[]),
        t("skill_get", "Read a listed skill (built-in review-pr, or imported skills in Standard mode).", json!({ "name": s }), &["name"]),
        t("access_request", "Request human approval to access an external repository, folder, or file (read-only by default). `target` may be a repo name/id, a path, or a description for the person to pick. `scopes`: array of `read`, `code` (repo), `context` (repo, Standard only), `communicate` (repo, Standard only), or `write` (non-repo folder only, explicit opt-in). Waits inline for approval and returns `{status, grant}`.",
          json!({ "target": s, "kind": { "type": "string", "enum": ["repo", "folder", "file"] }, "scopes": { "type": "array", "items": s }, "reason": s }), &["target", "reason"]),
        t("access_list", "List your active external access grants (id, target, kind, scopes, lifetime).", json!({}), &[]),
        t("fs_list", "List files and directories inside an approved external folder or repo (`grant_id` or granted repo name).",
          json!({ "grant_id": s, "path": s, "glob": s, "depth": i, "limit": i }), &["grant_id"]),
        t("fs_search", "Search text and filenames inside an approved external folder or repo (`grant_id` or granted repo name).",
          json!({ "grant_id": s, "query": s, "glob": s, "case_sensitive": b, "max_results": i }), &["grant_id", "query"]),
        t("fs_read", "Read any file inside an approved external folder, file, or repo (`grant_id` or granted repo name). Supports bounded text/code/markdown/JSON/CSV, images (native image block), PDFs (extracted text), Office/RTF docs, SVG, and binary metadata.",
          json!({ "grant_id": s, "path": s, "start_line": i, "end_line": i, "max_bytes": i }), &["grant_id"]),
        t("fs_write", "Write a file inside an approved external non-repo folder when the human explicitly granted `write` scope.",
          json!({ "grant_id": s, "path": s, "content": s, "append": b }), &["grant_id", "path", "content"]),
        t("pr_checklist", "Hands-off PR review: the checklist for the review belonging to your lead tree, plus the current verdict.", json!({}), &[]),
        t("pr_checklist_add", "Hands-off PR review, orchestrator only: add risk items you found reading the diff. 1 to 40, riskiest first, each {title, detail, path?, line?}.",
          json!({ "items": { "type": "array", "items": { "type": "object" } } }), &["items"]),
        t("pr_item_result", "Hands-off PR review: record the outcome of one checklist item. Status follows the item kind, whoever wrote it. For a risk/claim/ci/note item, status is pass, fail, not_applicable (a duplicate: evidence \"same as <id>\") or blocked. For a comment/review/thread item (human or bot), status is addressed, not_addressed, outdated, not_applicable or blocked; a fix counts only if it is on the head and covers the same trigger. evidence is the exact commands you ran and what they showed, on which commit; for blocked, exactly what credential, environment or decision is needed. On pass/fail/addressed/not_addressed, basis is required: runtime (you ran it), source_trace (you read the code path), or runtime_and_source. A fail needs severity (0-5: 0/1 block) and origin (introduced, pre_existing, or unverified, found by running the same check on base and head).",
          json!({ "id": s, "status": s, "evidence": s, "basis": { "type": "string", "enum": ["runtime", "source_trace", "runtime_and_source"] }, "severity": { "type": "integer", "minimum": 0, "maximum": 5 }, "origin": { "type": "string", "enum": ["introduced", "pre_existing", "unverified"] }, "path": s, "line": i }), &["id", "status", "evidence"]),
        t("pr_item_verify", "Hands-off PR review: independently verify an item awaiting verification (verify=needed). You must not be the agent that recorded it. verdict is confirm (keeps the result; your severity/origin win if sent) or refute (reopens the item for redo with your evidence).",
          json!({ "id": s, "verdict": { "type": "string", "enum": ["confirm", "refute"] }, "evidence": s, "severity": i, "origin": s }), &["id", "verdict", "evidence"]),
        t("pr_review_submit", "Hands-off PR review, orchestrator only: submit the finished review. Philium recomputes the verdict and, unless pending or needs_you, posts Approve/Request changes to GitHub itself. On the person's own PR it never posts by itself; the person may publish it as a comment.",
          json!({ "summary": s }), &["summary"]),
        t("resource_register", "Declare something you created outside Philium's tools (container, process, temp dir) so it is cleaned up with you. Use kind_cluster for managed clusters.",
          json!({ "kind": s, "handle": s, "note": s }), &["kind", "handle"]),
        t("kind_cluster", "Manage an isolated Kubernetes-in-Docker (kind) test cluster scoped to your agent (`philium-<agent>-<suffix>`), pre-registered in Philium's Reaper and wired to your isolated KUBECONFIG and port block. action: create | list | delete.",
          json!({ "action": s, "suffix": s, "cluster": s }), &["action"]),
    ].into_iter().chain(crate::browser::mcp_tools()).chain(crate::web::mcp_tools()).collect()
}

fn arg<'a>(a: &'a Value, k: &str) -> Result<&'a str, String> {
    a[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("missing `{k}`"))
}

/// Severity as 1 or "P1": models send both.
fn severity_arg(a: &Value) -> Option<i64> {
    a["severity"].as_i64().or_else(|| a["severity"].as_str().and_then(|s| s.trim().trim_start_matches(['P', 'p']).parse().ok()))
}

fn agent_row(ctx: &Ctx, agent: &str) -> Result<Value, String> {
    crate::agents::get_row(ctx, agent).ok_or_else(|| "unknown agent".to_string())
}

/// Terminal ids an agent may touch: only its own.
fn own_terminal(ctx: &Ctx, agent: &str, id: &str) -> Result<(), String> {
    let rows = ctx.db.query("SELECT agent_id FROM terminals WHERE id=?1", [id])?;
    match rows.first() {
        Some(r) if r["agent_id"].as_str() == Some(agent) => Ok(()),
        Some(_) => Err("that terminal belongs to someone else".into()),
        None => Err("no such terminal".into()),
    }
}

/// Keep tool output small: head + tail of long text.
pub fn trim_output(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let head = max / 4;
    let tail = max - head;
    let cut = |i: usize| (0..=i).rev().find(|j| s.is_char_boundary(*j)).unwrap_or(0);
    let h = &s[..cut(head)];
    let t = &s[cut(s.len() - tail)..];
    format!("{h}\n... [{} bytes omitted] ...\n{t}", s.len() - h.len() - t.len())
}

/// Resolve a requested cwd inside the agent's workspace.
fn inside(base: &PathBuf, rel: Option<&str>) -> Result<PathBuf, String> {
    let Some(r) = rel.filter(|r| !r.is_empty()) else { return Ok(base.clone()) };
    let p = if r.starts_with('/') { PathBuf::from(r) } else { base.join(r) };
    let canon = p.canonicalize().map_err(|e| format!("cwd {r}: {e}"))?;
    let b = base.canonicalize().map_err(|e| e.to_string())?;
    if !canon.starts_with(&b) {
        return Err("cwd must be inside your workspace".into());
    }
    Ok(canon)
}

pub async fn call_tool(ctx: &Arc<Ctx>, agent: &str, name: &str, a: Value) -> Result<Value, String> {
    let row = agent_row(ctx, agent)?;
    let me = row["name"].as_str().unwrap_or("agent").to_string();
    let repo = || row["repo_id"].as_str().filter(|id| crate::workspace::repo(ctx,id).is_some()).ok_or("Registered workspace required");
    let task_here = |id: &str| -> Result<(),String> {
        if ctx.db.query("SELECT id FROM tasks WHERE repo_id=?1 AND id=?2", [repo()?,id])?.is_empty() {return Err("Task unavailable in this workspace".into());}
        Ok(())
    };
    if matches!(name,"board_get"|"board_claim"|"board_update"|"board_submit") { task_here(arg(&a,"id")?)?; }
    match name {
        "board_list" => {
            if let Some(ext) = a["repo"].as_str().or_else(|| a["grant_id"].as_str()).filter(|s| !s.trim().is_empty()) {
                let g = crate::access::resolve_grant(ctx, agent, ext, "context", false)?;
                let rid = g.target_repo_id.as_deref().ok_or("External grant is not a registered repository")?;
                ctx.log_event("access_context_read", Some(agent), &json!({ "grant_id": g.id, "tool": "board_list", "target": g.label }));
                let rows = ctx.db.query("SELECT id,title,detail,status,priority,owner FROM tasks WHERE repo_id=?1 AND board_cleared=0 AND (?2 IS NULL OR status=?2) AND (?3 IS NULL OR owner=?3) AND instr(lower(title||' '||detail),lower(?4))>0 ORDER BY created_at DESC LIMIT 100", rusqlite::params![rid,a["status"].as_str(),a["owner"].as_str(),a["q"].as_str().unwrap_or("")])?;
                return Ok(json!({ "external_repo": g.label, "read_only": true, "tasks": rows }));
            }
            Ok(json!(ctx.db.query("SELECT id,title,detail,status,priority,owner FROM tasks WHERE repo_id=?1 AND board_cleared=0 AND (?2 IS NULL OR status=?2) AND (?3 IS NULL OR owner=?3) AND instr(lower(title||' '||detail),lower(?4))>0 ORDER BY created_at DESC LIMIT 100", rusqlite::params![repo()?,a["status"].as_str(),a["owner"].as_str(),a["q"].as_str().unwrap_or("")])?))
        }
        "board_get" => Ok(ctx.db.query("SELECT id,title,detail,status,priority,owner,playbook,step FROM tasks WHERE repo_id=?1 AND id=?2",[repo()?,arg(&a,"id")?])?.into_iter().next().ok_or("Task unavailable")?),
        "board_create" => {
            let deps: Vec<String> = a["depends_on"]
                .as_array()
                .map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            for dep in &deps { task_here(dep)?; }
            crate::board::create(
                ctx,
                &me,
                arg(&a, "title")?,
                a["detail"].as_str().unwrap_or(""),
                a["priority"].as_str(),
                Some(repo()?),
                &deps,
                a["playbook"].as_str(),
            ).map(|r| json!({"id":r["id"],"status":r["status"]}))
        }
        "board_claim" => {
            let r = crate::board::claim(ctx, agent, arg(&a, "id")?, a["lease_secs"].as_i64().unwrap_or(900).clamp(60, 7200))?;
            let _ = ctx.db.exec("UPDATE agents SET task_id=?2 WHERE id=?1", rusqlite::params![agent, arg(&a, "id")?]);
            ctx.emit("agents:changed", json!({ "id": agent }));
            Ok(json!({"id":r["id"],"status":r["status"]}))
        }
        "board_update" => {
            let mut patch = a.clone();
            if let Some(o) = patch.as_object_mut() {
                o.remove("id");
            }
            crate::board::update(ctx, agent, arg(&a, "id")?, &patch).map(|r| json!({"id":r["id"],"status":r["status"]}))
        }
        "board_submit" => {
            let r = crate::board::submit_verified(ctx, agent, arg(&a, "id")?, arg(&a, "summary")?, a["pr_url"].as_str(), a["verified"].as_str())?;
            let mut out = json!({"id": r["id"], "status": r["status"]});
            if !r["needs_attention"].is_null() {
                out["needs_attention"] = r["needs_attention"].clone();
            }
            if row["strict"].as_i64() != Some(1) {
                if let Some(rems) = r.get("reminders").filter(|v| v.as_array().is_some_and(|arr| !arr.is_empty())) {
                    out["reminders"] = rems.clone();
                }
            }
            Ok(out)
        }
        "mail_send" => {
            let to = arg(&a, "to")?;
            if to != "you" {
                if to == "all" {
                    return Err("Choose a direct recipient in the same workspace and model scope".into());
                }
                let same_scope = !ctx.db.query(
                    "SELECT id FROM agents WHERE name=?1 AND repo_id=?2 AND model_ref=?3 AND strict=?4",
                    rusqlite::params![to, repo()?, row["model_ref"].as_str(), row["strict"].as_i64()],
                )?.is_empty() || crate::board::same_helper_family(ctx, &me, to);
                if !same_scope {
                    let cross_ok = if row["strict"].as_i64() != Some(1) {
                        ctx.db
                            .query("SELECT repo_id, strict FROM agents WHERE name=?1", [to])?
                            .into_iter()
                            .next()
                            .filter(|r| r["strict"].as_i64() != Some(1))
                            .and_then(|r| r["repo_id"].as_str().map(str::to_string))
                            .is_some_and(|target_repo| crate::access::can_communicate(ctx, agent, &target_repo))
                    } else {
                        false
                    };
                    if !cross_ok {
                        return Err("Choose a direct recipient in the same workspace and model scope, or request a `communicate` grant for the target repo".into());
                    }
                    ctx.log_event("access_communicate", Some(agent), &json!({ "to": to }));
                }
            }
            crate::board::send(ctx, &me, to, arg(&a, "body")?)
        }
        "mail_read" => {
            let unread = a["unread_only"].as_bool().unwrap_or(true);
            let wait = a["wait_s"].as_u64().unwrap_or(0).min(300);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
            loop {
                let rows = crate::board::agent_inbox(ctx, agent, &me, unread)?;
                let empty = rows.as_array().is_none_or(|r| r.is_empty());
                if !empty || std::time::Instant::now() >= deadline {
                    break Ok(rows);
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
        "agent_spawn" => {
            let strict = row["strict"].as_i64() == Some(1);
            let role = a["role"].as_str().map(str::to_string).or(Some("helper".into()));
            let job = crate::routing::Job::infer(a["job"].as_str(), role.as_deref())?;
            let parent_model = row["model_ref"].as_str().unwrap_or_default().to_string();
            let explicit = a["model"].as_str().filter(|m| !m.is_empty());
            // Routing (docs/helper-routing.md) picks the model unless the parent is Strict.
            let (model, route_reason) = if strict {
                (explicit.map(str::to_string).or(Some(parent_model.clone())), None)
            } else {
                let (m, reason) = crate::routing::route_for_spawn(ctx, row["repo_id"].as_str(), &parent_model, job, explicit)?;
                (Some(m), reason)
            };
            // A Strict agent's helpers stay on the same untrusted provider, Strict too.
            if strict {
                let mine = row["model_ref"].as_str().unwrap_or("").split('/').next().unwrap_or("").to_string();
                if model.as_deref().and_then(|m| m.split('/').next()) != Some(mine.as_str()) {
                    return Err("Strict agents can only spawn helpers on their own provider".into());
                }
            }
            let r = crate::agents::spawn(
                ctx,
                crate::agents::SpawnReq {
                    name: a["name"].as_str().map(str::to_string),
                    role,
                    model,
                    repo_id: row["repo_id"].as_str().map(str::to_string),
                    task_id: a["task_id"].as_str().map(str::to_string),
                    brief: Some(format!("{}\n\n(Spawned by {me}. Report back with mail_send to {me}.)", arg(&a, "brief")?)),
                    parent_id: Some(agent.to_string()),
                    strict,
                    base: None,
                    route_reason: route_reason.clone(),
                },
            )?;
            if let Some(id) = r["id"].as_str() {
                let _ = ctx.db.kv_set(&format!("agent.job.{id}"), job.as_str());
            }
            Ok(json!({ "name": r["name"], "id": r["id"], "state": r["state"], "model": r["model_ref"], "route_reason": route_reason }))
        }
        "agent_status" => {
            let target_repo = if let Some(ext) = a["repo"].as_str().or_else(|| a["grant_id"].as_str()).filter(|s| !s.trim().is_empty()) {
                let g = crate::access::resolve_grant(ctx, agent, ext, "communicate", false)?;
                g.target_repo_id.ok_or("External grant is not a registered repository")?
            } else {
                repo()?.to_string()
            };
            let all = json!(ctx.db.query("SELECT a.id,a.name,a.state,a.role,a.model_ref,t.title AS task_title,w.branch FROM agents a LEFT JOIN tasks t ON t.id=a.task_id AND t.repo_id=a.repo_id LEFT JOIN worktrees w ON w.agent_id=a.id AND w.repo_id=a.repo_id AND w.state='active' WHERE a.repo_id=?1 ORDER BY a.name",[&target_repo])?);
            let pick = |r: &Value| {
                let plan = crate::agents::plan_summary(&crate::agents::get_work_plan(ctx, r["id"].as_str().unwrap_or_default()));
                json!({
                    "name": r["name"],
                    "state": r["state"],
                    "intent": plan["intent"],
                    "current": plan["current"]["text"],
                    "plan_done": plan["done"],
                    "plan_total": plan["total"],
                    "role": r["role"],
                    "model": r["model_ref"],
                    "task": r["task_title"],
                    "branch": r["branch"],
                })
            };
            match a["name"].as_str() {
                Some(n) => all
                    .as_array()
                    .and_then(|v| v.iter().find(|r| r["name"] == n).map(pick))
                    .ok_or_else(|| format!("no agent named {n}")),
                None => Ok(Value::Array(all.as_array().map(|v| v.iter().map(pick).collect()).unwrap_or_default())),
            }
        }
        "plan_update" => crate::agents::set_work_plan(ctx, agent, &a),
        "helper_models" => crate::routing::options(ctx, row["repo_id"].as_str(), row["model_ref"].as_str().unwrap_or_default(), row["strict"].as_i64() == Some(1)),
        "agent_stop" => {
            let target = crate::agents::get_row(ctx, arg(&a, "name")?).ok_or("no such agent")?;
            if target["parent_id"].as_str() != Some(agent) {
                return Err("you can only stop helpers you spawned".into());
            }
            crate::agents::stop(ctx, target["id"].as_str().unwrap_or_default(), "stopped");
            Ok(json!("stopped"))
        }
        "shell_run" => shell_run(ctx, agent, &me, &a).await,
        "shell_open" => {
            let name = crate::agentshell::shell_name(a["name"].as_str())?;
            let id = crate::agentshell::open(ctx, agent, &name).await?;
            Ok(json!({ "shell": name, "terminal": id }))
        }
        "shell_list" => Ok(json!(ctx.db.query(
            "SELECT id,title,state,exit_code,created_at FROM terminals WHERE agent_id=?1 ORDER BY created_at DESC LIMIT 50",
            [agent],
        )?)),
        "shell_read" => {
            let id = arg(&a, "id")?;
            own_terminal(ctx, agent, id)?;
            let max = a["max_bytes"].as_u64().unwrap_or(8192).min(65536) as usize;
            // wait_s: block until the output changes or the command stops running, so
            // polling a slow command never repeats an identical call.
            let wait = a["wait_s"].as_u64().unwrap_or(0).min(120);
            let before = crate::terminals::snapshot(ctx, id, max).unwrap_or_default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
            while std::time::Instant::now() < deadline {
                let running = crate::agentshell::command_status(ctx, agent, id)
                    .map(|s| s["running"].as_bool() == Some(true))
                    .unwrap_or_else(|| crate::terminals::alive(ctx, id));
                if !running || crate::terminals::snapshot(ctx, id, max).unwrap_or_default() != before { break; }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            let output = crate::terminals::snapshot(ctx, id, max).unwrap_or_default();
            let mut status = crate::agentshell::command_status(ctx, agent, id).unwrap_or_else(|| {
                let row = ctx.db.query("SELECT state,exit_code FROM terminals WHERE id=?1", [id])
                    .ok().and_then(|rows| rows.into_iter().next()).unwrap_or(json!({}));
                let running = crate::terminals::alive(ctx, id);
                json!({"state":row["state"], "running":running, "finished":!running && row["exit_code"].is_number(), "exit_code":row["exit_code"]})
            });
            status["terminal"] = json!(id);
            status["output"] = json!(output);
            Ok(status)
        }
        "shell_write" => {
            let id = arg(&a, "id")?;
            own_terminal(ctx, agent, id)?;
            crate::terminals::write(ctx, id, arg(&a, "data")?.as_bytes())?;
            Ok(json!("ok"))
        }
        "shell_kill" => {
            let id = arg(&a, "id")?;
            own_terminal(ctx, agent, id)?;
            crate::terminals::kill(ctx, id)?;
            Ok(json!("killed"))
        }
        n if n.starts_with("browser_") => {
            crate::browser::mcp_call(ctx, agent, &me, row["strict"].as_i64() == Some(1), n, a).await
        }
        "web_fetch" | "web_search" => crate::web::mcp_call(ctx, row["strict"].as_i64() == Some(1), name, a).await,
        // --- generalized external access tools ---
        "access_request" => {
            let target = arg(&a, "target")?;
            let reason = arg(&a, "reason")?;
            let kind = a["kind"].as_str().filter(|s| !s.trim().is_empty());
            let scopes: Vec<String> = a["scopes"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            crate::access::request_access(ctx, agent, target, kind, scopes, reason, 600).await
        }
        "access_list" => Ok(json!(crate::access::list_active_grants(ctx, agent)?)),
        "fs_list" => {
            let gid = arg(&a, "grant_id")?;
            let g = crate::access::resolve_grant(ctx, agent, gid, "read", false)?;
            ctx.log_event("access_fs_list", Some(agent), &json!({ "grant_id": g.id, "target": g.label, "path": a["path"] }));
            let root = g.target_path.clone();
            let single = g.target_kind == "file";
            let rel = a["path"].as_str().map(str::to_string);
            let glob = a["glob"].as_str().map(str::to_string);
            let depth = a["depth"].as_u64().unwrap_or(2) as usize;
            let limit = a["limit"].as_u64().unwrap_or(200) as usize;
            tokio::task::spawn_blocking(move || crate::access_fs::fs_list(&root, single, rel.as_deref(), glob.as_deref(), depth, limit))
                .await
                .map_err(|e| e.to_string())?
        }
        "fs_search" => {
            let gid = arg(&a, "grant_id")?;
            let query = arg(&a, "query")?.to_string();
            let g = crate::access::resolve_grant(ctx, agent, gid, "read", false)?;
            ctx.log_event("access_fs_search", Some(agent), &json!({ "grant_id": g.id, "target": g.label }));
            let root = g.target_path.clone();
            let single = g.target_kind == "file";
            let glob = a["glob"].as_str().map(str::to_string);
            let case_sensitive = a["case_sensitive"].as_bool().unwrap_or(false);
            let max_results = a["max_results"].as_u64().unwrap_or(50) as usize;
            tokio::task::spawn_blocking(move || crate::access_fs::fs_search(&root, single, &query, glob.as_deref(), case_sensitive, max_results))
                .await
                .map_err(|e| e.to_string())?
        }
        "fs_read" => {
            let gid = arg(&a, "grant_id")?;
            let g = crate::access::resolve_grant(ctx, agent, gid, "read", true)?;
            ctx.log_event("access_fs_read", Some(agent), &json!({ "grant_id": g.id, "target": g.label, "path": a["path"] }));
            let root = g.target_path.clone();
            let single = g.target_kind == "file";
            let label = g.label.clone();
            let rel = a["path"].as_str().map(str::to_string);
            let start_line = a["start_line"].as_u64().map(|n| n as usize);
            let end_line = a["end_line"].as_u64().map(|n| n as usize);
            let max_bytes = a["max_bytes"].as_u64().map(|n| n as usize);
            tokio::task::spawn_blocking(move || crate::access_fs::fs_read(&root, single, &label, rel.as_deref(), start_line, end_line, max_bytes))
                .await
                .map_err(|e| e.to_string())?
        }
        "fs_write" => {
            let gid = arg(&a, "grant_id")?;
            let path = arg(&a, "path")?.to_string();
            let content = a["content"].as_str().ok_or("missing `content`")?.to_string();
            let append = a["append"].as_bool().unwrap_or(false);
            let g = crate::access::resolve_grant(ctx, agent, gid, "write", true)?;
            if g.target_kind == "repo" {
                return Err("Direct writes to external repositories are disabled; use `communicate` to ask an agent in that repo".into());
            }
            ctx.log_event("access_fs_write", Some(agent), &json!({ "grant_id": g.id, "target": g.label, "path": path }));
            let root = g.target_path.clone();
            let single = g.target_kind == "file";
            tokio::task::spawn_blocking(move || crate::access_fs::fs_write(&root, single, &path, &content, append))
                .await
                .map_err(|e| e.to_string())?
        }
        // --- end generalized external access tools ---
        "playbook_get" => {
            let repo = crate::agents::runtime(agent).map(|r| r.cwd.clone());
            crate::board::playbook(ctx, arg(&a, "job")?, repo.as_deref())
        }
        "skill_list" | "skill_get" => {
            let repo = row["repo_id"].as_str().ok_or("Skills require a registered workspace")?;
            if crate::workspace::repo(ctx, repo).is_none() { return Err("Workspace unavailable".into()); }
            let strict = row["strict"].as_i64() == Some(1);
            // Built-in review-pr is always authoritative and cannot be replaced by an imported skill.
            let builtin_review = json!({
                "name": "review-pr",
                "description": "Check a PR against its real workflow",
                "source": "Philium built-in",
                "policy_sha256": crate::board::review_policy_digest(),
            });
            let builtin_grill = json!({
                "name": "grill-me",
                "description": "Challenge the user's reasoning before acting on a plan",
                "source": "Philium built-in",
            });
            if name == "skill_list" {
                let mut list = vec![builtin_review, builtin_grill];
                if !strict {
                    if let Ok(Value::Array(imported)) = crate::library::skill_list(ctx) {
                        for item in imported {
                            if !matches!(item["name"].as_str(), Some("review-pr" | "grill-me")) {
                                list.push(item);
                            }
                        }
                    }
                }
                return Ok(Value::Array(list));
            }
            let requested = arg(&a, "name")?;
            if requested == "review-pr" {
                let mut result = builtin_review;
                result["body"] = json!(crate::board::REVIEW_POLICY);
                result["files"] = json!({});
                return Ok(result);
            }
            if requested == "grill-me" {
                let mut result = builtin_grill;
                result["body"] = json!(crate::board::GRILL_ME);
                result["files"] = json!({});
                return Ok(result);
            }
            if strict {
                return Err("Strict agents may only read built-in skills".into());
            }
            crate::library::skill_get(ctx, requested)
        }
        "pr_checklist" => crate::review::pr_review::pr_checklist(ctx, &row),
        "pr_checklist_add" => crate::review::pr_review::pr_checklist_add(ctx, &row, &a["items"]),
        "pr_item_result" => crate::review::pr_review::pr_item_result(ctx, &row, arg(&a, "id")?, arg(&a, "status")?, arg(&a, "evidence")?, severity_arg(&a), a["origin"].as_str(), a["path"].as_str(), a["line"].as_i64(), a["basis"].as_str()),
        "pr_item_verify" => crate::review::pr_review::pr_item_verify(ctx, &row, arg(&a, "id")?, arg(&a, "verdict")?, arg(&a, "evidence")?, severity_arg(&a), a["origin"].as_str()),
        "pr_review_submit" => crate::review::pr_review::pr_review_submit(ctx, &row, arg(&a, "summary")?).await,
        "resource_register" => {
            let kind = arg(&a, "kind")?;
            const KINDS: &[&str] =
                &["process", "container", "compose_project", "port", "tmpdir", "branch", "other"];
            if !KINDS.contains(&kind) {
                return Err(format!("kind must be one of {}", KINDS.join(", ")));
            }
            let id = crate::reaper::register(ctx, Some(agent), kind, arg(&a, "handle")?, json!({ "note": a["note"], "by": "agent" }));
            Ok(json!({ "resource_id": id }))
        }
        "kind_cluster" => match arg(&a, "action")? {
            "list" => crate::agents::call(ctx, "kind_list", json!({ "id": agent })).await,
            "create" | "delete" if row["strict"].as_i64() == Some(1) => Err("Strict agents cannot manage host kind clusters".into()),
            "create" => crate::agents::call(ctx, "kind_create", json!({ "id": agent, "suffix": a["suffix"] })).await,
            "delete" => crate::agents::call(ctx, "kind_delete", json!({ "id": agent, "cluster": arg(&a, "cluster")? })).await,
            other => Err(format!("unknown kind_cluster action `{other}` (use create, list, or delete)")),
        },
        _ => Err(format!("unknown tool {name}")),
    }
}

async fn shell_run(ctx: &Arc<Ctx>, agent: &str, me: &str, a: &Value) -> Result<Value, String> {
    let rt = crate::agents::runtime(agent).ok_or("agent not running")?;
    let command = arg(a, "command")?.to_string();
    let cwd = inside(&rt.cwd, a["cwd"].as_str())?;
    let timeout = a["timeout_secs"].as_u64().unwrap_or(120).clamp(1, 3600);
    if a["background"].as_bool() != Some(true) {
        let shell = crate::agentshell::shell_name(a["shell"].as_str())?;
        let dir = a["cwd"].as_str().filter(|s| !s.is_empty()).map(|_| cwd);
        return crate::agentshell::run(ctx, agent, &shell, &command, dir, std::time::Duration::from_secs(timeout)).await;
    }
    // Not a login shell: /etc/profile (path_helper) and ~/.profile reorder PATH and push Philium's
    // shims (go build slots, gh account) behind the real tools. rt.env already carries the login PATH.
    let argv = crate::sandbox::wrap_argv(rt.policy.as_ref(), vec!["/bin/sh".to_string(), "-c".to_string(), command.clone()]);
    let title = a["title"].as_str().map(str::to_string).unwrap_or_else(|| {
        let c: String = command.chars().take(40).collect();
        format!("{me}: {c}")
    });
    let id = crate::terminals::open(
        ctx,
        crate::terminals::Opts { title, command: Some(argv), cwd, env: rt.env.clone(), agent_id: Some(agent.to_string()) },
    )?;
    // Give fast failures (bad command, port in use) a moment to show up.
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let out = crate::terminals::snapshot(ctx, &id, 4096).unwrap_or_default();
    Ok(json!({ "terminal": id, "running": crate::terminals::alive(ctx, &id), "output": trim_output(&out, 4000) }))
}

pub async fn call(_ctx: &Arc<Ctx>, method: &str, _args: Value) -> Result<Value, String> {
    match method {
        "status" => Ok(json!({
            "url": _ctx.mcp_url.get(),
            "agents_connected": tokens().lk().len(),
        })),
        _ => Err(format!("unknown mcp.{method}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn protocol_and_auth() {
        let ctx = Ctx::test();
        ctx.db
            .exec("INSERT INTO agents(id,name,model_ref,created_at,last_active_at) VALUES('a1','lion','p/m',0,0)", [])
            .unwrap();
        let init = dispatch(&ctx, "a1", json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}))
            .await
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(dispatch(&ctx, "a1", json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await.is_none());
        let list = dispatch(&ctx, "a1", json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await.unwrap();
        let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"shell_run") && names.contains(&"board_claim") && names.contains(&"mail_send"));
        let bad = dispatch(&ctx, "a1", json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"nope"}})).await.unwrap();
        assert_eq!(bad["result"]["isError"], true);

        let t = issue_token("a1");
        let mut h = HeaderMap::new();
        h.insert("authorization", format!("Bearer {t}").parse().unwrap());
        assert_eq!(who(&h).as_deref(), Some("a1"));
        revoke("a1");
        assert_eq!(who(&h), None);
    }

    #[tokio::test]
    async fn routed_helper_family_mails_across_models() {
        let ctx = Ctx::test();
        crate::board::init(&ctx).unwrap();
        ctx.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('ra','ra','/x/ra',0)", []).unwrap();
        ctx.db.exec(
            "INSERT INTO agents(id,name,repo_id,model_ref,parent_id,strict,created_at,last_active_at) VALUES
             ('L','lead','ra','a/m',NULL,0,0,0),('H1','h1','ra','b/m','L',0,0,0),('H2','h2','ra','c/m','H1',0,0,0),
             ('P','peer','ra','b/m',NULL,0,0,0),('SL','slead','ra','u/m',NULL,1,0,0),('SH','shelp','ra','v/m','SL',1,0,0)",
            [],
        ).unwrap();
        let call = |agent: &'static str, to: &'static str| {
            let ctx = ctx.clone();
            async move {
                let r = dispatch(&ctx, agent, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mail_send","arguments":{"to":to,"body":format!("{agent}->{to}")}}})).await.unwrap();
                r["result"]["isError"] != true
            }
        };
        let read = |agent: &'static str| {
            let ctx = ctx.clone();
            async move {
                let r = dispatch(&ctx, agent, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mail_read","arguments":{"unread_only":false}}})).await.unwrap();
                r["result"]["content"][0]["text"].as_str().unwrap_or("").to_string()
            }
        };
        // Both directions within the family, including a grandchild sibling, despite different models.
        assert!(call("H1", "lead").await && call("L", "h1").await && call("H2", "h1").await && call("H2", "lead").await);
        assert!(read("L").await.contains("H1->lead") && read("L").await.contains("H2->lead"));
        assert!(read("H1").await.contains("L->h1") && read("H1").await.contains("H2->h1"));
        // Unrelated different-model peer still rejected.
        assert!(!call("H2", "peer").await && !call("peer", "lead").await);
        // Strict families keep the exact model rule.
        assert!(!call("SH", "slead").await && !call("SL", "shelp").await);
    }

    #[tokio::test]
    async fn skills_and_tools_respect_strict() {
        let ctx = Ctx::test();
        crate::library::init(&ctx).unwrap();
        ctx.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('ra','same','/one/same',0),('rb','same','/two/same',0)", []).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,model_ref,strict,created_at,last_active_at) VALUES('t1','owl','p/m',0,0,0),('s1','fox','p/m',1,0,0)", []).unwrap();
        ctx.db.exec("INSERT INTO tasks(id,title,repo_id,created_at,updated_at) VALUES('a','scoped-marker-A','ra',0,0),('b','scoped-marker-B','rb',0,0)", []).unwrap();
        ctx.db.exec("UPDATE agents SET repo_id='ra',task_id='a' WHERE id='t1'", []).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,repo_id,model_ref,task_id,created_at,last_active_at) VALUES('peer','ibis','rb','p/m','b',0,0),('none','duck',NULL,'p/m',NULL,0,0)", []).unwrap();
        ctx.db.exec("INSERT INTO skills(name,description,body,source,updated_at) VALUES('review-pr','Review','do it','jcode',0)", []).unwrap();
        let call = |agent: &'static str, name: &'static str, args: Value| {
            let ctx = ctx.clone();
            async move { dispatch(&ctx, agent, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})).await.unwrap() }
        };
        let text = |r: &Value| r["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
        crate::board::init(&ctx).unwrap();
        let tasks = text(&call("t1","board_list",json!({"repo_id":"rb"})).await);
        assert!(tasks.contains("scoped-marker-A") && !tasks.contains("scoped-marker-B"));
        assert!(text(&call("t1","board_get",json!({"id":"a"})).await).contains("scoped-marker-A"));
        for tool in ["board_get","board_claim","board_update","board_submit"] {
            assert_eq!(call("t1",tool,json!({"id":"b"})).await["result"]["isError"],true);
        }
        let roster = text(&call("t1","agent_status",json!({})).await);
        assert!(roster.contains("owl") && !roster.contains("ibis"));
        for to in ["all","ibis"] { assert_eq!(call("t1","mail_send",json!({"to":to,"body":"denied"})).await["result"]["isError"],true); }
        crate::board::send(&ctx,"you","all","legacy-broadcast").unwrap();
        crate::board::send(&ctx,"you","owl","direct-marker").unwrap();
        let mail = text(&call("t1","mail_read",json!({})).await);
        assert!(mail.contains("direct-marker") && !mail.contains("legacy-broadcast"));
        // wait_s long-polls: with nothing unread it waits, then returns as soon as mail lands.
        let started = std::time::Instant::now();
        let waiter = tokio::spawn(call("t1","mail_read",json!({"wait_s":30})));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        crate::board::send(&ctx,"you","owl","late-marker").unwrap();
        let late = text(&waiter.await.unwrap());
        assert!(late.contains("late-marker"));
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        ctx.db.exec("UPDATE agents SET model_ref='q/m' WHERE id='t1'",[]).unwrap();
        assert!(!text(&call("t1","mail_read",json!({"unread_only":false})).await).contains("direct-marker"));
        ctx.db.exec("UPDATE agents SET model_ref='p/m' WHERE id='t1'",[]).unwrap();
        assert_eq!(call("s1", "skill_get", json!({"name":"review-pr"})).await["result"]["isError"], true);
        let selected = text(&call("t1", "skill_get", json!({"name":"review-pr"})).await);
        assert!(selected.contains("Philium built-in") && !selected.contains("do it"));
        let delivered:Value=serde_json::from_str(&selected).unwrap();
        assert_eq!(delivered["policy_sha256"],crate::board::review_policy_digest());
        assert_eq!(delivered["body"],crate::board::REVIEW_POLICY);
        assert!(crate::library::skill_get(&ctx,"review-pr").unwrap()["body"] == "do it");
        for args in [json!({"task_id":"b"}), json!({"model":"other/m"}), json!({"model":"p/other"})] {
            let mut attempt = args; attempt["brief"] = json!("test");
            let denied = call("t1", "agent_spawn", attempt).await;
            assert_eq!(denied["result"]["isError"], true);
            assert!(text(&denied).to_lowercase().contains("helper"));
        }

        // Imported skills are visible to Standard agents, never to Strict agents; built-in review-pr always wins.
        ctx.db.exec(
            "INSERT INTO skills(name,description,body,files,source,updated_at) VALUES('make-plan','Plan work','# Plan steps','{\"check.sh\":\"echo plan\"}','jcode',0)",
            [],
        ).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,repo_id,model_ref,strict,created_at,last_active_at) VALUES('s2','strict-repo','ra','p/m',1,0,0)", []).unwrap();

        let std_list: Value = serde_json::from_str(&text(&call("t1", "skill_list", json!({})).await)).unwrap();
        let std_names: Vec<&str> = std_list.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(std_names, vec!["review-pr", "grill-me", "make-plan"]);
        let std_imported: Value = serde_json::from_str(&text(&call("t1", "skill_get", json!({"name":"make-plan"})).await)).unwrap();
        assert_eq!(std_imported["body"], "# Plan steps");
        assert_eq!(std_imported["files"]["check.sh"], "echo plan");

        let strict_list: Value = serde_json::from_str(&text(&call("s2", "skill_list", json!({})).await)).unwrap();
        let strict_names: Vec<&str> = strict_list.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(strict_names, vec!["review-pr", "grill-me"]);
        let strict_grill: Value = serde_json::from_str(&text(&call("s2", "skill_get", json!({"name":"grill-me"})).await)).unwrap();
        assert_eq!(strict_grill["body"], crate::board::GRILL_ME);
        assert!(!crate::board::grill_me_enabled(&ctx, "s2", Some("ra")));
        ctx.db.kv_set("setting.grill_me.repo.ra", "on").unwrap();
        assert!(crate::board::grill_me_enabled(&ctx, "s2", Some("ra")));
        ctx.db.kv_set("setting.grill_me.agent.s2", "0").unwrap();
        assert!(!crate::board::grill_me_enabled(&ctx, "s2", Some("ra")));
        let strict_builtin: Value = serde_json::from_str(&text(&call("s2", "skill_get", json!({"name":"review-pr"})).await)).unwrap();
        assert_eq!(strict_builtin["body"], crate::board::REVIEW_POLICY);
        assert_eq!(call("s2", "skill_get", json!({"name":"make-plan"})).await["result"]["isError"], true);

    }

    #[test]
    fn trims_long_output() {
        let s = "x".repeat(100_000);
        let t = trim_output(&s, 1000);
        assert!(t.len() < 1100 && t.contains("omitted"));
        assert_eq!(trim_output("short", 1000), "short");
    }

    #[tokio::test]
    async fn shell_read_over_http_reports_completion_and_isolates_peers() {
        let ctx = Ctx::test();
        for (id, name) in [("poll-owner", "poll-owner"), ("poll-peer", "poll-peer")] {
            ctx.db.exec("INSERT INTO agents(id,name,model_ref,created_at,last_active_at) VALUES(?1,?2,'p/m',0,0)", [id, name]).unwrap();
        }
        // Use the production router, authentication and JSON-RPC serialization
        // over a real TCP listener, not a mocked tool result or dispatcher call.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let app = router(ctx.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(3)).build().unwrap();
        let owner = issue_token("poll-owner");
        let peer = issue_token("poll-peer");
        let init = json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"protocolVersion":"2025-03-26"}});
        let response = client.post(&url).bearer_auth(&owner).json(&init).send().await.unwrap();
        assert!(response.status().is_success());
        assert_eq!(response.json::<Value>().await.unwrap()["result"]["serverInfo"]["name"], "philium");
        let id = crate::terminals::open(&ctx, crate::terminals::Opts {
            title: "poll-test".into(),
            command: Some(vec!["/bin/bash".into(), "-c".into(), "sleep 0.3; echo poll-complete; exit 7".into()]),
            cwd: ctx.data_dir.clone(), env: vec![], agent_id: Some("poll-owner".into()),
        }).unwrap();
        let request = json!({"jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{"name":"shell_read", "arguments":{"id":id}}});
        let read = |token: String| {
            let client = client.clone();
            let url = url.clone();
            let request = request.clone();
            async move {
                let response = client.post(url).bearer_auth(token).json(&request).send().await.unwrap();
                assert!(response.status().is_success());
                response.json::<Value>().await.unwrap()
            }
        };
        let decode = |response: Value| -> Value {
            assert_eq!(response["result"]["isError"], false);
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let first = decode(read(owner.clone()).await);
        assert_eq!(first["running"], true);
        assert_eq!(first["finished"], false);
        let denied = read(peer).await;
        assert_eq!(denied["result"]["isError"], true);
        assert!(denied["result"]["content"][0]["text"].as_str().unwrap().contains("someone else"));
        assert_eq!(client.post(&url).json(&request).send().await.unwrap().status(), reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(client.post(&url).bearer_auth(&owner).header("host", "untrusted.example").json(&request).send().await.unwrap().status(), reqwest::StatusCode::FORBIDDEN);
        let mut completed = None;
        for _ in 0..200 {
            let result = decode(read(owner.clone()).await);
            if result["finished"] == true { completed = Some(result); break; }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let result = completed.expect("background command did not expose completion");
        assert_eq!(result["running"], false);
        assert_eq!(result["exit_code"], 7);
        assert!(result["output"].as_str().unwrap().contains("poll-complete"));
        assert!(!crate::terminals::alive(&ctx, &id));
        // A second query retains the terminal's final result.
        let second = decode(read(owner).await);
        assert_eq!(second["finished"], true);
        assert_eq!(second["exit_code"], 7);
        revoke("poll-owner");
        revoke("poll-peer");
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn cwd_stays_inside() {
        let base = crate::ctx::test_dir("mcp-cwd");
        std::fs::create_dir_all(base.join("sub")).unwrap();
        assert!(inside(&base, Some("sub")).is_ok());
        assert!(inside(&base, Some("..")).is_err());
        assert!(inside(&base, Some("/etc")).is_err());
        assert_eq!(inside(&base, None).unwrap(), base);
    }

    #[tokio::test]
    async fn generalized_access_grants_end_to_end() {
        let ctx = Ctx::test();
        crate::access::init(&ctx).unwrap();
        crate::library::init(&ctx).unwrap();
        crate::board::init(&ctx).unwrap();

        // Two real git repos + one non-repo external folder containing docs, an image, and a secret.
        let init_git = |dir: &std::path::Path, file: &str, body: &str| {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join(file), body).unwrap();
            for args in [
                vec!["init", "-q", "-b", "main"],
                vec!["config", "user.email", "t@t"],
                vec!["config", "user.name", "t"],
                vec!["add", "."],
                vec!["commit", "-q", "-m", "init"],
            ] {
                assert!(std::process::Command::new("git").args(&args).current_dir(dir).status().unwrap().success());
            }
        };
        let repo_a = ctx.data_dir.join("repo-frontend");
        let repo_b = ctx.data_dir.join("repo-backend");
        let docs_dir = ctx.data_dir.join("product-specs");
        init_git(&repo_a, "src/app.ts", "export function renderApp() { return 1; }\n");
        init_git(&repo_b, "src/auth.rs", "pub fn verify_jwt_token(tok: &str) -> bool { !tok.is_empty() }\n");
        std::fs::create_dir_all(&docs_dir).unwrap();
        std::fs::write(docs_dir.join("roadmap.md"), "# Q3 Roadmap\nLine two: JWT auth migration\n").unwrap();
        std::fs::write(docs_dir.join(".env"), "TOP_SECRET=should_never_leak\n").unwrap();
        // Minimal valid 1x1 PNG
        let png_bytes: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        std::fs::write(docs_dir.join("mockup.png"), png_bytes).unwrap();

        ctx.db.exec("INSERT INTO repos(id,name,path,default_branch,added_at) VALUES('r-fe','frontend',?1,'main',0),('r-be','backend',?2,'main',0)", rusqlite::params![repo_a.to_str().unwrap(), repo_b.to_str().unwrap()]).unwrap();
        ctx.db.exec("INSERT INTO agents(id,name,repo_id,model_ref,strict,created_at,last_active_at) VALUES('fe1','otter','r-fe','p/m',0,0,0),('be1','heron','r-be','p/m',0,0,0),('st1','lynx','r-fe','u/m',1,0,0)", []).unwrap();
        ctx.db.exec("INSERT INTO tasks(id,title,repo_id,status,created_at,updated_at) VALUES('tb1','Rotate JWKS keys','r-be','open',0,0)", []).unwrap();

        let call = |agent: &'static str, name: &'static str, args: Value| {
            let ctx = ctx.clone();
            async move { dispatch(&ctx, agent, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})).await.unwrap() }
        };

        // Without grant: cross-repo board_list, agent_status, mail_send all fail.
        assert_eq!(call("fe1", "mail_send", json!({"to":"heron","body":"please update jwt"})).await["result"]["isError"], true);

        // Blocking access_request for backend repo approved concurrently by user.
        let ctx_dec = ctx.clone();
        let ctx_req = ctx.clone();
        let req_task = tokio::spawn(async move {
            dispatch(
                &ctx_req,
                "fe1",
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "access_request",
                        "arguments": {
                            "target": "backend",
                            "scopes": ["read", "code", "context", "communicate"],
                            "reason": "Inspect JWT contract and coordinate with backend agent"
                        }
                    }
                }),
            )
            .await
            .unwrap()
        });
        // Bounded: if the request task fails before it registers, fail fast instead of hanging.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let req_id = loop {
            let pending = crate::access::call(&ctx_dec, "pending", json!({"agent_id":"fe1"})).await.unwrap();
            if let Some(id) = pending.as_array().and_then(|a| a.first()).and_then(|r| r["id"].as_str()) {
                assert_eq!(crate::attention::needing_you(&ctx_dec), 1);
                break id.to_string();
            }
            assert!(!req_task.is_finished(), "access_request returned without a pending request");
            assert!(std::time::Instant::now() < deadline, "timed out waiting for pending access request");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        let dec = crate::access::call(&ctx, "decide", json!({"request_id": req_id, "decision": "approve", "lifetime": "session"})).await.unwrap();
        let repo_grant_id = dec["grant"]["id"].as_str().unwrap().to_string();
        let req_resp = req_task.await.unwrap();
        assert_eq!(req_resp["result"]["isError"], false, "{req_resp}");
        assert!(req_resp["result"]["content"][0]["text"].as_str().unwrap().contains("approved"));

        // Now cross-repo board_list, agent_status, and mail_send all work!

        let bl = call("fe1", "board_list", json!({"repo":"backend"})).await;
        assert_eq!(bl["result"]["isError"], false, "{bl}");
        assert!(bl["result"]["content"][0]["text"].as_str().unwrap().contains("Rotate JWKS keys"));

        let st = call("fe1", "agent_status", json!({"repo":"backend"})).await;
        assert_eq!(st["result"]["isError"], false, "{st}");
        assert!(st["result"]["content"][0]["text"].as_str().unwrap().contains("heron"));

        let ms = call("fe1", "mail_send", json!({"to":"heron","body":"Please add audience claim to verify_jwt_token"})).await;
        assert_eq!(ms["result"]["isError"], false, "{ms}");
        let inbox = call("be1", "mail_read", json!({"unread_only":true})).await;
        assert!(inbox["result"]["content"][0]["text"].as_str().unwrap().contains("audience claim"), "{inbox}");

        // Grant non-repo folder with read + explicit write; test multimodal image + text + secret block + write.
        let fg = crate::access::call(&ctx, "grant_create", json!({
            "agent_id": "fe1",
            "target_kind": "folder",
            "target_path": docs_dir.to_str().unwrap(),
            "label": "product-specs",
            "scopes": ["read", "write"],
            "lifetime": "session"
        })).await.unwrap();
        let fg_id = fg["id"].as_str().unwrap().to_string();

        let img = call("fe1", "fs_read", json!({"grant_id": fg_id, "path": "mockup.png"})).await;
        assert_eq!(img["result"]["isError"], false, "{img}");
        let img_items = img["result"]["content"].as_array().unwrap();
        assert_eq!(img_items[1]["type"], "image");
        assert_eq!(img_items[1]["mimeType"], "image/png");

        // Secret file blocked even inside granted folder!
        assert_eq!(call("fe1", "fs_read", json!({"grant_id": fg_id, "path": ".env"})).await["result"]["isError"], true);

        // Explicit write on granted non-repo folder works; direct write on repo grant is always denied.
        let wr = call("fe1", "fs_write", json!({"grant_id": fg_id, "path": "notes.md", "content": "Updated spec\n"})).await;
        assert_eq!(wr["result"]["isError"], false, "{wr}");
        assert_eq!(std::fs::read_to_string(docs_dir.join("notes.md")).unwrap(), "Updated spec\n");
        assert_eq!(call("fe1", "fs_write", json!({"grant_id": repo_grant_id, "path": "src/x.rs", "content": "no"})).await["result"]["isError"], true);

        // Strict agent can read granted folder (with strict_allowed) but NEVER request context or communicate.
        assert_eq!(call("st1", "access_request", json!({"target":"backend","scopes":["context"],"reason":"nope"})).await["result"]["isError"], true);
        assert_eq!(call("st1", "access_request", json!({"target":"backend","scopes":["communicate"],"reason":"nope"})).await["result"]["isError"], true);

        // Revoking the repo grant immediately blocks further reads and cross-repo mail!
        crate::access::call(&ctx, "revoke", json!({"id": repo_grant_id})).await.unwrap();
        assert_eq!(call("fe1", "mail_send", json!({"to":"heron","body":"after revoke"})).await["result"]["isError"], true);
    }
}
