//! Native desktop end-to-end testing: registered runners, exclusive leases, Adaptive fixtures,
//! redacted evidence and PR-review cases. The contract is `docs/NATIVE-E2E.md`; the runner
//! is `scripts/native-runner/runner.mjs`.
//!
//! Only a person registers runners and workspaces (RPC). Agents get `native_*` MCP tools that
//! act on leases they own. Secrets live in `crate::secrets` and are redacted from everything
//! Philium stores or returns.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::ctx::Ctx;
use crate::db::{new_id, now};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS native_runners(id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, base_url TEXT NOT NULL,
  os TEXT, arch TEXT, allowed_repos TEXT NOT NULL DEFAULT '[]', info TEXT, checked INTEGER, created INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS native_workspaces(id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, url TEXT NOT NULL,
  test_user_email TEXT NOT NULL DEFAULT '', backends TEXT NOT NULL DEFAULT '{}', allowed_repos TEXT NOT NULL DEFAULT '[]',
  approved INTEGER NOT NULL DEFAULT 0, approved_at INTEGER, created INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS native_leases(id TEXT PRIMARY KEY, runner TEXT NOT NULL, agent TEXT NOT NULL, repo TEXT,
  state TEXT NOT NULL, timeout_s INTEGER NOT NULL, expires INTEGER NOT NULL, root TEXT, ready INTEGER NOT NULL DEFAULT 0,
  ready_detail TEXT, run TEXT NOT NULL, resource TEXT, created INTEGER NOT NULL, released INTEGER, release_result TEXT);
CREATE TABLE IF NOT EXISTS native_runs(id TEXT PRIMARY KEY, agent TEXT NOT NULL, repo TEXT, runner TEXT, lease TEXT,
  head_sha TEXT, bundle_sha256 TEXT, artifact TEXT, provenance TEXT NOT NULL DEFAULT '{}', fixture TEXT,
  created INTEGER NOT NULL, cleanup TEXT);
CREATE TABLE IF NOT EXISTS native_steps(id TEXT PRIMARY KEY, run TEXT NOT NULL, ts INTEGER NOT NULL, kind TEXT NOT NULL,
  summary TEXT NOT NULL, ok INTEGER NOT NULL, file TEXT);
CREATE TABLE IF NOT EXISTS native_fixtures(id TEXT PRIMARY KEY, workspace TEXT NOT NULL, agent TEXT NOT NULL, run TEXT,
  prefix TEXT NOT NULL, state TEXT NOT NULL, objects TEXT NOT NULL DEFAULT '[]', describe TEXT NOT NULL DEFAULT '{}',
  created INTEGER NOT NULL, destroyed INTEGER, cleanup TEXT);
CREATE TABLE IF NOT EXISTS native_cases(id TEXT PRIMARY KEY, run TEXT NOT NULL, agent TEXT NOT NULL, name TEXT NOT NULL,
  platform TEXT, status TEXT NOT NULL, assertions TEXT NOT NULL DEFAULT '[]', evidence TEXT NOT NULL DEFAULT '[]',
  missing TEXT, review_item TEXT, accepted INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL);
"#;

const LEASE_DEFAULT_MIN: i64 = 60;
const LEASE_MAX_MIN: i64 = 240;
const OUT_CAP: usize = 64 * 1024;
pub(crate) const REDACTED: &str = "[redacted]";

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    ctx.db.with(|c| c.execute_batch(SCHEMA))?;
    let weak = Arc::downgrade(ctx);
    // Philium's side of the lease watchdog. The runner has its own, so a lease ends even
    // when Philium is not running; this one also releases the reaper entry and the run.
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let Some(ctx) = weak.upgrade() else { break };
            expire_leases(&ctx).await;
        }
    });
    Ok(())
}

// ---------------------------------------------------------------- secrets & redaction

fn runner_secret(id: &str) -> String {
    format!("native.runner.{id}.token")
}
fn ws_secret(id: &str, what: &str) -> String {
    format!("native.workspace.{id}.{what}")
}

/// Every secret value this module knows about, for redaction. Short values are skipped
/// so redaction cannot mangle ordinary words.
fn known_secrets(ctx: &Ctx) -> Vec<String> {
    let mut keys = Vec::new();
    for r in ctx.db.query("SELECT id FROM native_runners", []).unwrap_or_default() {
        keys.push(runner_secret(r["id"].as_str().unwrap_or("")));
    }
    for w in ctx.db.query("SELECT id FROM native_workspaces", []).unwrap_or_default() {
        let id = w["id"].as_str().unwrap_or("");
        for what in ["service_token", "desktop_contexts", "postgres_admin_password", "mysql_admin_password"] {
            keys.push(ws_secret(id, what));
        }
    }
    for f in ctx.db.query("SELECT id FROM native_fixtures WHERE state!='destroyed'", []).unwrap_or_default() {
        let id = f["id"].as_str().unwrap_or("");
        for what in ["postgres", "mysql"] {
            keys.push(format!("native.fixture.{id}.{what}"));
        }
    }
    let mut out: Vec<String> = Vec::new();
    for k in keys {
        if let Some(v) = crate::secrets::get(&k) {
            // Contexts files hold JSON with tokens inside; redact each long line too.
            for part in std::iter::once(v.clone()).chain(v.lines().map(str::to_string)) {
                let p = part.trim().to_string();
                if p.len() >= 8 && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.len()));
    out
}

pub(crate) fn redact_with(text: &str, secrets: &[String]) -> String {
    let mut t = text.to_string();
    for s in secrets {
        if !s.is_empty() && t.contains(s.as_str()) {
            t = t.replace(s.as_str(), REDACTED);
        }
    }
    // Generic shapes that should never be stored even if Philium did not issue them.
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r#"(?i)(authorization:\s*(bearer\s+)?|password[=:]\s*|PGPASSWORD=|MYSQL_PWD=)[^\s"']+"#).expect("redaction regex")
    });
    re.replace_all(&t, |c: &regex::Captures| format!("{}{REDACTED}", &c[1])).into_owned()
}

fn redact_value(v: &Value, secrets: &[String]) -> Value {
    match v {
        Value::String(s) => Value::String(redact_with(s, secrets)),
        Value::Array(a) => Value::Array(a.iter().map(|x| redact_value(x, secrets)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), redact_value(x, secrets))).collect()),
        other => other.clone(),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn sha256_hex(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

fn jtext(v: &Value) -> Value {
    v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null)
}

fn cap(s: &str) -> String {
    if s.len() <= OUT_CAP {
        return s.to_string();
    }
    let mut end = OUT_CAP;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated {} bytes]", &s[..end], s.len() - end)
}

// ---------------------------------------------------------------- runner HTTP client

pub(crate) struct Runner {
    pub id: String,
    pub name: String,
    pub base: String,
    token: String,
}

impl Runner {
    fn load(ctx: &Ctx, id_or_name: &str) -> Result<Runner, String> {
        let r = ctx
            .db
            .query("SELECT id,name,base_url FROM native_runners WHERE id=?1 OR name=?1", [id_or_name])?
            .pop()
            .ok_or_else(|| format!("No runner named {id_or_name}"))?;
        let id = r["id"].as_str().unwrap_or("").to_string();
        let token = crate::secrets::get(&runner_secret(&id)).ok_or("The runner's token is missing from the vault; register it again")?;
        Ok(Runner { id, name: r["name"].as_str().unwrap_or("").into(), base: r["base_url"].as_str().unwrap_or("").trim_end_matches('/').into(), token })
    }

    fn client(timeout: Duration) -> Result<reqwest::Client, String> {
        reqwest::Client::builder().timeout(timeout).no_proxy().build().map_err(|e| e.to_string())
    }

    pub async fn get(&self, path: &str) -> Result<Value, String> {
        let r = Self::client(Duration::from_secs(20))?
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| format!("runner {} unreachable: {}", self.name, e.without_url()))?;
        Self::answer(r).await
    }

    pub async fn post(&self, path: &str, body: Value, timeout: Duration) -> Result<Value, String> {
        let r = Self::client(timeout)?
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("runner {} unreachable: {}", self.name, e.without_url()))?;
        Self::answer(r).await
    }

    pub async fn upload(&self, lease: &str, name: &str, bytes: Vec<u8>) -> Result<Value, String> {
        let digest = sha256_hex(&bytes);
        let r = Self::client(Duration::from_secs(1800))?
            .post(format!("{}/v1/upload", self.base))
            .bearer_auth(&self.token)
            .header("X-Lease", lease)
            .header("X-Name", name)
            .header("X-Sha256", &digest)
            .body(bytes)
            .send()
            .await
            .map_err(|e| format!("runner {} unreachable: {}", self.name, e.without_url()))?;
        let v = Self::answer(r).await?;
        if v["sha256"].as_str() != Some(digest.as_str()) {
            return Err("The runner stored a different digest than was sent".into());
        }
        Ok(v)
    }

    async fn answer(r: reqwest::Response) -> Result<Value, String> {
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(v)
        } else {
            let msg = v["error"].as_str().unwrap_or("no detail");
            Err(format!("runner answered {}: {msg}", status.as_u16()))
        }
    }

    /// Release from a blocking context (reaper threads). A fresh single-thread runtime keeps
    /// this independent of whichever runtime the caller is on.
    fn release_blocking(&self, lease: &str) -> Result<Value, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let lease = lease.to_string();
        let me = Runner { id: self.id.clone(), name: self.name.clone(), base: self.base.clone(), token: self.token.clone() };
        std::thread::spawn(move || rt.block_on(me.post("/v1/release", json!({"lease_id": lease}), Duration::from_secs(120))))
            .join()
            .map_err(|_| "release thread panicked".to_string())?
    }
}

// ---------------------------------------------------------------- operator RPCs

pub async fn call(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    match method {
        "status" => status(ctx, None).await,
        "runner_register" => runner_register(ctx, &args).await,
        "runner_remove" => {
            let id = crate::ctx::arg_str(&args, "id")?;
            let r = Runner::load(ctx, &id)?;
            if !ctx.db.query("SELECT id FROM native_leases WHERE runner=?1 AND state='active'", [&r.id])?.is_empty() {
                return Err("That runner has an active lease; release it first".into());
            }
            ctx.db.exec("DELETE FROM native_runners WHERE id=?1", [&r.id])?;
            crate::secrets::delete(&runner_secret(&r.id));
            Ok(json!({"removed": r.id}))
        }
        "workspace_register" => workspace_register(ctx, &args),
        "workspace_approve" => {
            let id = crate::ctx::arg_str(&args, "id")?;
            let n = ctx.db.exec("UPDATE native_workspaces SET approved=1, approved_at=?2 WHERE id=?1 OR name=?1", params![id, now()])?;
            if n == 0 {
                return Err(crate::ctx::not_found("No such test workspace"));
            }
            ctx.log_event("native:workspace_approved", None, &json!({"workspace": id}));
            Ok(json!({"approved": id}))
        }
        "workspace_remove" => {
            let id = crate::ctx::arg_str(&args, "id")?;
            let w = ctx.db.query("SELECT id FROM native_workspaces WHERE id=?1 OR name=?1", [&id])?.pop().ok_or("No such test workspace")?;
            let wid = w["id"].as_str().unwrap_or("").to_string();
            if !ctx.db.query("SELECT id FROM native_fixtures WHERE workspace=?1 AND state NOT IN ('destroyed')", [&wid])?.is_empty() {
                return Err("That workspace still has fixtures; destroy them first".into());
            }
            ctx.db.exec("DELETE FROM native_workspaces WHERE id=?1", [&wid])?;
            for what in ["service_token", "desktop_contexts", "postgres_admin_password", "mysql_admin_password"] {
                crate::secrets::delete(&ws_secret(&wid, what));
            }
            Ok(json!({"removed": wid}))
        }
        "runs" => {
            let rows = ctx.db.query("SELECT * FROM native_runs ORDER BY created DESC LIMIT 50", [])?;
            Ok(json!({"runs": rows}))
        }
        "run" => {
            let id = crate::ctx::arg_str(&args, "id")?;
            run_detail(ctx, &id)
        }
        "lease_release" => {
            let id = crate::ctx::arg_str(&args, "id")?;
            release_lease(ctx, &id, "released by the person").await
        }
        "vm_status" => Ok(crate::native_vm::status(ctx)),
        "vm_prepare" => crate::native_vm::prepare_now(ctx).await,
        "win_vm_status" => Ok(crate::native_win::status(ctx)),
        "win_vm_prepare" => crate::native_win::prepare_now(ctx).await,
        _ => Err(format!("unknown native.{method}")),
    }
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn check_base_url(raw: &str) -> Result<String, String> {
    let u = reqwest::Url::parse(raw).map_err(|_| "base_url is not a URL".to_string())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("base_url must be http or https".into());
    }
    let host = u.host_str().unwrap_or("");
    // Plain HTTP only to loopback (an SSH tunnel) or a private network; the token is a bearer.
    if u.scheme() == "http" {
        let private = host == "localhost"
            || host.parse::<std::net::IpAddr>().map(|ip| match ip {
                std::net::IpAddr::V4(v) => v.is_loopback() || v.is_private() || (v.octets()[0] == 100 && (64..128).contains(&v.octets()[1])),
                std::net::IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00,
            }).unwrap_or(false);
        if !private {
            return Err("Plain http is only allowed to localhost (SSH tunnel) or a private address; use https otherwise".into());
        }
    }
    Ok(raw.trim_end_matches('/').to_string())
}

/// Drop a runner record and its token (used when Philium deletes the VM behind it). Past leases
/// and runs keep their history; they reference the id only.
pub(crate) fn forget_runner(ctx: &Ctx, id: &str) {
    let _ = ctx.db.exec("DELETE FROM native_runners WHERE id=?1", [id]);
    crate::secrets::delete(&runner_secret(id));
}

async fn runner_register(ctx: &Arc<Ctx>, a: &Value) -> Result<Value, String> {
    let name = crate::ctx::arg_str(a, "name")?;
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("name is 1 to 64 letters, digits, - or _".into());
    }
    let base = check_base_url(&crate::ctx::arg_str(a, "base_url")?)?;
    let token = crate::ctx::arg_str(a, "token")?;
    if token.len() < 32 {
        return Err("token looks wrong: paste the full token printed by `runner.mjs init`".into());
    }
    let allowed = str_list(&a["allowed_repos"]);
    let existing = ctx.db.query("SELECT id FROM native_runners WHERE name=?1", [&name])?.pop();
    let id = existing.as_ref().and_then(|r| r["id"].as_str().map(str::to_string)).unwrap_or_else(new_id);
    // Prove the token before storing anything: an unreachable or wrong runner is not registered.
    let probe = Runner { id: id.clone(), name: name.clone(), base: base.clone(), token: token.clone() };
    let info = probe.get("/v1/info").await?;
    crate::secrets::set(&runner_secret(&id), &token)?;
    ctx.db.exec(
        "INSERT INTO native_runners(id,name,base_url,os,arch,allowed_repos,info,checked,created) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8)
         ON CONFLICT(id) DO UPDATE SET base_url=?3, os=?4, arch=?5, allowed_repos=?6, info=?7, checked=?8",
        params![id, name, base, info["os"].as_str(), info["arch"].as_str(), json!(allowed).to_string(), info.to_string(), now()],
    )?;
    ctx.log_event("native:runner_registered", None, &json!({"runner": name, "os": info["os"], "arch": info["arch"]}));
    Ok(json!({"id": id, "name": name, "info": info}))
}

fn workspace_register(ctx: &Arc<Ctx>, a: &Value) -> Result<Value, String> {
    let name = crate::ctx::arg_str(a, "name")?;
    let url = crate::ctx::arg_str(a, "url")?;
    let u = reqwest::Url::parse(&url).map_err(|_| "url is not a URL".to_string())?;
    if u.scheme() != "https" && !matches!(u.host_str(), Some("localhost" | "127.0.0.1")) {
        return Err("The workspace url must be https".into());
    }
    let token = crate::ctx::arg_str(a, "service_token")?;
    let contexts = crate::ctx::arg_str(a, "desktop_contexts")?;
    let email = crate::ctx::arg_str(a, "test_user_email")?;
    if !email.contains('@') {
        return Err("test_user_email must be the test user's email".into());
    }
    let mut backends = json!({});
    for engine in ["postgres", "mysql"] {
        let b = &a["backends"][engine];
        if b.is_null() {
            continue;
        }
        let host = b["host"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("backends.{engine}.host is required"))?;
        let port = b["port"].as_u64().or_else(|| b["port"].as_str().and_then(|s| s.parse().ok())).ok_or_else(|| format!("backends.{engine}.port is required"))?;
        let user = b["admin_user"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("backends.{engine}.admin_user is required"))?;
        let pw = b["admin_password"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("backends.{engine}.admin_password is required"))?;
        // The host Philium reaches (for setup) and the host Adaptive reaches can differ.
        let adaptive_host = b["adaptive_host"].as_str().filter(|s| !s.is_empty()).unwrap_or(host);
        let adaptive_port = b["adaptive_port"].as_u64().unwrap_or(port);
        backends[engine] = json!({
            "host": host, "port": port, "admin_user": user, "adaptive_host": adaptive_host, "adaptive_port": adaptive_port,
            "database": b["database"].as_str().unwrap_or(if engine == "postgres" { "postgres" } else { "mysql" }),
            "ssl_mode": b["ssl_mode"].as_str().unwrap_or("disable"),
        });
        // Store after validation of every field so a half-valid request stores nothing.
        backends[engine]["_pw"] = json!(pw);
    }
    if backends.as_object().map_or(true, |o| o.is_empty()) {
        return Err("Register at least one backend: backends.postgres and/or backends.mysql".into());
    }
    let existing = ctx.db.query("SELECT id FROM native_workspaces WHERE name=?1", [&name])?.pop();
    let id = existing.as_ref().and_then(|r| r["id"].as_str().map(str::to_string)).unwrap_or_else(new_id);
    crate::secrets::set(&ws_secret(&id, "service_token"), &token)?;
    crate::secrets::set(&ws_secret(&id, "desktop_contexts"), &contexts)?;
    for engine in ["postgres", "mysql"] {
        if let Some(pw) = backends[engine]["_pw"].as_str().map(str::to_string) {
            crate::secrets::set(&ws_secret(&id, &format!("{engine}_admin_password")), &pw)?;
            backends[engine].as_object_mut().map(|o| o.remove("_pw"));
        }
    }
    // Any change to a workspace needs a fresh approval.
    ctx.db.exec(
        "INSERT INTO native_workspaces(id,name,url,test_user_email,backends,allowed_repos,approved,created) VALUES(?1,?2,?3,?4,?5,?6,0,?7)
         ON CONFLICT(id) DO UPDATE SET url=?3, test_user_email=?4, backends=?5, allowed_repos=?6, approved=0, approved_at=NULL",
        params![id, name, url.trim_end_matches('/'), email, backends.to_string(), json!(str_list(&a["allowed_repos"])).to_string(), now()],
    )?;
    ctx.log_event("native:workspace_registered", None, &json!({"workspace": name}));
    Ok(json!({"id": id, "name": name, "approved": false, "next": format!("Approve it: native.workspace_approve {{\"id\":\"{id}\"}}")}))
}

fn repo_allowed(list: &Value, repo: Option<&str>) -> bool {
    let l = str_list(&jtext(list));
    l.is_empty() || repo.is_some_and(|r| l.iter().any(|x| x == r))
}

/// What exists, and exactly what is still missing, for the person and for agents.
pub async fn status(ctx: &Arc<Ctx>, repo: Option<&str>) -> Result<Value, String> {
    let mut runners = Vec::new();
    for r in ctx.db.query("SELECT id,name,base_url,os,arch,allowed_repos FROM native_runners ORDER BY name", [])? {
        if !repo_allowed(&r["allowed_repos"], repo) && repo.is_some() {
            continue;
        }
        let id = r["id"].as_str().unwrap_or("");
        let lease = ctx.db.query("SELECT id,agent,expires,ready FROM native_leases WHERE runner=?1 AND state='active'", [id])?.pop();
        let live = match Runner::load(ctx, id) {
            Ok(run) => match run.get("/v1/info").await {
                Ok(i) => json!({"reachable": true, "gui": i["gui"], "busy": !i["lease"].is_null(), "os": i["os"], "arch": i["arch"], "reset_paths": i["reset_paths"]}),
                Err(e) => json!({"reachable": false, "error": e}),
            },
            Err(e) => json!({"reachable": false, "error": e}),
        };
        runners.push(json!({"name": r["name"], "os": r["os"], "arch": r["arch"], "live": live, "lease": lease}));
    }
    let workspaces: Vec<Value> = ctx
        .db
        .query("SELECT id,name,url,test_user_email,backends,allowed_repos,approved FROM native_workspaces ORDER BY name", [])?
        .into_iter()
        .filter(|w| repo.is_none() || repo_allowed(&w["allowed_repos"], repo))
        .map(|mut w| {
            w["backends"] = jtext(&w["backends"]);
            w["allowed_repos"] = jtext(&w["allowed_repos"]);
            w
        })
        .collect();
    let mut missing = Vec::new();
    let vm = crate::native_vm::status(ctx);
    let win_vm = crate::native_win::status(ctx);
    for (os, label) in [("darwin", "a macOS runner"), ("win32", "a Windows runner")] {
        let any = runners.iter().any(|r| r["os"].as_str() == Some(os));
        let vms = if os == "darwin" { &vm } else { &win_vm };
        if vms["available"] == true {
            // Philium makes a fresh VM per lease on this Mac; registered machines are optional.
        } else if !any {
            missing.push(format!("Register {label}: start `node runner.mjs serve` on it, then add it in Settings → Native testing (docs/NATIVE-E2E.md steps 1-2)"));
        } else if !runners.iter().any(|r| r["os"].as_str() == Some(os) && r["live"]["reachable"] == true) {
            missing.push(format!("{label} is registered but unreachable: check the runner process and the tunnel"));
        } else if !runners.iter().any(|r| r["os"].as_str() == Some(os) && r["live"]["gui"]["session"] == true) {
            missing.push(format!("{label} has no interactive GUI session: log the test user in and keep the desktop unlocked"));
        }
        // Without reset paths a lease cannot give the app a clean profile, so tests would share state.
        for r in runners.iter().filter(|r| r["os"].as_str() == Some(os) && r["live"]["reachable"] == true) {
            if r["live"]["reset_paths"].as_array().map_or(true, |a| a.is_empty()) {
                missing.push(format!("{} resets no app folders between leases: run `node runner.mjs init --reset-path=...` there with the app's settings and sign-in folders (README)", r["name"].as_str().unwrap_or(label)));
            }
        }
    }
    if workspaces.is_empty() {
        missing.push("Add a test-only Adaptive workspace in Settings → Native testing (docs/NATIVE-E2E.md step 3)".into());
    } else if !workspaces.iter().any(|w| w["approved"].as_i64() == Some(1)) {
        missing.push("Approve the test workspace in Settings → Native testing".into());
    }
    let leases = ctx.db.query("SELECT l.id,r.name AS runner,l.agent,l.expires,l.ready FROM native_leases l JOIN native_runners r ON r.id=l.runner WHERE l.state='active'", [])?;
    let fixtures = ctx.db.query("SELECT id,prefix,agent,state FROM native_fixtures WHERE state NOT IN ('destroyed')", [])?;
    Ok(json!({"runners": runners, "macos_vms": vm, "windows_vms": win_vm, "workspaces": workspaces, "leases": leases, "fixtures": fixtures, "missing": missing, "ready": missing.is_empty()}))
}

// ---------------------------------------------------------------- leases

fn lease_row(ctx: &Ctx, id: &str) -> Result<Value, String> {
    ctx.db.query("SELECT * FROM native_leases WHERE id=?1", [id])?.pop().ok_or_else(|| "No such lease".into())
}

/// The agent's own active lease, or the one it names.
fn my_lease(ctx: &Ctx, agent: &str, lease: Option<&str>) -> Result<Value, String> {
    let rows = ctx.db.query("SELECT * FROM native_leases WHERE agent=?1 AND state='active' ORDER BY created DESC", [agent])?;
    match lease {
        Some(l) => rows.into_iter().find(|r| r["id"].as_str() == Some(l)).ok_or_else(|| "That lease is not an active lease of yours".into()),
        None => rows.into_iter().next().ok_or_else(|| "You hold no active lease; call native_lease {action:\"acquire\"} first".into()),
    }
}

async fn acquire(ctx: &Arc<Ctx>, agent: &str, repo: Option<&str>, a: &Value) -> Result<Value, String> {
    let os = a["os"].as_str().unwrap_or("").to_ascii_lowercase();
    let want = match os.as_str() {
        "mac" | "macos" | "darwin" => "darwin",
        "windows" | "win" | "win32" => "win32",
        _ => return Err("os is macos or windows".into()),
    };
    let minutes = a["timeout_min"].as_i64().unwrap_or(LEASE_DEFAULT_MIN).clamp(5, LEASE_MAX_MIN);
    let candidates: Vec<Value> = ctx
        .db
        .query("SELECT id,name,allowed_repos FROM native_runners WHERE os=?1 ORDER BY name", [want])?
        .into_iter()
        .filter(|r| a["runner"].as_str().map_or(true, |n| r["name"].as_str() == Some(n)))
        .filter(|r| repo_allowed(&r["allowed_repos"], repo))
        // A Philium-made VM belongs to the agent it was made for.
        .filter(|r| crate::native_vm::vm_owner(ctx, r["id"].as_str().unwrap_or("")).map_or(true, |o| o == agent))
        .collect();
    let mut errors = Vec::new();
    for c in &candidates {
        if let Some(v) = lease_on(ctx, agent, repo, c["id"].as_str().unwrap_or(""), minutes, &mut errors).await? {
            return Ok(v);
        }
    }
    // No free registered machine: a fresh VM on this Mac.
    if a["runner"].is_null() {
        let avail = if want == "darwin" { crate::native_vm::availability(ctx) } else { crate::native_win::availability(ctx) };
        match avail {
            Ok(()) => {
                let rid = if want == "darwin" { crate::native_vm::provision(ctx, agent, minutes).await? } else { crate::native_win::provision(ctx, agent, minutes).await? };
                if let Some(v) = lease_on(ctx, agent, repo, &rid, minutes, &mut errors).await? {
                    return Ok(v);
                }
                if let Some(vm) = crate::native_vm::vm_of_runner(ctx, &rid) {
                    let _ = crate::native_vm::destroy(ctx, &vm).await;
                }
            }
            Err(e) => errors.push(format!("test VM: {e}")),
        }
    }
    if candidates.is_empty() && errors.is_empty() {
        return Err(format!("Blocked: no {} runner is registered for this repo. A person must set one up (docs/NATIVE-E2E.md).", if want == "darwin" { "macOS" } else { "Windows" }));
    }
    Err(format!("No runner could be leased: {}", errors.join("; ")))
}

/// Lease one runner if it is free. `None` (with the reason in `errors`) when it is busy or refuses.
async fn lease_on(ctx: &Arc<Ctx>, agent: &str, repo: Option<&str>, rid: &str, minutes: i64, errors: &mut Vec<String>) -> Result<Option<Value>, String> {
    let rid = rid.to_string();
    {
        if !ctx.db.query("SELECT id FROM native_leases WHERE runner=?1 AND state='active'", [&rid])?.is_empty() {
            let name = ctx.db.query("SELECT name FROM native_runners WHERE id=?1", [&rid])?.pop().and_then(|r| r["name"].as_str().map(str::to_string)).unwrap_or_default();
            errors.push(format!("{name}: busy"));
            return Ok(None);
        }
        let runner = Runner::load(ctx, &rid)?;
        let lease_id = format!("phl-{}", new_id());
        let run_id = new_id();
        // Insert first, so a second acquire racing on Philium's side sees the runner busy.
        let inserted = ctx.db.exec(
            "INSERT INTO native_leases(id,runner,agent,repo,state,timeout_s,expires,run,created)
             SELECT ?1,?2,?3,?4,'acquiring',?5,?6,?7,?8 WHERE NOT EXISTS(SELECT 1 FROM native_leases WHERE runner=?2 AND state IN ('active','acquiring'))",
            params![lease_id, rid, agent, repo, minutes * 60, now() + minutes * 60_000, run_id, now()],
        )?;
        if inserted == 0 {
            errors.push(format!("{}: busy", runner.name));
            return Ok(None);
        }
        match runner.post("/v1/lease", json!({"lease_id": lease_id, "timeout_s": minutes * 60}), Duration::from_secs(60)).await {
            Ok(l) => {
                let info = runner.get("/v1/info").await.unwrap_or(Value::Null);
                let res = crate::reaper::register(ctx, Some(agent), "native_lease", &lease_id, json!({"runner": rid, "runner_name": runner.name}));
                ctx.db.exec(
                    "UPDATE native_leases SET state='active', root=?2, resource=?3 WHERE id=?1",
                    params![lease_id, l["root"].as_str(), res],
                )?;
                let provenance = json!({"runner": runner.name, "os": info["os"], "arch": info["arch"], "hostname": info["hostname"],
                    "runner_version": info["runner_version"], "tools": info["tools"], "gui": info["gui"]});
                ctx.db.exec(
                    "INSERT INTO native_runs(id,agent,repo,runner,lease,provenance,created) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![run_id, agent, repo, rid, lease_id, provenance.to_string(), now()],
                )?;
                let vm = crate::native_vm::vm_of_runner(ctx, &rid);
                step(ctx, &run_id, "lease", &format!("Acquired lease {lease_id} on {}{} for {minutes} min", runner.name, if vm.is_some() { " (a fresh VM, deleted when the lease ends)" } else { "" }), true, None);
                ctx.emit("native:changed", json!({"lease": lease_id}));
                return Ok(Some(json!({"lease_id": lease_id, "run_id": run_id, "runner": runner.name, "os": info["os"], "arch": info["arch"],
                    "fresh_vm": vm.is_some(), "expires_in_min": minutes, "work": l["work"], "next": "Call native_lease {action:\"ready\"} to prove the GUI session before testing."})));
            }
            Err(e) => {
                ctx.db.exec("UPDATE native_leases SET state='failed', released=?2, release_result=?3 WHERE id=?1", params![lease_id, now(), json!({"error": e}).to_string()])?;
                errors.push(format!("{}: {e}", runner.name));
                Ok(None)
            }
        }
    }
}

pub(crate) async fn release_lease(ctx: &Arc<Ctx>, lease_id: &str, why: &str) -> Result<Value, String> {
    let l = lease_row(ctx, lease_id)?;
    if l["state"].as_str() != Some("active") {
        return Ok(json!({"lease_id": lease_id, "state": l["state"], "note": "already ended"}));
    }
    // Fixtures tied to this lease's run go first: the contexts file they wrote lives on the lease.
    let run = l["run"].as_str().unwrap_or("").to_string();
    let mut fixture_results = Vec::new();
    for f in ctx.db.query("SELECT id FROM native_fixtures WHERE run=?1 AND state NOT IN ('destroyed')", [&run])? {
        let fid = f["id"].as_str().unwrap_or("");
        fixture_results.push(match crate::native_fixture::destroy(ctx, fid).await {
            Ok(v) => v,
            Err(e) => json!({"fixture": fid, "error": e}),
        });
    }
    let rid = l["runner"].as_str().unwrap_or("").to_string();
    let runner = Runner::load(ctx, &rid)?;
    let res = runner.post("/v1/release", json!({"lease_id": lease_id}), Duration::from_secs(120)).await;
    let (mut state, result) = match &res {
        Ok(v) => (if v["ok"] == true { "released" } else { "release_failed" }, v.clone()),
        Err(e) => ("release_failed", json!({"error": e})),
    };
    // A Philium-made VM is deleted whole, which also covers anything the runner could not reset.
    let mut vm_result = Value::Null;
    if let Some(vm) = crate::native_vm::vm_of_runner(ctx, &rid) {
        vm_result = match crate::native_vm::destroy(ctx, &vm).await {
            Ok(v) => {
                state = "released";
                v
            }
            Err(e) => {
                state = "release_failed";
                json!({"vm": vm, "error": e})
            }
        };
    }
    finish_lease(ctx, &l, state, &json!({"why": why, "runner": result, "vm": vm_result, "fixtures": fixture_results}));
    Ok(json!({"lease_id": lease_id, "state": state, "result": result, "vm": vm_result, "fixtures": fixture_results}))
}

fn finish_lease(ctx: &Arc<Ctx>, l: &Value, state: &str, result: &Value) {
    let id = l["id"].as_str().unwrap_or("");
    let _ = ctx.db.exec("UPDATE native_leases SET state=?2, released=?3, release_result=?4 WHERE id=?1", params![id, state, now(), result.to_string()]);
    let run = l["run"].as_str().unwrap_or("");
    let _ = ctx.db.exec("UPDATE native_runs SET cleanup=?2 WHERE id=?1", params![run, result.to_string()]);
    step(ctx, run, "release", &format!("Lease {id} ended: {state} ({})", result["why"].as_str().unwrap_or("")), state == "released", None);
    if state == "released" {
        if let Some(res) = l["resource"].as_str() {
            crate::reaper::release(ctx, res);
        }
    } else {
        ctx.log_event("native:release_failed", l["agent"].as_str(), result);
    }
    ctx.emit("native:changed", json!({"lease": id}));
}

/// Leases past their time. The runner's own watchdog has normally already ended them; this
/// makes Philium's record and the reaper agree, and retries a release the runner missed.
async fn expire_leases(ctx: &Arc<Ctx>) {
    let Ok(rows) = ctx.db.query("SELECT id FROM native_leases WHERE state='active' AND expires<?1", [now()]) else { return };
    for r in rows {
        if let Some(id) = r["id"].as_str() {
            let _ = release_lease(ctx, id, "timed out").await;
        }
    }
}

/// The owning agent stopped, failed or was removed: end every lease it holds and destroy its
/// fixtures. Called from `agents::stop` on any thread.
pub fn on_agent_end(ctx: &Arc<Ctx>, agent: &str) {
    let Ok(leases) = ctx.db.query("SELECT id FROM native_leases WHERE agent=?1 AND state='active'", [agent]) else { return };
    let Ok(fixtures) = ctx.db.query("SELECT id FROM native_fixtures WHERE agent=?1 AND state NOT IN ('destroyed')", [agent]) else { return };
    if leases.is_empty() && fixtures.is_empty() {
        return;
    }
    let ctx = ctx.clone();
    let ids: Vec<String> = leases.iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect();
    let fids: Vec<String> = fixtures.iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect();
    tauri::async_runtime::spawn(async move {
        for id in ids {
            let _ = release_lease(&ctx, &id, "owning agent ended").await;
        }
        for f in fids {
            let _ = crate::native_fixture::destroy(&ctx, &f).await;
        }
    });
}

/// Reaper teardown (blocking). A lease the runner already ended counts as released.
pub fn reaper_destroy(ctx: &Arc<Ctx>, kind: &str, handle: &str) -> Result<(), String> {
    match kind {
        "native_lease" => {
            let Ok(l) = lease_row(ctx, handle) else { return Ok(()) };
            if l["state"].as_str() != Some("active") {
                return Ok(());
            }
            let rid = l["runner"].as_str().unwrap_or("").to_string();
            if let Some(vm) = crate::native_vm::vm_of_runner(ctx, &rid) {
                let r = crate::native_vm::destroy_blocking(ctx, &vm);
                let _ = ctx.db.exec(
                    "UPDATE native_leases SET state=?2, released=?3, release_result=?4 WHERE id=?1",
                    params![handle, if r.is_ok() { "released" } else { "release_failed" }, now(), json!({"why": "reaper", "vm": vm, "error": r.as_ref().err()}).to_string()],
                );
                return r;
            }
            let runner = Runner::load(ctx, &rid)?;
            let v = runner.release_blocking(handle)?;
            let ok = v["ok"] == true;
            let _ = ctx.db.exec(
                "UPDATE native_leases SET state=?2, released=?3, release_result=?4 WHERE id=?1",
                params![handle, if ok { "released" } else { "release_failed" }, now(), json!({"why": "reaper", "runner": v}).to_string()],
            );
            if ok { Ok(()) } else { Err(format!("runner release reported errors: {}", v["errors"])) }
        }
        "native_fixture" => {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            let c = ctx.clone();
            let h = handle.to_string();
            let v = std::thread::spawn(move || rt.block_on(crate::native_fixture::destroy(&c, &h)))
                .join()
                .map_err(|_| "fixture teardown panicked".to_string())??;
            if v["errors"].as_array().is_some_and(|e| !e.is_empty()) {
                return Err(format!("fixture teardown left errors: {}", v["errors"]));
            }
            Ok(())
        }
        "native_vm" => crate::native_vm::destroy_blocking(ctx, handle),
        _ => Err(format!("No native teardown for {kind}")),
    }
}

// ---------------------------------------------------------------- evidence

fn run_dir(ctx: &Ctx, run: &str) -> PathBuf {
    ctx.data_dir.join("native").join(run)
}

/// One step of a run. `text` is redacted before it is stored. Returns the step id.
pub(crate) fn step(ctx: &Ctx, run: &str, kind: &str, text: &str, ok: bool, png: Option<&[u8]>) -> String {
    let secrets = known_secrets(ctx);
    let id = new_id();
    let dir = run_dir(ctx, run);
    let _ = std::fs::create_dir_all(&dir);
    let red = redact_with(text, &secrets);
    let mut file = None;
    if let Some(bytes) = png {
        let p = dir.join(format!("{}-{id}.png", now()));
        if std::fs::write(&p, bytes).is_ok() {
            file = Some(p.to_string_lossy().into_owned());
        }
    } else if red.len() > 300 {
        let p = dir.join(format!("{}-{id}.txt", now()));
        if std::fs::write(&p, &red).is_ok() {
            file = Some(p.to_string_lossy().into_owned());
        }
    }
    let summary: String = red.chars().take(300).collect();
    let _ = ctx.db.exec(
        "INSERT INTO native_steps(id,run,ts,kind,summary,ok,file) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![id, run, now(), kind, summary, ok as i64, file],
    );
    id
}

fn run_detail(ctx: &Ctx, id: &str) -> Result<Value, String> {
    let mut r = ctx.db.query("SELECT * FROM native_runs WHERE id=?1", [id])?.pop().ok_or("No such run")?;
    r["provenance"] = jtext(&r["provenance"]);
    r["cleanup"] = jtext(&r["cleanup"]);
    r["artifact"] = jtext(&r["artifact"]);
    let steps = ctx.db.query("SELECT id,ts,kind,summary,ok,file FROM native_steps WHERE run=?1 ORDER BY ts", [id])?;
    let cases = ctx.db.query("SELECT id,name,platform,status,assertions,evidence,missing,review_item,accepted FROM native_cases WHERE run=?1 ORDER BY created", [id])?;
    let lease = r["lease"].as_str().and_then(|l| lease_row(ctx, l).ok());
    Ok(json!({"run": r, "lease": lease, "steps": steps, "cases": cases, "dir": run_dir(ctx, id)}))
}

// ---------------------------------------------------------------- agent tools

fn t(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({"name": name, "description": desc, "inputSchema": {"type": "object", "properties": props, "required": required}})
}

pub fn mcp_tools() -> Vec<Value> {
    let s = json!({"type": "string"});
    let i = json!({"type": "integer"});
    let b = json!({"type": "boolean"});
    let arr = json!({"type": "array", "items": {"type": "string"}});
    let obj = json!({"type": "object"});
    vec![
        t("native_status", "Native desktop testing: registered macOS/Windows runners, the approved Adaptive test workspace, active leases, and exactly what a person still has to set up. Native acceptance runs only on these real machines; a container, mock or bare database is never native acceptance.", json!({}), &[]),
        t("native_lease", "Native desktop testing: action acquire {os: macos|windows, timeout_min (default 60, max 240)} gives you exclusive use of one runner with a clean app profile (for macOS, when no registered Mac is free, Philium starts a fresh macOS VM just for you and deletes it on release; the first ever acquire may answer that the VM image is still being prepared, so call again later); ready proves a real window opens and receives typed input (required before a case can pass); info; release (also happens on timeout or when you stop).", json!({"action": s, "os": s, "timeout_min": i, "runner": s, "lease_id": s}), &["action"]),
        t("native_exec", "Run a command on your lease (argv list, cwd relative to the lease work folder). Signing and publishing are refused; signing credentials are stripped. installer runs an approved pinned installer by name. background returns proc_id; then action status|output|kill with proc_id.", json!({"argv": arr, "cwd": s, "env": obj, "timeout_s": i, "background": b, "installer": s, "proc_id": s, "action": s, "lease_id": s}), &[]),
        t("native_checkout", "Send the exact commit of your checkout (default HEAD, or sha) to your lease as a git bundle and check it out in the lease folder `src`. Records the SHA and bundle digest in the run. GitHub is never contacted.", json!({"sha": s, "dir": s, "lease_id": s}), &[]),
        t("native_gui", "GUI on your lease: action windows {pid?,title?} | tree {window,depth?,max_nodes?} | click {window,path? | x,y} | type {text} | key {combo, e.g. cmd+q} | focus {window} | screenshot {window?} | launch {path,args?} | quit {proc_id} | artifact {path} (record a built package digest). Screenshots are saved as run evidence and returned as images.", json!({"action": s, "window": s, "path": s, "x": i, "y": i, "count": i, "text": s, "combo": s, "depth": i, "max_nodes": i, "pid": i, "title": s, "args": arr, "proc_id": s, "lease_id": s}), &["action"]),
        t("native_fixture", "Adaptive test fixtures in the approved test workspace: create {engines?: [postgres, mysql]} builds per-engine databases with a distinct marker, scoped allow/deny authorizations and proxy+legacy endpoints for the test user, and writes the desktop sign-in to your lease; describe {fixture_id}; destroy {fixture_id}. Returns names and markers only, never credentials.", json!({"action": s, "fixture_id": s, "engines": arr, "workspace": s, "run_id": s}), &["action"]),
        t("native_case", "Record one native acceptance case on your run: name, platform, status pass|fail|blocked, assertions [{what, expected, observed, ok}], evidence (step ids or notes), missing (for blocked: exactly what is missing). In a PR review it becomes a `native` checklist item; pass only counts with a proven-ready lease on the reviewed head SHA.", json!({"name": s, "platform": s, "status": s, "assertions": {"type": "array", "items": obj}, "evidence": arr, "missing": s, "run_id": s}), &["name", "status"]),
    ]
}

fn agent_repo(ctx: &Ctx, agent: &str) -> Option<String> {
    crate::agents::get_row(ctx, agent).and_then(|r| r["repo_id"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
}

fn screenshot_result(text: String, png_b64: &str) -> Value {
    json!({"__mcp_content": [{"type": "text", "text": text}, {"type": "image", "data": png_b64, "mimeType": "image/png"}]})
}

pub async fn mcp_call(ctx: &Arc<Ctx>, agent: &str, _agent_name: &str, strict: bool, name: &str, a: Value) -> Result<Value, String> {
    if strict {
        return Err("Native desktop testing is not available to Strict agents".into());
    }
    let repo = agent_repo(ctx, agent);
    let secrets = known_secrets(ctx);
    let out = match name {
        "native_status" => status(ctx, repo.as_deref()).await,
        "native_lease" => match a["action"].as_str().unwrap_or("") {
            "acquire" => acquire(ctx, agent, repo.as_deref(), &a).await,
            "ready" => ready(ctx, agent, &a).await,
            "info" => {
                let l = my_lease(ctx, agent, a["lease_id"].as_str())?;
                let runner = Runner::load(ctx, l["runner"].as_str().unwrap_or(""))?;
                let info = runner.get("/v1/info").await?;
                Ok(json!({"lease": {"id": l["id"], "run": l["run"], "ready": l["ready"], "expires_in_s": (l["expires"].as_i64().unwrap_or(0) - now()) / 1000}, "runner": info}))
            }
            "release" => {
                let l = my_lease(ctx, agent, a["lease_id"].as_str())?;
                release_lease(ctx, l["id"].as_str().unwrap_or(""), "released by the agent").await
            }
            other => Err(format!("unknown action `{other}` (acquire, ready, info, release)")),
        },
        "native_exec" => exec(ctx, agent, &a).await,
        "native_checkout" => checkout(ctx, agent, &a).await,
        "native_gui" => gui(ctx, agent, a).await,
        "native_fixture" => crate::native_fixture::mcp(ctx, agent, repo.as_deref(), &a).await,
        "native_case" => crate::native_fixture::record_case(ctx, agent, &a),
        _ => Err(format!("unknown tool {name}")),
    };
    out.map(|v| redact_value(&v, &secrets)).map_err(|e| redact_with(&e, &secrets))
}

async fn lease_runner(ctx: &Arc<Ctx>, agent: &str, a: &Value) -> Result<(Value, Runner), String> {
    let l = my_lease(ctx, agent, a["lease_id"].as_str())?;
    if l["expires"].as_i64().unwrap_or(0) < now() {
        let _ = release_lease(ctx, l["id"].as_str().unwrap_or(""), "timed out").await;
        return Err("Your lease timed out and was released; acquire a new one".into());
    }
    let runner = Runner::load(ctx, l["runner"].as_str().unwrap_or(""))?;
    Ok((l, runner))
}

async fn ready(ctx: &Arc<Ctx>, agent: &str, a: &Value) -> Result<Value, String> {
    let (l, runner) = lease_runner(ctx, agent, a).await?;
    let id = l["id"].as_str().unwrap_or("");
    let run = l["run"].as_str().unwrap_or("");
    let r = runner.post("/v1/ready", json!({"lease_id": id}), Duration::from_secs(120)).await;
    let (ok, detail, png) = match &r {
        Ok(v) => (v["ok"] == true, v.clone(), v["png_b64"].as_str().map(str::to_string)),
        Err(e) => (false, json!({"error": e}), None),
    };
    let bytes = png.as_deref().and_then(|p| base64::engine::general_purpose::STANDARD.decode(p).ok());
    let mut d = detail.clone();
    d.as_object_mut().map(|o| o.remove("png_b64"));
    let sid = step(ctx, run, "ready", &format!("Readiness: ok={ok} {d}"), ok, bytes.as_deref());
    ctx.db.exec("UPDATE native_leases SET ready=?2, ready_detail=?3 WHERE id=?1", params![id, ok as i64, d.to_string()])?;
    let text = format!("ready={ok} window_opened={} input_received={} step={sid} {}", d["window_opened"], d["input_received"], d["detail"].as_str().or(d["error"].as_str()).unwrap_or(""));
    Ok(match png {
        Some(p) => screenshot_result(text, &p),
        None => json!({"ready": ok, "detail": d, "step": sid}),
    })
}

async fn exec(ctx: &Arc<Ctx>, agent: &str, a: &Value) -> Result<Value, String> {
    let (l, runner) = lease_runner(ctx, agent, a).await?;
    let id = l["id"].as_str().unwrap_or("").to_string();
    let run = l["run"].as_str().unwrap_or("").to_string();
    if let Some(pid) = a["proc_id"].as_str() {
        let action = a["action"].as_str().unwrap_or("status");
        let v = runner.post("/v1/proc", json!({"lease_id": id, "proc_id": pid, "action": action}), Duration::from_secs(30)).await?;
        if action == "output" || v["running"] == false {
            step(ctx, &run, "proc", &format!("proc {pid} {action}: exit={} stdout={} stderr={}", v["exit_code"], v["stdout"].as_str().unwrap_or(""), v["stderr"].as_str().unwrap_or("")), v["exit_code"].as_i64() == Some(0) || v["running"] == true, None);
        }
        return Ok(v);
    }
    let mut body = json!({"lease_id": id});
    for k in ["argv", "cwd", "env", "timeout_s", "background", "installer"] {
        if !a[k].is_null() {
            body[k] = a[k].clone();
        }
    }
    let wait = a["timeout_s"].as_u64().unwrap_or(600).clamp(1, 3600) + 30;
    let what = a["installer"].as_str().map(|i| format!("installer {i}")).unwrap_or_else(|| str_list(&a["argv"]).join(" "));
    let r = runner.post("/v1/exec", body, Duration::from_secs(wait)).await;
    match &r {
        Ok(v) if v["proc_id"].is_string() => {
            step(ctx, &run, "exec", &format!("$ {what} (background {})", v["proc_id"]), true, None);
        }
        Ok(v) => {
            let text = format!("$ {what}\nexit={} timed_out={} ms={}\n--- stdout\n{}\n--- stderr\n{}", v["exit_code"], v["timed_out"], v["duration_ms"], v["stdout"].as_str().unwrap_or(""), v["stderr"].as_str().unwrap_or(""));
            step(ctx, &run, "exec", &text, v["exit_code"].as_i64() == Some(0), None);
        }
        Err(e) => {
            step(ctx, &run, "exec", &format!("$ {what}\nrefused or failed: {e}"), false, None);
        }
    }
    r.map(|mut v| {
        for k in ["stdout", "stderr"] {
            if let Some(s) = v[k].as_str() {
                v[k] = json!(cap(s));
            }
        }
        v
    })
}

async fn git_out(dir: &std::path::Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let o = tokio::process::Command::new("git").args(args).current_dir(dir).output().await.map_err(|e| e.to_string())?;
    if o.status.success() {
        Ok(o.stdout)
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

async fn checkout(ctx: &Arc<Ctx>, agent: &str, a: &Value) -> Result<Value, String> {
    let rt = crate::agents::runtime(agent).ok_or("agent not running")?;
    let base = rt.cwd.canonicalize().map_err(|e| e.to_string())?;
    let dir = match a["dir"].as_str().filter(|d| !d.is_empty()) {
        Some(d) => {
            let p = base.join(d).canonicalize().map_err(|e| format!("dir {d}: {e}"))?;
            if !p.starts_with(&base) {
                return Err("dir must be inside your workspace".into());
            }
            p
        }
        None => base,
    };
    let want = a["sha"].as_str().unwrap_or("HEAD");
    if want.starts_with('-') {
        return Err("sha must be a commit".into());
    }
    let sha = String::from_utf8_lossy(&git_out(&dir, &["rev-parse", "--verify", &format!("{want}^{{commit}}")]).await?).trim().to_string();
    let (l, runner) = lease_runner(ctx, agent, a).await?;
    let lease = l["id"].as_str().unwrap_or("").to_string();
    let run = l["run"].as_str().unwrap_or("").to_string();
    // A bundle needs a ref: make a throwaway one at the exact commit, bundle it, then drop it.
    let tmp_ref = format!("refs/philium-native/{}", new_id());
    git_out(&dir, &["update-ref", &tmp_ref, &sha]).await?;
    let scratch = ctx.data_dir.join("native").join(&run);
    std::fs::create_dir_all(&scratch).map_err(|e| e.to_string())?;
    let bundle = scratch.join(format!("{sha}.bundle"));
    let made = git_out(&dir, &["bundle", "create", &bundle.to_string_lossy(), &tmp_ref]).await;
    let _ = git_out(&dir, &["update-ref", "-d", &tmp_ref]).await;
    made?;
    let bytes = tokio::fs::read(&bundle).await.map_err(|e| e.to_string())?;
    let _ = tokio::fs::remove_file(&bundle).await;
    let digest = sha256_hex(&bytes);
    let size = bytes.len();
    let up = runner.upload(&lease, &format!("{sha}.bundle"), bytes).await?;
    let remote = up["path"].as_str().ok_or("runner did not return the bundle path")?.to_string();
    let steps: [Vec<String>; 3] = [
        vec!["git".into(), "init".into(), "-q".into(), "src".into()],
        vec!["git".into(), "-C".into(), "src".into(), "fetch".into(), "-q".into(), remote.clone(), format!("{tmp_ref}:refs/heads/philium-head")],
        vec!["git".into(), "-C".into(), "src".into(), "checkout".into(), "-q".into(), "--detach".into(), sha.clone()],
    ];
    for argv in steps {
        let v = runner.post("/v1/exec", json!({"lease_id": lease, "argv": argv, "timeout_s": 600}), Duration::from_secs(660)).await?;
        if v["exit_code"].as_i64() != Some(0) {
            step(ctx, &run, "checkout", &format!("$ {}\n{}", argv.join(" "), v["stderr"].as_str().unwrap_or("")), false, None);
            return Err(format!("checkout step failed: {} -> {}", argv.join(" "), v["stderr"].as_str().unwrap_or("").trim()));
        }
    }
    let head = runner.post("/v1/exec", json!({"lease_id": lease, "argv": ["git", "-C", "src", "rev-parse", "HEAD"]}), Duration::from_secs(60)).await?;
    let got = head["stdout"].as_str().unwrap_or("").trim().to_string();
    if got != sha {
        return Err(format!("The lease checked out {got}, not {sha}"));
    }
    ctx.db.exec("UPDATE native_runs SET head_sha=?2, bundle_sha256=?3 WHERE id=?1", params![run, sha, digest])?;
    step(ctx, &run, "checkout", &format!("Checked out {sha} in src (bundle sha256 {digest}, {size} bytes)"), true, None);
    Ok(json!({"sha": sha, "bundle_sha256": digest, "bytes": size, "dir": "src"}))
}

async fn gui(ctx: &Arc<Ctx>, agent: &str, a: Value) -> Result<Value, String> {
    let (l, runner) = lease_runner(ctx, agent, &a).await?;
    let lease = l["id"].as_str().unwrap_or("").to_string();
    let run = l["run"].as_str().unwrap_or("").to_string();
    let action = a["action"].as_str().unwrap_or("").to_string();
    if action == "artifact" {
        let path = a["path"].as_str().ok_or("artifact needs path (inside the lease)")?;
        let h = runner.post("/v1/hash", json!({"lease_id": lease, "path": path}), Duration::from_secs(600)).await?;
        let art = json!({"path": h["path"], "sha256": h["sha256"], "bytes": h["bytes"]});
        ctx.db.exec("UPDATE native_runs SET artifact=?2 WHERE id=?1", params![run, art.to_string()])?;
        step(ctx, &run, "artifact", &format!("Artifact {} sha256 {} ({} bytes)", h["path"], h["sha256"], h["bytes"]), true, None);
        return Ok(art);
    }
    let mut body = a.clone();
    body["lease_id"] = json!(lease);
    let r = runner.post("/v1/gui", body, Duration::from_secs(120)).await;
    let summary = {
        let mut p = a.clone();
        p.as_object_mut().map(|o| {
            o.remove("lease_id");
            o.remove("action");
        });
        format!("gui {action} {p}")
    };
    match r {
        Ok(v) if action == "screenshot" => {
            let b64 = v["png_b64"].as_str().unwrap_or("");
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())?;
            let sid = step(ctx, &run, "screenshot", &summary, true, Some(&bytes));
            Ok(screenshot_result(format!("screenshot {}x{} saved as step {sid}", v["w"], v["h"]), b64))
        }
        Ok(v) => {
            // Window lists and trees are large and not evidence by themselves: keep a summary.
            let brief = match action.as_str() {
                "windows" => format!("{} windows", v.as_array().map_or(0, |x| x.len())),
                "tree" => "tree read".to_string(),
                _ => v.to_string(),
            };
            step(ctx, &run, "gui", &format!("{summary} -> {brief}"), true, None);
            Ok(v)
        }
        Err(e) => {
            step(ctx, &run, "gui", &format!("{summary} -> {e}"), false, None);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------- shared for fixtures/cases

pub(crate) fn lease_of_run(ctx: &Ctx, run: &str) -> Option<Value> {
    ctx.db.query("SELECT * FROM native_leases WHERE run=?1", [run]).ok()?.pop()
}

pub(crate) async fn write_lease_file(ctx: &Arc<Ctx>, lease: &Value, path: &str, content: &[u8]) -> Result<Value, String> {
    let runner = Runner::load(ctx, lease["runner"].as_str().unwrap_or(""))?;
    runner
        .post("/v1/file", json!({"lease_id": lease["id"], "path": path, "content_b64": base64::engine::general_purpose::STANDARD.encode(content), "mode": "600"}), Duration::from_secs(60))
        .await
}

pub(crate) fn secrets_for_redaction(ctx: &Ctx) -> Vec<String> {
    known_secrets(ctx)
}

pub(crate) fn my_run(ctx: &Ctx, agent: &str, run: Option<&str>) -> Result<Value, String> {
    let rows = ctx.db.query("SELECT * FROM native_runs WHERE agent=?1 ORDER BY created DESC LIMIT 20", [agent])?;
    match run {
        Some(r) => rows.into_iter().find(|x| x["id"].as_str() == Some(r)).ok_or_else(|| "That run is not yours".into()),
        None => rows.into_iter().next().ok_or_else(|| "You have no native run yet: acquire a lease first".into()),
    }
}

#[cfg(test)]
#[path = "native_tests.rs"]
mod tests;
