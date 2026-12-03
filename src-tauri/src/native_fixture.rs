//! Native E2E fixtures (Adaptive recipe) and acceptance cases. See `docs/NATIVE-E2E.md`.
//!
//! A fixture is a list of objects recorded as they are created, so `destroy` deletes exactly
//! those, in reverse order, even after a partial failure. Database setup runs locally with
//! `psql`/`mysql`, or the official client image through Docker. Passwords travel in the
//! environment, never in arguments, and never appear in any output.

use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;
use serde_json::{json, Value};

use crate::ctx::Ctx;
use crate::db::{new_id, now};
use crate::native::{redact_with, step};

const ENGINES: [&str; 2] = ["postgres", "mysql"];

/// Where Adaptive's desktop app and CLI read the signed-in contexts. This is part of the Adaptive
/// recipe itself (other recipes would write their own sign-in); the runner only allows it when the
/// test machine lists that folder as a reset path, so it is restored after every lease.
const ADAPTIVE_SIGNIN_PATH: &str = "~/.adaptive/token";

/// Folders a Philium-made test VM lets the recipe write into. The VM itself is thrown away after
/// each lease, so these only need to cover the sign-in the fixture writes.
pub(crate) fn signin_reset_paths() -> Vec<String> {
    ADAPTIVE_SIGNIN_PATH.rsplit_once('/').map(|(dir, _)| vec![dir.to_string()]).unwrap_or_default()
}

/// Tests: a folder holding fake `psql`/`mysql` scripts, used instead of PATH.
#[cfg(test)]
pub(crate) static TEST_CLIENT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

fn jtext(v: &Value) -> Value {
    v.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null)
}

fn pw() -> String {
    // Letters and digits only, so it is safe in YAML, SQL literals and env vars.
    use rand::{distributions::Alphanumeric, Rng};
    rand::thread_rng().sample_iter(&Alphanumeric).take(32).map(char::from).collect()
}

fn prefix() -> String {
    use rand::Rng;
    const A: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut r = rand::thread_rng();
    format!("phx{}", (0..8).map(|_| A[r.gen_range(0..A.len())] as char).collect::<String>())
}

// ---------------------------------------------------------------- Adaptive API

pub(crate) struct Adaptive {
    base: String,
    token: String,
}

impl Adaptive {
    pub fn load(ctx: &Ctx, ws: &Value) -> Result<Adaptive, String> {
        let id = ws["id"].as_str().unwrap_or("");
        let token = crate::secrets::get(&format!("native.workspace.{id}.service_token")).ok_or("The workspace service token is missing; register the workspace again")?;
        let _ = ctx;
        Ok(Adaptive { base: format!("{}/api/v1/terraform", ws["url"].as_str().unwrap_or("").trim_end_matches('/')), token })
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let r = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| e.to_string())?
            .post(format!("{}{path}", self.base))
            // Adaptive service tokens go raw in Authorization, without "Bearer".
            .header("Authorization", &self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Adaptive unreachable: {}", e.without_url()))?;
        let status = r.status();
        let text = r.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::String(text.chars().take(300).collect()));
        if status.is_success() {
            Ok(v)
        } else {
            Err(format!("Adaptive {path} answered {}: {}", status.as_u16(), v))
        }
    }
}

// ---------------------------------------------------------------- database setup

/// Run SQL as the backend admin. `sql` holds generated identifiers and random passwords only.
async fn admin_sql(engine: &str, b: &Value, admin_pw: &str, db: Option<&str>, sql: &str) -> Result<String, String> {
    let host = b["host"].as_str().unwrap_or("");
    let port = b["port"].as_u64().unwrap_or(0).to_string();
    let user = b["admin_user"].as_str().unwrap_or("");
    let database = db.or(b["database"].as_str()).unwrap_or("");
    let (prog, env_key, mut args): (&str, &str, Vec<String>) = match engine {
        "postgres" => ("psql", "PGPASSWORD", vec!["-X".into(), "-q".into(), "-v".into(), "ON_ERROR_STOP=1".into(), "-h".into(), host.into(), "-p".into(), port, "-U".into(), user.into(), "-d".into(), database.into(), "-f".into(), "-".into()]),
        _ => ("mysql", "MYSQL_PWD", vec!["--protocol=TCP".into(), "-h".into(), host.into(), "-P".into(), port, "-u".into(), user.into(), "--batch".into()]),
    };
    if engine == "mysql" && db.is_some() {
        args.push(database.into());
    }
    let local = which(prog);
    let mut cmd = match &local {
        Some(p) => {
            let mut c = tokio::process::Command::new(p);
            c.args(&args);
            c
        }
        None => {
            // No local client: the official image, with the password passed by name only.
            let docker = which("docker").ok_or_else(|| format!("Neither {prog} nor docker is installed on this Mac"))?;
            // Untagged official image: always the latest client, nothing to go stale.
            let image = if engine == "postgres" { "postgres" } else { "mysql" };
            let mut c = tokio::process::Command::new(docker);
            c.args(["run", "--rm", "-i", "--network", "host", "-e", env_key, image, prog]).args(&args);
            c
        }
    };
    cmd.env(env_key, admin_pw).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(sql.as_bytes()).await.map_err(|e| e.to_string())?;
    }
    let out = tokio::time::timeout(Duration::from_secs(120), child.wait_with_output()).await.map_err(|_| format!("{prog} timed out"))?.map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{prog}: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

fn which(prog: &str) -> Option<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(p) = TEST_CLIENT.lock().ok().and_then(|g| g.clone()) {
        return Some(p.join(prog)).filter(|x| x.is_file());
    }
    // PATH is the person's login-shell PATH (main.rs adopts it at startup), so no install
    // locations are guessed here.
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.join(prog))
        .find(|p| p.is_file())
}

// ---------------------------------------------------------------- fixture records

fn record(ctx: &Ctx, fid: &str, obj: Value) -> Result<(), String> {
    let row = ctx.db.query("SELECT objects FROM native_fixtures WHERE id=?1", [fid])?.pop().ok_or("fixture vanished")?;
    let mut list = jtext(&row["objects"]).as_array().cloned().unwrap_or_default();
    list.push(obj);
    ctx.db.exec("UPDATE native_fixtures SET objects=?2 WHERE id=?1", params![fid, Value::Array(list).to_string()])?;
    Ok(())
}

fn approved_workspace(ctx: &Ctx, name: Option<&str>, repo: Option<&str>) -> Result<Value, String> {
    let rows = ctx.db.query("SELECT * FROM native_workspaces WHERE approved=1 ORDER BY name", [])?;
    let allowed = |w: &Value| {
        let l: Vec<String> = jtext(&w["allowed_repos"]).as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
        l.is_empty() || repo.is_some_and(|r| l.iter().any(|x| x == r))
    };
    rows.into_iter()
        .filter(|w| name.map_or(true, |n| w["name"].as_str() == Some(n) || w["id"].as_str() == Some(n)))
        .find(allowed)
        .ok_or_else(|| "Blocked: no approved Adaptive test workspace is registered for this repo. A person must run native.workspace_register and native.workspace_approve (docs/NATIVE-E2E.md step 3).".into())
}

pub async fn mcp(ctx: &Arc<Ctx>, agent: &str, repo: Option<&str>, a: &Value) -> Result<Value, String> {
    match a["action"].as_str().unwrap_or("") {
        "create" => create(ctx, agent, repo, a).await,
        "describe" => {
            let f = own_fixture(ctx, agent, a)?;
            Ok(json!({"fixture_id": f["id"], "state": f["state"], "describe": jtext(&f["describe"]), "cleanup": jtext(&f["cleanup"])}))
        }
        "destroy" => {
            let f = own_fixture(ctx, agent, a)?;
            destroy(ctx, f["id"].as_str().unwrap_or("")).await
        }
        other => Err(format!("unknown action `{other}` (create, describe, destroy)")),
    }
}

fn own_fixture(ctx: &Ctx, agent: &str, a: &Value) -> Result<Value, String> {
    let id = a["fixture_id"].as_str().ok_or("missing `fixture_id`")?;
    ctx.db.query("SELECT * FROM native_fixtures WHERE id=?1 AND agent=?2", params![id, agent])?.pop().ok_or_else(|| "That fixture is not yours".into())
}

async fn create(ctx: &Arc<Ctx>, agent: &str, repo: Option<&str>, a: &Value) -> Result<Value, String> {
    let ws = approved_workspace(ctx, a["workspace"].as_str(), repo)?;
    let run = crate::native::my_run(ctx, agent, a["run_id"].as_str())?;
    let lease = crate::native::lease_of_run(ctx, run["id"].as_str().unwrap_or("")).filter(|l| l["state"].as_str() == Some("active")).ok_or("Your run's lease is not active: acquire a lease first, the fixture signs the desktop in on it")?;
    let backends = jtext(&ws["backends"]);
    let wanted: Vec<&str> = match a["engines"].as_array() {
        Some(list) => list.iter().filter_map(Value::as_str).filter(|e| ENGINES.contains(e)).collect(),
        None => ENGINES.iter().copied().filter(|e| !backends[*e].is_null()).collect(),
    };
    if wanted.is_empty() {
        return Err("No requested engine has a registered backend in the test workspace".into());
    }
    for e in &wanted {
        if backends[*e].is_null() {
            return Err(format!("Blocked: the test workspace has no {e} backend registered"));
        }
    }
    let fid = new_id();
    let px = prefix();
    let run_id = run["id"].as_str().unwrap_or("").to_string();
    ctx.db.exec(
        "INSERT INTO native_fixtures(id,workspace,agent,run,prefix,state,created) VALUES(?1,?2,?3,?4,?5,'creating',?6)",
        params![fid, ws["id"].as_str(), agent, run_id, px, now()],
    )?;
    let res = crate::reaper::register(ctx, Some(agent), "native_fixture", &fid, json!({"prefix": px, "workspace": ws["name"]}));
    let _ = ctx.db.exec("UPDATE native_runs SET fixture=?2 WHERE id=?1", params![run_id, fid]);
    match build(ctx, &fid, &px, &ws, &backends, &wanted, &lease).await {
        Ok(describe) => {
            ctx.db.exec("UPDATE native_fixtures SET state='ready', describe=?2 WHERE id=?1", params![fid, describe.to_string()])?;
            step(ctx, &run_id, "fixture", &format!("Fixture {fid} ready: {}", describe["endpoints"]), true, None);
            Ok(json!({"fixture_id": fid, "describe": describe}))
        }
        Err(e) => {
            let cleanup = destroy(ctx, &fid).await.unwrap_or_else(|d| json!({"error": d}));
            let secrets = crate::native::secrets_for_redaction(ctx);
            let msg = redact_with(&e, &secrets);
            step(ctx, &run_id, "fixture", &format!("Fixture create failed: {msg}; cleanup {cleanup}"), false, None);
            let _ = res;
            Err(format!("Fixture create failed: {msg}. Cleanup: {cleanup}"))
        }
    }
}

async fn build(ctx: &Arc<Ctx>, fid: &str, px: &str, ws: &Value, backends: &Value, engines: &[&str], lease: &Value) -> Result<Value, String> {
    let api = Adaptive::load(ctx, ws)?;
    let wsid = ws["id"].as_str().unwrap_or("");
    let email = ws["test_user_email"].as_str().unwrap_or("");
    let mut endpoints = Vec::new();
    let mut engines_out = json!({});
    for engine in engines {
        let b = &backends[*engine];
        let admin_pw = crate::secrets::get(&format!("native.workspace.{wsid}.{engine}_admin_password")).ok_or("backend admin password missing from the vault")?;
        let db = format!("{px}_{}", if *engine == "postgres" { "pg" } else { "my" });
        let svc = format!("{db}_svc");
        let svc_pw = pw();
        // Keep the generated credential in the vault while the fixture lives: teardown and
        // redaction need it, and it never leaves Philium except to Adaptive.
        crate::secrets::set(&format!("native.fixture.{fid}.{engine}"), &svc_pw)?;
        let marker = format!("{px}-{engine}-marker");
        // 1. Database, service role (Adaptive's resource credential) and the marker table.
        if *engine == "postgres" {
            admin_sql(engine, b, &admin_pw, None, &format!("CREATE DATABASE \"{db}\";")).await?;
            record(ctx, fid, json!({"type": "database", "engine": engine, "name": db}))?;
            admin_sql(engine, b, &admin_pw, None, &format!("CREATE ROLE \"{svc}\" LOGIN CREATEROLE PASSWORD '{svc_pw}';")).await?;
            record(ctx, fid, json!({"type": "role", "engine": engine, "name": svc}))?;
            admin_sql(engine, b, &admin_pw, Some(&db), &format!(
                "CREATE TABLE public.philium_marker(id int PRIMARY KEY, marker text NOT NULL);\n\
                 INSERT INTO public.philium_marker VALUES (1, '{marker}');\n\
                 GRANT ALL ON DATABASE \"{db}\" TO \"{svc}\" WITH GRANT OPTION;\n\
                 GRANT USAGE ON SCHEMA public TO \"{svc}\" WITH GRANT OPTION;\n\
                 GRANT ALL ON ALL TABLES IN SCHEMA public TO \"{svc}\" WITH GRANT OPTION;"
            )).await?;
        } else {
            admin_sql(engine, b, &admin_pw, None, &format!("CREATE DATABASE `{db}`;")).await?;
            record(ctx, fid, json!({"type": "database", "engine": engine, "name": db}))?;
            admin_sql(engine, b, &admin_pw, None, &format!(
                "CREATE USER '{svc}'@'%' IDENTIFIED BY '{svc_pw}';\n\
                 GRANT ALL PRIVILEGES ON `{db}`.* TO '{svc}'@'%' WITH GRANT OPTION;\n\
                 GRANT CREATE USER ON *.* TO '{svc}'@'%';"
            )).await?;
            record(ctx, fid, json!({"type": "role", "engine": engine, "name": svc}))?;
            admin_sql(engine, b, &admin_pw, Some(&db), &format!(
                "CREATE TABLE philium_marker(id int PRIMARY KEY, marker varchar(128) NOT NULL);\n\
                 INSERT INTO philium_marker VALUES (1, '{marker}');"
            )).await?;
        }
        // 2. Adaptive resource.
        let resource = format!("{px}-{engine}");
        let host = b["adaptive_host"].as_str().unwrap_or("");
        let port = b["adaptive_port"].as_u64().unwrap_or(0).to_string();
        let ssl = b["ssl_mode"].as_str().unwrap_or("disable");
        let mut config = serde_yaml::Mapping::new();
        let mut put = |k: &str, v: serde_yaml::Value| {
            config.insert(serde_yaml::Value::String(k.into()), v);
        };
        put("name", resource.clone().into());
        put("username", svc.clone().into());
        put("password", svc_pw.clone().into());
        put("databaseName", db.clone().into());
        put("hostname", host.into());
        put("port", port.into());
        put("sslMode", ssl.into());
        put("rootCert", "".into());
        if *engine == "postgres" {
            put("crtText", "".into());
            put("keyText", "".into());
        } else {
            put("clientCert", "".into());
            put("clientKey", "".into());
            put("oldVersion", false.into());
        }
        let yaml = serde_yaml::to_string(&config).map_err(|e| e.to_string())?;
        let r = api.post("/resource/create", json!({"integrationType": engine, "name": resource, "config": yaml, "userTags": [format!("philium_fixture={px}")]})).await?;
        let rid = r["id"].as_str().ok_or("Adaptive resource create returned no id")?.to_string();
        record(ctx, fid, json!({"type": "adaptive_resource", "id": rid, "name": resource}))?;
        // 3. Authorization: read the marker, never delete or drop.
        let auth = format!("{px}-{engine}-select");
        let perms = if *engine == "postgres" {
            format!("allow:\n  - database: {db}\n    schema: [public]\n    objects: [public.philium_marker]\n    privileges: [SELECT]\ndeny:\n  - database: {db}\n    schema: [public]\n    objects: [public.philium_marker]\n    privileges: [DELETE, TRUNCATE]\n")
        } else {
            format!("allow:\n  - objects: [{db}.philium_marker]\n    privileges: [SELECT]\ndeny:\n  - objects: [{db}.philium_marker]\n    privileges: [DELETE, DROP]\n")
        };
        let r = api.post("/authorization/create", json!({"name": auth, "resource": engine, "description": "Philium native E2E fixture: SELECT allowed, DELETE/DROP denied", "permissions": perms})).await?;
        let aid = r["id"].as_str().ok_or("Adaptive authorization create returned no id")?.to_string();
        record(ctx, fid, json!({"type": "adaptive_authorization", "id": aid, "name": auth}))?;
        // 4. Two endpoints: proxy and legacy, for the test user only.
        for mode in ["proxy", "legacy"] {
            let name = format!("{px}-{engine}-{mode}");
            let mut tags = vec!["usermode=true".to_string(), format!("philium_fixture={px}")];
            if mode == "proxy" {
                tags.push("use_adaptive_proxy=true".into());
            }
            let r = api
                .post("/session/create", json!({"sessionName": name, "resourceName": resource, "authorizationName": auth, "sessionType": "client",
                    "sessionUsers": [email], "usertags": tags, "is_jit_enabled": false, "access_approvers": [], "memory": "", "cpu": ""}))
                .await;
            // Adaptive can answer 200 with an id even when the endpoint failed to start: record
            // any id first so teardown always deletes it, then report the failure.
            let sid = match &r {
                Ok(v) => v["id"].as_str().map(str::to_string),
                Err(_) => None,
            };
            if let Some(s) = &sid {
                record(ctx, fid, json!({"type": "adaptive_session", "id": s, "name": name}))?;
            }
            r?;
            let sid = sid.ok_or("Adaptive session create returned no id")?;
            endpoints.push(json!({"name": name, "engine": engine, "mode": mode, "id": sid, "marker": marker, "database": db}));
        }
        engines_out[*engine] = json!({"database": db, "marker": marker, "resource": resource, "authorization": auth,
            "allowed": [format!("SELECT marker FROM philium_marker")], "denied": ["DELETE FROM philium_marker", "DROP TABLE philium_marker"],
            "attribution": if *engine == "postgres" { json!("SELECT current_setting('application_name') should show the Adaptive session user") } else { Value::Null }});
    }
    // 5. Desktop sign-in for the test user, on the lease only (a reset path, restored on release).
    let contexts = crate::secrets::get(&format!("native.workspace.{wsid}.desktop_contexts")).ok_or("desktop contexts missing from the vault")?;
    crate::native::write_lease_file(ctx, lease, ADAPTIVE_SIGNIN_PATH, contexts.as_bytes()).await
        .map_err(|e| format!("Could not sign the desktop in on the lease ({e}). The test machine must list the folder of {ADAPTIVE_SIGNIN_PATH} as a reset path: runner.mjs init --reset-path=..."))?;
    record(ctx, fid, json!({"type": "lease_file", "lease": lease["id"], "path": ADAPTIVE_SIGNIN_PATH}))?;
    Ok(json!({"prefix": px, "workspace": ws["name"], "test_user": email, "endpoints": endpoints, "engines": engines_out,
        "note": "Endpoints may take a minute to start. The desktop on your lease is signed in as the test user."}))
}

/// Delete exactly what was recorded, newest first. Each object is attempted even if an
/// earlier one failed; the errors are returned, and the fixture stays `leaked` until clean.
pub async fn destroy(ctx: &Arc<Ctx>, fid: &str) -> Result<Value, String> {
    let f = ctx.db.query("SELECT * FROM native_fixtures WHERE id=?1", [fid])?.pop().ok_or("No such fixture")?;
    if f["state"].as_str() == Some("destroyed") {
        return Ok(json!({"fixture": fid, "state": "destroyed", "note": "already destroyed"}));
    }
    let ws = ctx.db.query("SELECT * FROM native_workspaces WHERE id=?1", [f["workspace"].as_str().unwrap_or("")])?.pop();
    let backends = ws.as_ref().map(|w| jtext(&w["backends"])).unwrap_or(Value::Null);
    let wsid = ws.as_ref().and_then(|w| w["id"].as_str()).unwrap_or("").to_string();
    let api = ws.as_ref().map(|w| Adaptive::load(ctx, w));
    let objects = jtext(&f["objects"]).as_array().cloned().unwrap_or_default();
    let mut done = Vec::new();
    let mut errors = Vec::new();
    let mut remaining = Vec::new();
    for o in objects.iter().rev() {
        let kind = o["type"].as_str().unwrap_or("");
        let r: Result<(), String> = match kind {
            "adaptive_session" | "adaptive_authorization" | "adaptive_resource" => match &api {
                Some(Ok(api)) => {
                    let path = match kind {
                        "adaptive_session" => "session",
                        "adaptive_authorization" => "authorization",
                        _ => "resource",
                    };
                    let id = o["id"].as_str().unwrap_or("");
                    match api.post(&format!("/{path}/delete/{id}"), json!({})).await {
                        Ok(_) => Ok(()),
                        // Already gone counts as deleted.
                        Err(e) if e.contains(" 404") => Ok(()),
                        Err(e) => Err(e),
                    }
                }
                Some(Err(e)) => Err(e.clone()),
                None => Err("the test workspace was removed".into()),
            },
            "lease_file" => {
                // The runner restores reset paths on release; if the lease is still active,
                // blank the file now so the sign-in does not outlive the fixture.
                match crate::native::lease_of_run(ctx, f["run"].as_str().unwrap_or("")).filter(|l| l["state"].as_str() == Some("active")) {
                    Some(l) => crate::native::write_lease_file(ctx, &l, o["path"].as_str().unwrap_or(ADAPTIVE_SIGNIN_PATH), b"").await.map(|_| ()),
                    None => Ok(()),
                }
            }
            "database" | "role" => {
                let engine = o["engine"].as_str().unwrap_or("");
                let name = o["name"].as_str().unwrap_or("");
                // Generated names only: refuse anything that is not this fixture's own prefix.
                let px = f["prefix"].as_str().unwrap_or("-");
                if !name.starts_with(px) || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    Err(format!("refusing to drop {name}: not a fixture object"))
                } else {
                    let b = &backends[engine];
                    match crate::secrets::get(&format!("native.workspace.{wsid}.{engine}_admin_password")) {
                        None => Err("backend admin password missing".into()),
                        Some(admin_pw) => {
                            let sql = match (engine, kind) {
                                ("postgres", "database") => format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE);"),
                                ("postgres", _) => format!("DROP ROLE IF EXISTS \"{name}\";"),
                                (_, "database") => format!("DROP DATABASE IF EXISTS `{name}`;"),
                                _ => format!("DROP USER IF EXISTS '{name}'@'%';"),
                            };
                            admin_sql(engine, b, &admin_pw, None, &sql).await.map(|_| ())
                        }
                    }
                }
            }
            other => Err(format!("unknown fixture object {other}")),
        };
        match r {
            Ok(()) => done.push(json!({"type": kind, "name": o["name"], "id": o["id"]})),
            Err(e) => {
                errors.push(json!({"type": kind, "name": o["name"], "error": e}));
                remaining.push(o.clone());
            }
        }
    }
    remaining.reverse();
    let secrets = crate::native::secrets_for_redaction(ctx);
    let cleanup = serde_json::from_str::<Value>(&redact_with(&json!({"deleted": done, "errors": errors}).to_string(), &secrets)).unwrap_or(Value::Null);
    let clean = errors.is_empty();
    ctx.db.exec(
        "UPDATE native_fixtures SET state=?2, objects=?3, cleanup=?4, destroyed=CASE WHEN ?5=1 THEN ?6 ELSE destroyed END WHERE id=?1",
        params![fid, if clean { "destroyed" } else { "leaked" }, Value::Array(remaining).to_string(), cleanup.to_string(), clean as i64, now()],
    )?;
    if clean {
        for e in ENGINES {
            crate::secrets::delete(&format!("native.fixture.{fid}.{e}"));
        }
        if let Some(r) = ctx.db.query("SELECT id FROM resources WHERE kind='native_fixture' AND handle=?1 AND state!='released'", [fid])?.pop() {
            crate::reaper::release(ctx, r["id"].as_str().unwrap_or(""));
        }
    }
    if let Some(run) = f["run"].as_str() {
        step(ctx, run, "fixture", &format!("Fixture {fid} teardown: {cleanup}"), clean, None);
    }
    Ok(json!({"fixture": fid, "state": if clean { "destroyed" } else { "leaked" }, "deleted": cleanup["deleted"], "errors": cleanup["errors"]}))
}

// ---------------------------------------------------------------- cases

/// Record one case; in a PR review it becomes (or updates) a `native` checklist item.
pub fn record_case(ctx: &Arc<Ctx>, agent: &str, a: &Value) -> Result<Value, String> {
    let name = a["name"].as_str().map(str::trim).filter(|n| !n.is_empty() && n.len() <= 160).ok_or("name is required, at most 160 characters")?;
    let status = a["status"].as_str().unwrap_or("").to_ascii_lowercase();
    if !matches!(status.as_str(), "pass" | "fail" | "blocked") {
        return Err("status is pass, fail or blocked".into());
    }
    let missing = a["missing"].as_str().map(str::trim).filter(|m| !m.is_empty());
    if status == "blocked" && missing.is_none() {
        return Err("A blocked case says exactly what is missing (missing: ...)".into());
    }
    let assertions = a["assertions"].as_array().cloned().unwrap_or_default();
    if status != "blocked" && assertions.is_empty() {
        return Err("A pass or fail lists its assertions: [{what, expected, observed, ok}]".into());
    }
    if status == "pass" && assertions.iter().any(|x| x["ok"] != true) {
        return Err("A case only passes when every assertion is ok".into());
    }
    let agent_row = crate::agents::get_row(ctx, agent).ok_or("unknown agent")?;
    // A blocked case may have no run at all (nothing registered); pass/fail need one.
    let run = crate::native::my_run(ctx, agent, a["run_id"].as_str());
    if status != "blocked" && run.is_err() {
        return Err(run.err().unwrap_or_default());
    }
    let run = run.ok();
    let run_id = run.as_ref().and_then(|r| r["id"].as_str()).unwrap_or("").to_string();
    let lease = crate::native::lease_of_run(ctx, &run_id);
    let ready = lease.as_ref().is_some_and(|l| l["ready"].as_i64() == Some(1));
    let head = run.as_ref().and_then(|r| r["head_sha"].as_str()).map(str::to_string);
    let review = crate::release::pr_review::review_for_agent_pub(ctx, &agent_row).ok();
    let review_head = review.as_ref().and_then(|r| r["head"].as_str()).map(str::to_string);
    // Acceptance: a proven-ready lease, and the run's checkout is the reviewed head.
    let mut not_accepted = Vec::new();
    if status == "pass" {
        if !ready {
            not_accepted.push("the lease never passed native_lease ready".to_string());
        }
        match (&head, &review_head) {
            (None, _) => not_accepted.push("the run never checked out a commit (native_checkout)".into()),
            (Some(h), Some(rh)) if h != rh => not_accepted.push(format!("the run tested {h}, the review is on {rh}")),
            _ => {}
        }
    }
    let accepted = status == "pass" && not_accepted.is_empty();
    let secrets = crate::native::secrets_for_redaction(ctx);
    let assertions_s = redact_with(&Value::Array(assertions.clone()).to_string(), &secrets);
    let evidence_s = redact_with(&a["evidence"].to_string(), &secrets);
    let cid = new_id();
    let provenance = run.as_ref().map(|r| json!({"run": r["id"], "runner": jtext(&r["provenance"]), "lease": r["lease"], "fixture": r["fixture"],
        "head_sha": r["head_sha"], "bundle_sha256": r["bundle_sha256"], "artifact": jtext(&r["artifact"]), "ready": ready}));
    let mut item_id = None;
    if let Some(rv) = &review {
        let platform = a["platform"].as_str().unwrap_or("");
        let key = format!("native:{}:{}", platform.to_ascii_lowercase(), name.to_ascii_lowercase());
        let detail = format!("{}\nProvenance: {}", redact_with(&assertions_s, &secrets), provenance.clone().unwrap_or(Value::Null));
        let (item_status, evidence) = match (status.as_str(), accepted) {
            ("pass", true) => ("pass", format!("Native case passed on {}. Run {run_id}. Evidence: {evidence_s}", head.clone().unwrap_or_default())),
            ("pass", false) => ("blocked", format!("Recorded as pass but not accepted: {}. Run {run_id}.", not_accepted.join("; "))),
            ("fail", _) => ("fail", format!("Native case failed. Run {run_id}. Assertions: {assertions_s}. Evidence: {evidence_s}")),
            _ => ("blocked", format!("Blocked: {}", missing.unwrap_or(""))),
        };
        item_id = Some(crate::release::pr_review::upsert_native_item(ctx, rv, &key, &format!("Native {platform}: {name}"), &detail, item_status, &evidence, agent)?);
    }
    ctx.db.exec(
        "INSERT INTO native_cases(id,run,agent,name,platform,status,assertions,evidence,missing,review_item,accepted,created) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![cid, run_id, agent, name, a["platform"].as_str(), status, assertions_s, evidence_s, missing, item_id, accepted as i64, now()],
    )?;
    if !run_id.is_empty() {
        step(ctx, &run_id, "case", &format!("Case {name}: {status} (accepted={accepted})"), status == "pass", None);
    }
    Ok(json!({"case_id": cid, "status": status, "accepted": accepted, "not_accepted_because": not_accepted, "review_item": item_id, "run": run_id}))
}
