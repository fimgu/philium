//! Repo memory through the real stack: bundled HAL, Philium's spawn/provision, its MCP server
//! and a real git worktree. Only the model is a localhost script. Agent one saves a note with
//! `memory_save`; agent two must find it in its start-up prompt and through `memory_search`.
use super::*;
use crate::gateway::Route;
use crate::guard::GuardMode;
use crate::providers::{Kind, Provider};
use std::sync::Mutex;
use std::time::Duration;

const NOTE: &str = "Run the API tests with make test-api, plain cargo test skips the fixtures";

fn tool_call(name: &str, args: Value) -> Value {
    json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":name,"arguments":args.to_string()}}]})
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_share_repo_memory_through_real_hal_and_mcp() {
    assert!(hal::server_path().is_file(), "required bundled HAL missing: {}", hal::server_path().display());
    let dir = std::env::temp_dir().join(format!("philium-memory-e2e-{}", hal::random_token()));
    std::fs::create_dir_all(&dir).unwrap();
    struct Fixture { ctx: Option<Arc<Ctx>>, ids: Vec<String>, dir: std::path::PathBuf, tasks: Vec<tokio::task::JoinHandle<()>> }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Some(ctx) = &self.ctx {
                for id in &self.ids { agents::stop(ctx, id, "stopped"); }
            }
            for t in &self.tasks { t.abort(); }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    let mut fx = Fixture { ctx: None, ids: vec![], dir: dir.clone(), tasks: vec![] };

    // A real repository with one commit.
    let repo_dir = dir.join("shop");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::write(repo_dir.join("Makefile"), "test-api:\n\tcargo test --features fixtures\n").unwrap();
    for args in [&["init", "-q", "-b", "main"][..], &["add", "."], &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]] {
        assert!(std::process::Command::new("git").args(args).current_dir(&repo_dir).status().unwrap().success());
    }

    // The scripted model. It records every request so the test can read what HAL sent.
    let seen: Arc<Mutex<Vec<Value>>> = Default::default();
    let s2 = seen.clone();
    let model = axum::Router::new().route("/v1/{*rest}", axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
        let seen = s2.clone();
        async move {
            seen.lk().push(body.clone());
            let msgs = body["messages"].as_array().cloned().unwrap_or_default();
            let user = msgs.iter().rev().find(|m| m["role"] == "user").map(|m| m["content"].to_string()).unwrap_or_default();
            let after_tool = msgs.last().is_some_and(|m| m["role"] == "tool");
            let delta = if after_tool {
                json!({"role":"assistant","content":"done"})
            } else if user.contains("FIRST") {
                tool_call("mcp_philium_memory_save", json!({"kind":"howto","title":NOTE,"files":["Makefile"],"keys":"integration tests api suite"}))
            } else {
                tool_call("mcp_philium_memory_search", json!({"query":"how do I run the api integration tests","files":["Makefile"]}))
            };
            let fin = if delta.get("tool_calls").is_some() { "tool_calls" } else { "stop" };
            let sse = format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":fin}],"usage":{"prompt_tokens":10,"completion_tokens":2}}));
            ([("content-type", "text/event-stream")], sse)
        }
    }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_url = format!("http://{}/v1", l.local_addr().unwrap());
    fx.tasks.push(tokio::spawn(async move { axum::serve(l, model).await.unwrap() }));

    let gw = Gateway::new(hal::random_token(), None);
    let gl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_url = format!("http://{}", gl.local_addr().unwrap());
    let r = gw.router();
    fx.tasks.push(tokio::spawn(async move { axum::serve(gl, r).await.unwrap() }));
    let ctx = Ctx::new(db::Db::memory(), dir.join("data"), dir.join("root"), gw.clone(), gateway_url);
    fx.ctx = Some(ctx.clone());
    mcp::init(&ctx).unwrap();
    let p = Provider { id: "stub".into(), name: "Stub".into(), kind: Kind::OpenaiChat, base_url: model_url, trusted: true, guard: GuardMode::Redact, enabled: true, default_model: Some("stub-model".into()) };
    providers::upsert(&ctx, &p).unwrap();
    gw.set_routes(vec![Route { provider: p, api_key: Some("localhost-only".into()) }]);
    repos::insert(&ctx.db, "shop", "shop", &repo_dir.to_string_lossy(), "main", None, None).unwrap();

    async fn run(ctx: &Arc<Ctx>, fx: &mut Fixture, seen: &Arc<Mutex<Vec<Value>>>, name: &str, brief: &str) -> String {
        let before = seen.lk().len();
        let a = agents::spawn(ctx, agents::SpawnReq {
            name: Some(name.into()), role: None, model: Some("stub/stub-model".into()), repo_id: Some("shop".into()),
            brief: Some(brief.into()), parent_id: None, strict: false, base: None, route_reason: None, share_checkout: false,
        }).unwrap();
        let id = a["id"].as_str().unwrap().to_string();
        fx.ids.push(id.clone());
        for _ in 0..400 {
            let row = agents::get_row(ctx, &id).unwrap();
            if row["state"] == "failed" {
                panic!("{name} failed: {:?}", ctx.db.kv_get(&format!("agent_error.{id}")));
            }
            // Done once the model got the tool result back and the agent went idle.
            let answered = seen.lk()[before..].iter().any(|b| b["messages"].as_array().and_then(|m| m.last()).is_some_and(|m| m["role"] == "tool"));
            if answered && row["state"] == "idle" {
                return id;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{name} never finished its turn");
    }

    // Agent one learns something and saves it.
    let first = run(&ctx, &mut fx, &seen, "wren", "FIRST: get the API tests passing").await;
    let saved = ctx.db.query("SELECT title, source, author, files FROM memories WHERE repo_id='shop' AND status='active'", []).unwrap();
    assert_eq!(saved.len(), 1, "memory_save through HAL and MCP stored one note: {saved:?}");
    assert_eq!(saved[0]["title"], NOTE);
    assert_eq!((saved[0]["source"].as_str(), saved[0]["author"].as_str()), (Some("agent"), Some("wren")));
    agents::stop(&ctx, &first, "stopped");

    // Agent two starts on a related task: the note is in its prompt and its search finds it.
    let before = seen.lk().len();
    run(&ctx, &mut fx, &seen, "newt", "fix the failing api integration tests").await;
    let reqs = seen.lk()[before..].to_vec();
    let system = reqs[0]["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "system").map(|m| m["content"].to_string()).collect::<String>();
    assert!(system.contains("Repo memory") && system.contains("make test-api") && system.contains("wren"), "start-up index missing the note: {}", &system[system.len().saturating_sub(1500)..]);
    let tools = reqs[0]["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>();
    assert!(["mcp_philium_memory_search", "mcp_philium_memory_get", "mcp_philium_memory_save"].iter().all(|t| tools.contains(&t.to_string())), "{tools:?}");
    let result = reqs.iter().flat_map(|r| r["messages"].as_array().cloned().unwrap_or_default()).filter(|m| m["role"] == "tool").map(|m| m["content"].to_string()).collect::<String>();
    assert!(result.contains("make test-api") && result.contains("agent wren"), "memory_search result: {result}");
    let uses = ctx.db.query("SELECT uses FROM memories WHERE repo_id='shop' AND status='active'", []).unwrap();
    println!("real HAL + MCP: wren saved a note, newt saw it at start and found it by search (uses={})", uses[0]["uses"]);
    drop(fx);
    assert!(!dir.exists(), "fixture removed");
}

/// Harness for a check with a real model: serves Philium's MCP on a throwaway database with
/// this checkout registered, and hands out tokens for two agents. Driven by
/// scripts/memory-eval/live.sh; does nothing unless PHILIUM_LIVE_MEMORY names a folder.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "drives a real model through scripts/memory-eval/live.sh"]
async fn live_memory_harness() {
    let Ok(out) = std::env::var("PHILIUM_LIVE_MEMORY") else { return };
    let out = std::path::PathBuf::from(out);
    let ctx = Ctx::test();
    mcp::init(&ctx).unwrap();
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    repos::insert(&ctx.db, "self", "philium", &repo.to_string_lossy(), "main", None, None).unwrap();
    ctx.db.exec("INSERT INTO agents(id,name,repo_id,model_ref,created_at,last_active_at) VALUES('w','wren','self','p/m',0,0),('n','newt','self','p/m',0,0)", []).unwrap();
    // The real prompt line that tells agents about memory.
    let rules = agents::prompt_rules(&ctx, false);
    let line = rules.lines().filter(|l| l.contains("memory_")).map(str::trim).collect::<Vec<_>>().join("\n");
    assert!(line.contains("Repo memory:") && line.contains("Before that report"), "memory lines in prompt: {line}");
    let url = ctx.mcp_url.get().unwrap().clone();
    let cfg = |id: &str| json!({"mcpServers":{"philium":{"type":"http","url":url,"headers":{"Authorization":format!("Bearer {}", mcp::issue_token(id))}}}});
    std::fs::write(out.join("wren.json"), cfg("w").to_string()).unwrap();
    std::fs::write(out.join("newt.json"), cfg("n").to_string()).unwrap();
    std::fs::write(out.join("prompt-line.txt"), &line).unwrap();
    std::fs::write(out.join("ready"), "").unwrap();
    // Phase 2: build newt's start-up index for its task, as provision would.
    while !out.join("phase2").exists() { tokio::time::sleep(Duration::from_millis(200)).await; }
    let task = std::fs::read_to_string(out.join("phase2")).unwrap();
    let index = memory::index(&ctx.db, "self", Some(repo), &task, memory::INDEX_BUDGET).unwrap().unwrap_or_default();
    std::fs::write(out.join("newt-index.md"), &index).unwrap();
    std::fs::write(out.join("indexed"), "").unwrap();
    while !out.join("stop").exists() { tokio::time::sleep(Duration::from_millis(200)).await; }
    let notes = ctx.db.query("SELECT kind,title,body,files,keys,author,uses FROM memories WHERE status='active'", []).unwrap();
    std::fs::write(out.join("memories.json"), serde_json::to_string_pretty(&notes).unwrap()).unwrap();
    let saves = ctx.db.query("SELECT count(*) AS n FROM events WHERE kind='memory_save'", []).map(|r| r[0]["n"].clone()).unwrap_or_default();
    std::fs::write(out.join("done"), saves.to_string()).unwrap();
}
