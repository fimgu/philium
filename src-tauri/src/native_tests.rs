//! Native E2E tests: a real `runner.mjs` (GUI disabled, temp HOME and reset paths), a fake
//! Adaptive Terraform API and fake `psql`/`mysql` clients. Never touches the user's HOME.

use super::*;
use std::io::{BufRead, BufReader};
use std::sync::Mutex;

struct RunnerProc {
    child: std::process::Child,
    base: String,
    token: String,
    home: PathBuf,
}
impl Drop for RunnerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_runner(dir: &std::path::Path) -> RunnerProc {
    let home = dir.join("home");
    let tmp = dir.join("tmp");
    std::fs::create_dir_all(home.join(".adaptive")).unwrap();
    std::fs::write(home.join(".adaptive").join("token"), "operator-original").unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    let token = crate::hal::random_token() + &crate::hal::random_token();
    let cfg = json!({"listen": "127.0.0.1:0", "token_sha256": sha256_hex(token.as_bytes()), "reset_paths": ["~/.adaptive"],
        "installers": {}, "max_timeout_s": 14400, "_no_gui": true});
    let cfg_path = dir.join("runner.json");
    std::fs::write(&cfg_path, cfg.to_string()).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts/native-runner/runner.mjs");
    let mut child = std::process::Command::new("node")
        .arg(script)
        .arg("serve")
        .arg(format!("--config={}", cfg_path.display()))
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .env_remove("PHX_QUIET")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("node");
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let port = loop {
        let l = lines.next().expect("runner exited").unwrap();
        if let Some(rest) = l.split("listening on ").nth(1) {
            break rest.rsplit(':').next().unwrap().trim().to_string();
        }
    };
    std::thread::spawn(move || for _ in lines {});
    RunnerProc { child, base: format!("http://127.0.0.1:{port}"), token, home }
}

type Calls = Arc<Mutex<Vec<(String, String, Value)>>>;

/// Fake Adaptive: records (path, auth header, body); paths containing `fail_on` answer 403.
async fn fake_adaptive(fail_on: Option<&'static str>) -> (String, Calls) {
    use axum::{extract::{Path, State}, http::{HeaderMap, StatusCode}, routing::post, Json, Router};
    let calls: Calls = Arc::new(Mutex::new(Vec::new()));
    async fn h(State((calls, fail)): State<(Calls, Option<&'static str>)>, Path(rest): Path<String>, hm: HeaderMap, body: Option<Json<Value>>) -> (StatusCode, Json<Value>) {
        let auth = hm.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let body = body.map(|b| b.0).unwrap_or(Value::Null);
        let n = {
            let mut c = calls.lock().unwrap();
            c.push((rest.clone(), auth, body));
            c.len()
        };
        if fail.is_some_and(|f| rest.contains(f)) {
            return (StatusCode::FORBIDDEN, Json(json!("only workspace admins can create authorizations")));
        }
        (StatusCode::OK, Json(json!({"id": format!("{}-{n}", rest.split('/').next().unwrap_or("x"))})))
    }
    let app = Router::new().route("/api/v1/terraform/{*rest}", post(h)).with_state((calls.clone(), fail_on));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (url, calls)
}

fn fake_clients(dir: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = dir.join("sql.log");
    for (prog, var) in [("psql", "PGPASSWORD"), ("mysql", "MYSQL_PWD")] {
        let p = bin.join(prog);
        std::fs::write(&p, format!("#!/bin/sh\necho \"== {prog} $*\" >> '{l}'\n[ -n \"${var}\" ] && echo \"pw-env-set\" >> '{l}'\ncat >> '{l}'\necho >> '{l}'\n", l = log.display())).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// The fake SQL client folder is process-global, so fixture tests run one at a time.
static FIXTURE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const SVC_TOKEN: &str = "svc-token-0123456789abcdef-secret";
const ADMIN_PW: &str = "admin-pw-0123456789-secret";
const CONTEXTS: &str = "{\"contexts\":[{\"token\":\"desktop-ctx-token-abcdef0123456789\"}]}";

struct Env {
    ctx: Arc<Ctx>,
    dir: PathBuf,
    runner: RunnerProc,
}

async fn env() -> Env {
    let ctx = Ctx::test();
    let dir = crate::ctx::test_dir("native");
    crate::secrets::init(&ctx.data_dir);
    ctx.db.with(|c| c.execute_batch(SCHEMA)).unwrap();
    crate::release::pr_review::init(&ctx).unwrap();
    let t = now();
    ctx.db.exec("INSERT INTO repos(id,name,path,remote_url,added_at) VALUES('r1','desktop',?1,'https://github.com/o/desktop.git',?2)", params![dir.join("repo").to_string_lossy(), t]).unwrap();
    for (id, name, parent) in [("a1", "lion", None), ("a2", "otter", None), ("v1", "falcon", Some("a1"))] {
        ctx.db.exec("INSERT INTO agents(id,name,role,model_ref,parent_id,repo_id,state,created_at,last_active_at) VALUES(?1,?2,'worker','m',?3,'r1','running',?4,?4)", params![id, name, parent, t]).unwrap();
    }
    let runner = spawn_runner(&dir);
    Env { ctx, dir, runner }
}

async fn register(e: &Env) {
    let r = call(&e.ctx, "runner_register", json!({"name": "mac-1", "base_url": e.runner.base, "token": e.runner.token})).await.unwrap();
    assert_eq!(r["info"]["os"], std::env::consts::OS.replace("macos", "darwin"));
    assert_eq!(r["info"]["reset_paths"], json!(["~/.adaptive"]), "reset paths come from the runner's own config");
}

async fn tool(ctx: &Arc<Ctx>, agent: &str, name: &str, a: Value) -> Result<Value, String> {
    mcp_call(ctx, agent, agent, false, name, a).await
}

#[test]
fn redaction_hides_known_and_generic_secrets() {
    let s = vec!["supersecretvalue123".to_string()];
    let out = redact_with("token supersecretvalue123 and Authorization: Bearer abc.def PGPASSWORD=hunter2 password: x1", &s);
    assert!(!out.contains("supersecretvalue123") && !out.contains("abc.def") && !out.contains("hunter2") && !out.contains("x1"), "{out}");
    assert!(out.contains(REDACTED));
}

#[test]
fn base_url_needs_tls_off_private_networks() {
    assert!(check_base_url("http://127.0.0.1:7381").is_ok());
    assert!(check_base_url("http://100.101.1.2:7381").is_ok(), "tailnet");
    assert!(check_base_url("http://10.0.0.5:7381").is_ok());
    assert!(check_base_url("http://runner.example.com:7381").is_err());
    assert!(check_base_url("https://runner.example.com").is_ok());
    assert!(check_base_url("file:///etc/passwd").is_err());
}

#[test]
fn status_lists_every_missing_step_when_nothing_is_registered() {
    let ctx = Ctx::test();
    ctx.db.with(|c| c.execute_batch(SCHEMA)).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let s = rt.block_on(status(&ctx, None)).unwrap();
    let m: Vec<String> = s["missing"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
    assert_eq!(s["ready"], false);
    assert!(m.iter().any(|x| x.contains("macOS runner")));
    assert!(m.iter().any(|x| x.contains("Windows runner")));
    assert!(m.iter().any(|x| x.contains("Adaptive workspace")));
}

/// Lease isolation, evidence, exact-SHA checkout, readiness gating, release and reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_isolation_checkout_and_release_on_a_real_runner() {
    let e = env().await;
    register(&e).await;
    // A wrong token is never registered.
    let bad = call(&e.ctx, "runner_register", json!({"name": "mac-2", "base_url": e.runner.base, "token": "f".repeat(64)})).await;
    assert!(bad.unwrap_err().contains("401"));

    let s = status(&e.ctx, None).await.unwrap();
    assert!(!s["missing"].to_string().contains("resets no app folders"), "{s}");
    let l = tool(&e.ctx, "a1", "native_lease", json!({"action": "acquire", "os": "macos", "timeout_min": 30})).await.unwrap();
    let lease = l["lease_id"].as_str().unwrap().to_string();
    let run = l["run_id"].as_str().unwrap().to_string();
    // Isolation: a second agent cannot take the same runner, nor act on another's lease.
    let busy = tool(&e.ctx, "a2", "native_lease", json!({"action": "acquire", "os": "macos"})).await.unwrap_err();
    assert!(busy.contains("busy"), "{busy}");
    let foreign = tool(&e.ctx, "a2", "native_exec", json!({"argv": ["echo", "x"], "lease_id": lease})).await.unwrap_err();
    assert!(foreign.contains("not an active lease of yours"), "{foreign}");

    // Commands run in the lease; signing and publishing are refused by the runner.
    let x = tool(&e.ctx, "a1", "native_exec", json!({"argv": ["sh", "-c", "echo hi; echo $GH_TOKEN"]})).await.unwrap();
    assert_eq!(x["exit_code"], 0);
    assert_eq!(x["stdout"].as_str().unwrap().trim(), "hi");
    let sign = tool(&e.ctx, "a1", "native_exec", json!({"argv": ["codesign", "-s", "x", "y"]})).await.unwrap_err();
    assert!(sign.contains("403") || sign.to_lowercase().contains("sign"), "{sign}");

    // Exact-SHA checkout from the agent's own repo, via a bundle.
    let repo = e.dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    for args in [vec!["init", "-q"], vec!["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "one"], vec!["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "two"]] {
        assert!(std::process::Command::new("git").args(&args).current_dir(&repo).status().unwrap().success());
    }
    let first = String::from_utf8(std::process::Command::new("git").args(["rev-parse", "HEAD~1"]).current_dir(&repo).output().unwrap().stdout).unwrap().trim().to_string();
    crate::agents::test_set_running_in("a1", true, repo.clone());
    let c = tool(&e.ctx, "a1", "native_checkout", json!({"sha": first})).await.unwrap();
    assert_eq!(c["sha"], first.as_str());
    assert_eq!(c["bundle_sha256"].as_str().unwrap().len(), 64);
    let refs = String::from_utf8(std::process::Command::new("git").args(["for-each-ref", "refs/philium-native"]).current_dir(&repo).output().unwrap().stdout).unwrap();
    assert!(refs.trim().is_empty(), "temporary ref left behind: {refs}");

    // Readiness fails on a runner without GUI, and a pass is then not accepted.
    let r = tool(&e.ctx, "a1", "native_lease", json!({"action": "ready"})).await.unwrap();
    assert_eq!(r["ready"], false);
    let case = tool(&e.ctx, "a1", "native_case", json!({"name": "marker query", "platform": "macos", "status": "pass",
        "assertions": [{"what": "marker", "expected": "m", "observed": "m", "ok": true}]})).await.unwrap();
    assert_eq!(case["accepted"], false);
    assert!(case["not_accepted_because"].to_string().contains("ready"));

    // The lease profile is reset on release: the operator's file comes back untouched.
    std::fs::write(e.runner.home.join(".adaptive/token"), "agent-wrote-this").unwrap_or(());
    let rel = tool(&e.ctx, "a1", "native_lease", json!({"action": "release"})).await.unwrap();
    assert_eq!(rel["state"], "released", "{rel}");
    assert_eq!(std::fs::read_to_string(e.runner.home.join(".adaptive/token")).unwrap(), "operator-original");
    let res = e.ctx.db.query("SELECT state FROM resources WHERE kind='native_lease' AND handle=?1", [&lease]).unwrap();
    assert_eq!(res[0]["state"], "released");
    // Evidence: every step is stored, and none holds the runner token.
    let steps = e.ctx.db.query("SELECT kind, summary FROM native_steps WHERE run=?1", [&run]).unwrap();
    for k in ["lease", "exec", "checkout", "ready", "case", "release"] {
        assert!(steps.iter().any(|s| s["kind"] == k), "missing step {k}: {steps:?}");
    }
    assert!(!Value::Array(steps).to_string().contains(&e.runner.token));
    // Now free for the other agent.
    let l2 = tool(&e.ctx, "a2", "native_lease", json!({"action": "acquire", "os": "macos"})).await.unwrap();
    release_lease(&e.ctx, l2["lease_id"].as_str().unwrap(), "test end").await.unwrap();
    crate::agents::test_set_running("a1", false);
}

/// A lease past its time is released by Philium's watchdog and refused to the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_timeout_releases_and_blocks_further_use() {
    let e = env().await;
    register(&e).await;
    let l = tool(&e.ctx, "a1", "native_lease", json!({"action": "acquire", "os": "macos"})).await.unwrap();
    let id = l["lease_id"].as_str().unwrap();
    e.ctx.db.exec("UPDATE native_leases SET expires=?2 WHERE id=?1", params![id, now() - 1]).unwrap();
    let err = tool(&e.ctx, "a1", "native_exec", json!({"argv": ["true"]})).await.unwrap_err();
    assert!(err.contains("timed out") || err.contains("no active lease"), "{err}");
    expire_leases(&e.ctx).await;
    assert_eq!(lease_row(&e.ctx, id).unwrap()["state"], "released");
    let info = Runner::load(&e.ctx, "mac-1").unwrap().get("/v1/info").await.unwrap();
    assert!(info["lease"].is_null(), "runner still holds the lease: {info}");
}

/// Agent failure: the reaper's blocking teardown releases the lease on the runner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reaper_teardown_releases_lease_after_agent_failure() {
    let e = env().await;
    register(&e).await;
    let l = tool(&e.ctx, "a1", "native_lease", json!({"action": "acquire", "os": "macos"})).await.unwrap();
    let id = l["lease_id"].as_str().unwrap().to_string();
    let c = e.ctx.clone();
    let h = id.clone();
    tokio::task::spawn_blocking(move || reaper_destroy(&c, "native_lease", &h)).await.unwrap().unwrap();
    assert_eq!(lease_row(&e.ctx, &id).unwrap()["state"], "released");
    let info = Runner::load(&e.ctx, "mac-1").unwrap().get("/v1/info").await.unwrap();
    assert!(info["lease"].is_null());
}

fn register_workspace(ctx: &Arc<Ctx>, url: &str) {
    let r = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(call(ctx, "workspace_register", json!({"name": "test-ws", "url": url, "service_token": SVC_TOKEN,
            "desktop_contexts": CONTEXTS, "test_user_email": "e2e@example.com",
            "backends": {"postgres": {"host": "127.0.0.1", "port": 5432, "admin_user": "admin", "admin_password": ADMIN_PW}}})))
    })
    .unwrap();
    assert_eq!(r["approved"], false);
}

/// Fixture: unapproved workspace is refused; then everything is created, the desktop is
/// signed in on the lease only, nothing secret leaks, and destroy removes it in reverse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixture_creates_and_tears_down_in_reverse_without_leaking_secrets() {
    let _serial = FIXTURE_TESTS.lock().await;
    let e = env().await;
    register(&e).await;
    let (url, calls) = fake_adaptive(None).await;
    *crate::native_fixture::TEST_CLIENT.lock().unwrap() = Some(fake_clients(&e.dir));
    register_workspace(&e.ctx, &url);
    tool(&e.ctx, "a1", "native_lease", json!({"action": "acquire", "os": "macos"})).await.unwrap();
    let denied = tool(&e.ctx, "a1", "native_fixture", json!({"action": "create"})).await.unwrap_err();
    assert!(denied.contains("approved"), "{denied}");
    call(&e.ctx, "workspace_approve", json!({"id": "test-ws"})).await.unwrap();

    let f = tool(&e.ctx, "a1", "native_fixture", json!({"action": "create"})).await.unwrap();
    let fid = f["fixture_id"].as_str().unwrap().to_string();
    let d = &f["describe"];
    assert_eq!(d["endpoints"].as_array().unwrap().len(), 2, "proxy + legacy for postgres");
    let px = d["prefix"].as_str().unwrap();
    assert!(d["engines"]["postgres"]["marker"].as_str().unwrap().starts_with(px));
    let out = f.to_string();
    for s in [SVC_TOKEN, ADMIN_PW, "desktop-ctx-token-abcdef0123456789"] {
        assert!(!out.contains(s), "secret in tool output");
    }
    // Adaptive got the raw token, a scoped authorization and client sessions for the test user.
    let c = calls.lock().unwrap().clone();
    assert!(c.iter().all(|(_, auth, _)| auth == SVC_TOKEN));
    let auth = c.iter().find(|(p, _, _)| p == "authorization/create").unwrap();
    let perms = auth.2["permissions"].as_str().unwrap();
    assert!(perms.contains("SELECT") && perms.contains("deny") && perms.contains("DELETE"));
    let sessions: Vec<&Value> = c.iter().filter(|(p, _, _)| p == "session/create").map(|x| &x.2).collect();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|s| s["sessionType"] == "client" && s["sessionUsers"] == json!(["e2e@example.com"])));
    assert!(sessions.iter().any(|s| s["usertags"].to_string().contains("use_adaptive_proxy=true")));
    // The sign-in went to the lease's reset path, never to argv; passwords only via env.
    assert_eq!(std::fs::read_to_string(e.runner.home.join(".adaptive/token")).unwrap(), CONTEXTS);
    let sql = std::fs::read_to_string(e.dir.join("sql.log")).unwrap();
    assert!(sql.lines().filter(|l| l.starts_with("== ")).all(|l| !l.contains(ADMIN_PW)), "password in argv");
    assert!(sql.contains("pw-env-set"));

    let gone = tool(&e.ctx, "a1", "native_fixture", json!({"action": "destroy", "fixture_id": fid})).await.unwrap();
    assert_eq!(gone["state"], "destroyed", "{gone}");
    let c = calls.lock().unwrap().clone();
    let deletes: Vec<&str> = c.iter().map(|(p, _, _)| p.as_str()).filter(|p| p.contains("/delete/")).collect();
    assert_eq!(deletes.len(), 4);
    assert!(deletes[0].starts_with("session") && deletes[2].starts_with("authorization") && deletes[3].starts_with("resource"), "{deletes:?}");
    let sql = std::fs::read_to_string(e.dir.join("sql.log")).unwrap();
    let (drop_role, drop_db) = (sql.find("DROP ROLE").unwrap(), sql.find("DROP DATABASE").unwrap());
    assert!(drop_role < drop_db, "role before database (reverse order)");
    assert!(crate::secrets::get(&format!("native.fixture.{fid}.postgres")).is_none());
    assert_eq!(std::fs::read_to_string(e.runner.home.join(".adaptive/token")).unwrap(), "", "sign-in cleared on destroy");
    release_lease(&e.ctx, my_lease(&e.ctx, "a1", None).unwrap()["id"].as_str().unwrap(), "end").await.unwrap();
    *crate::native_fixture::TEST_CLIENT.lock().unwrap() = None;
}

/// Authorization denied by Adaptive (non-admin token): reported, and what was already
/// created is cleaned up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authorization_denial_is_reported_and_partial_fixture_cleaned_up() {
    let _serial = FIXTURE_TESTS.lock().await;
    let e = env().await;
    register(&e).await;
    let (url, calls) = fake_adaptive(Some("authorization/create")).await;
    *crate::native_fixture::TEST_CLIENT.lock().unwrap() = Some(fake_clients(&e.dir));
    register_workspace(&e.ctx, &url);
    call(&e.ctx, "workspace_approve", json!({"id": "test-ws"})).await.unwrap();
    tool(&e.ctx, "a1", "native_lease", json!({"action": "acquire", "os": "macos"})).await.unwrap();
    let err = tool(&e.ctx, "a1", "native_fixture", json!({"action": "create"})).await.unwrap_err();
    assert!(err.contains("403") && err.contains("admin"), "{err}");
    assert!(!err.contains(SVC_TOKEN));
    let f = e.ctx.db.query("SELECT state, objects FROM native_fixtures", []).unwrap().pop().unwrap();
    assert_eq!(f["state"], "destroyed", "{f}");
    let c = calls.lock().unwrap().clone();
    assert!(c.iter().any(|(p, _, _)| p.starts_with("resource/delete/")), "resource created before the denial is deleted");
    let sql = std::fs::read_to_string(e.dir.join("sql.log")).unwrap();
    assert!(sql.contains("DROP DATABASE") && sql.contains("DROP ROLE"));
    let res = e.ctx.db.query("SELECT state FROM resources WHERE kind='native_fixture'", []).unwrap();
    assert_eq!(res[0]["state"], "released");
    release_lease(&e.ctx, my_lease(&e.ctx, "a1", None).unwrap()["id"].as_str().unwrap(), "end").await.unwrap();
    *crate::native_fixture::TEST_CLIENT.lock().unwrap() = None;
}

/// Review wiring: a case becomes a native item; blocked says what is missing; a plain
/// pr_item_result cannot pass it; a failure needs a second agent before it blocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_cases_become_review_items_with_honest_status() {
    let ctx = Ctx::test();
    crate::secrets::init(&ctx.data_dir);
    ctx.db.with(|c| c.execute_batch(SCHEMA)).unwrap();
    crate::release::pr_review::init(&ctx).unwrap();
    let t = now();
    ctx.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('r1','desktop','/tmp/native-review',?1)", [t]).unwrap();
    for (id, name, parent) in [("lead", "lead", None), ("a1", "lion", Some("lead")), ("v1", "falcon", Some("lead"))] {
        ctx.db.exec("INSERT INTO agents(id,name,role,model_ref,parent_id,repo_id,created_at,last_active_at) VALUES(?1,?2,'worker','m',?3,'r1',?4,?4)", params![id, name, parent, t]).unwrap();
    }
    ctx.db.exec("INSERT INTO pr_reviews(id,repo,origin,pr,base,head,state,lead,started,level) VALUES('rv','r1','o/desktop',59,'b','h1','running','lead',?1,'standard')", [t]).unwrap();
    let blocked = tool(&ctx, "a1", "native_case", json!({"name": "HeidiSQL proxy", "platform": "windows", "status": "blocked"})).await.unwrap_err();
    assert!(blocked.contains("missing"));
    let b = tool(&ctx, "a1", "native_case", json!({"name": "HeidiSQL proxy", "platform": "windows", "status": "blocked", "missing": "No Windows runner registered"})).await.unwrap();
    let item = ctx.db.query("SELECT * FROM pr_items WHERE id=?1", [b["review_item"].as_str().unwrap()]).unwrap().pop().unwrap();
    assert_eq!((item["kind"].as_str(), item["status"].as_str()), (Some("native"), Some("blocked")));
    assert!(item["evidence"].as_str().unwrap().contains("No Windows runner"));
    let a1 = crate::agents::get_row(&ctx, "a1").unwrap();
    let id = item["id"].as_str().unwrap();
    let e = crate::release::pr_review::pr_item_result(&ctx, &a1, id, "pass", "I looked at it and it is fine honestly", None, None, None, None, Some("runtime")).unwrap_err();
    assert!(e.contains("native_case"));
    let items = ctx.db.query("SELECT * FROM pr_items WHERE review='rv'", []).unwrap();
    assert_eq!(crate::release::pr_review::verdict(&items)["verdict"], "needs_you");
    // A failure on a run (no lease needed to record a failure) waits for a second agent.
    ctx.db.exec("INSERT INTO native_runs(id,agent,repo,created) VALUES('run1','a1','r1',?1)", [t]).unwrap();
    let f = tool(&ctx, "a1", "native_case", json!({"name": "HeidiSQL proxy", "platform": "windows", "status": "fail",
        "assertions": [{"what": "marker", "expected": "m", "observed": "timeout", "ok": false}]})).await.unwrap();
    assert_eq!(f["review_item"].as_str(), Some(id), "same case updates the same item");
    let items = ctx.db.query("SELECT * FROM pr_items WHERE review='rv'", []).unwrap();
    assert_eq!(crate::release::pr_review::verdict(&items)["verdict"], "pending");
    let v1 = crate::agents::get_row(&ctx, "v1").unwrap();
    crate::release::pr_review::pr_item_verify(&ctx, &v1, id, "confirm", "Repeated on a fresh lease: same timeout on the marker query", None, None).unwrap();
    let items = ctx.db.query("SELECT * FROM pr_items WHERE review='rv'", []).unwrap();
    assert_eq!(crate::release::pr_review::verdict(&items)["verdict"], "request_changes");
}

/// Real macOS VM, driven only through the agent tools: acquire (Philium builds the image the first
/// time and makes a fresh VM), prove a window opens and takes input, screenshot, release, and the VM
/// is gone. Slow and heavy, so opt-in: `PHILIUM_REAL_VM=1 cargo test real_macos_vm -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn real_macos_vm_lease_ready_and_release() {
    if std::env::var("PHILIUM_REAL_VM").as_deref() != Ok("1") {
        return;
    }
    let e = env().await;
    crate::native_vm::init(&e.ctx).unwrap();
    e.ctx.db.kv_set("setting.native.vm.enabled", "true").unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(3 * 3600);
    let l = loop {
        match tool(&e.ctx, "a1", "native_lease", json!({"action": "acquire", "os": "macos", "timeout_min": 30})).await {
            Ok(l) => break l,
            Err(m) if (m.contains("preparing") || m.contains("Blocked for now")) && std::time::Instant::now() < end => {
                eprintln!("waiting: {m}");
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Err(m) => panic!("acquire failed: {m}\n{}", crate::native_vm::status(&e.ctx)),
        }
    };
    eprintln!("lease: {l}");
    assert_eq!(l["fresh_vm"], true, "{l}");
    let lease = l["lease_id"].as_str().unwrap().to_string();
    let rid = e.ctx.db.query("SELECT runner FROM native_leases WHERE id=?1", [&lease]).unwrap()[0]["runner"].as_str().unwrap().to_string();
    let vm = crate::native_vm::vm_of_runner(&e.ctx, &rid).expect("lease runs on a Philium VM");
    // Another agent never gets this VM.
    let other = tool(&e.ctx, "a2", "native_exec", json!({"argv": ["echo", "x"], "lease_id": lease})).await.unwrap_err();
    assert!(other.contains("not an active lease of yours"), "{other}");
    let r = tool(&e.ctx, "a1", "native_lease", json!({"action": "ready"})).await.unwrap();
    eprintln!("ready: {}", r.to_string().chars().take(400).collect::<String>());
    assert!(r.to_string().contains("ready=true"), "{}", r.to_string().chars().take(600).collect::<String>());
    let shot = tool(&e.ctx, "a1", "native_gui", json!({"action": "screenshot"})).await.unwrap();
    assert!(shot.to_string().len() > 1000, "screenshot is an image");
    let out = tool(&e.ctx, "a1", "native_exec", json!({"argv": ["sw_vers", "-productVersion"]})).await.unwrap();
    eprintln!("guest macOS: {out}");
    let rel = tool(&e.ctx, "a1", "native_lease", json!({"action": "release"})).await.unwrap();
    eprintln!("release: {rel}");
    assert_eq!(rel["state"], "released", "{rel}");
    let list = std::process::Command::new("tart").arg("list").output().unwrap();
    assert!(!String::from_utf8_lossy(&list.stdout).contains(&vm), "the lease VM is deleted");
    assert!(e.ctx.db.query("SELECT id FROM native_runners WHERE id=?1", [&rid]).unwrap().is_empty(), "its runner is forgotten");
}

/// Real Windows VM, the same way: the first acquire installs Windows unattended (about an hour),
/// then a lease gets a fresh clone, proves a window opens and takes input, and is deleted on
/// release. Opt-in: `PHILIUM_REAL_VM=1 cargo test real_windows_vm -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn real_windows_vm_lease_ready_and_release() {
    if std::env::var("PHILIUM_REAL_VM").as_deref() != Ok("1") {
        return;
    }
    let e = env().await;
    crate::native_vm::init_schema(&e.ctx).unwrap();
    e.ctx.db.kv_set("setting.native.vm.enabled", "true").unwrap();
    // A stable folder so the one-time install is reused across runs; the space mirrors
    // "Application Support" in the real data folder.
    let dir = std::env::var("PHILIUM_REAL_WIN_DIR").expect("set PHILIUM_REAL_WIN_DIR to a folder for the Windows disks");
    e.ctx.db.kv_set("setting.native.vm.windows_dir", &dir).unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(5 * 3600);
    let l = loop {
        match tool(&e.ctx, "a1", "native_lease", json!({"action": "acquire", "os": "windows", "timeout_min": 30})).await {
            Ok(l) => break l,
            Err(m) if (m.contains("installing") || m.contains("Blocked for now")) && std::time::Instant::now() < end => {
                eprintln!("waiting: {m}");
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            Err(m) => panic!("acquire failed: {m}\n{}", crate::native_win::status(&e.ctx)),
        }
    };
    eprintln!("lease: {l}");
    assert_eq!(l["fresh_vm"], true, "{l}");
    assert_eq!(l["os"], "win32", "{l}");
    let lease = l["lease_id"].as_str().unwrap().to_string();
    let rid = e.ctx.db.query("SELECT runner FROM native_leases WHERE id=?1", [&lease]).unwrap()[0]["runner"].as_str().unwrap().to_string();
    let vm = crate::native_vm::vm_of_runner(&e.ctx, &rid).expect("lease runs on a Philium VM");
    let other = tool(&e.ctx, "a2", "native_exec", json!({"argv": ["cmd", "/c", "ver"], "lease_id": lease})).await.unwrap_err();
    assert!(other.contains("not an active lease of yours"), "{other}");
    let r = tool(&e.ctx, "a1", "native_lease", json!({"action": "ready"})).await.unwrap();
    eprintln!("ready: {}", r.to_string().chars().take(400).collect::<String>());
    assert!(r.to_string().contains("ready=true"), "{}", r.to_string().chars().take(600).collect::<String>());
    let shot = tool(&e.ctx, "a1", "native_gui", json!({"action": "screenshot"})).await.unwrap();
    assert!(shot.to_string().len() > 1000, "screenshot is an image");
    let out = tool(&e.ctx, "a1", "native_exec", json!({"argv": ["cmd", "/c", "ver"]})).await.unwrap();
    eprintln!("guest Windows: {out}");
    let rel = tool(&e.ctx, "a1", "native_lease", json!({"action": "release"})).await.unwrap();
    eprintln!("release: {rel}");
    assert_eq!(rel["state"], "released", "{rel}");
    assert_eq!(e.ctx.db.query("SELECT state FROM native_vms WHERE name=?1", [&vm]).unwrap()[0]["state"], "destroyed");
    assert!(!std::path::Path::new(&dir).join(&vm).exists(), "the lease disk is deleted");
    assert!(e.ctx.db.query("SELECT id FROM native_runners WHERE id=?1", [&rid]).unwrap().is_empty(), "its runner is forgotten");
}
