//! Human-enrolled SQL contracts. A successful lane is not a release approval.
use crate::{
    ctx::Ctx,
    db::now,
    release::release_intake::{graph, local_git},
};
use rusqlite::{
    hooks::{AuthAction as A, AuthContext, Authorization as Z},
    limits::Limit,
    params, Connection,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;
const DB:&str="CREATE TABLE IF NOT EXISTS sql_profiles(repo TEXT PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,driver TEXT NOT NULL,pin TEXT NOT NULL,blob TEXT NOT NULL);CREATE TABLE IF NOT EXISTS sql_receipts(id INTEGER PRIMARY KEY,repo TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,seq INTEGER NOT NULL,report TEXT NOT NULL);CREATE INDEX IF NOT EXISTS sql_receipt_lookup ON sql_receipts(repo,seq,id)";
static LANE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
fn digest(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}
fn safe_path(p: &str, ext: &str) -> bool {
    p.len() <= 200
        && p.ends_with(ext)
        && p.split('/').all(|s| {
            !s.is_empty()
                && !s.starts_with('.')
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
}
fn spec(raw: &str) -> Result<Value, String> {
    let v = crate::release::release_document::strict_value(raw).ok_or("Invalid or ambiguous driver JSON")?;
    if !v["schema"].is_null() && !v["schema"].as_str().is_some_and(|p| safe_path(p, ".sql")) {
        return Err("Invalid SQL schema path".into());
    }
    let cs = v["cases"]
        .as_array()
        .filter(|v| (1..=8).contains(&v.len()))
        .ok_or("Driver requires 1 to 8 contracts")?;
    let mut seen = BTreeSet::new();
    for c in cs {
        let id = c["id"].as_str().unwrap_or("");
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            || !seen.insert(id)
            || !(if c.get("document").is_some() {
                c["document"]
                    .as_str()
                    .is_some_and(|p| safe_path(p, ".json"))
                    && c["pointer"].is_string()
                    && c.get("expect").is_some()
            } else {
                v["schema"].is_string()
                    && c["query"].is_string()
                    && c["seed"].is_string()
                    && c["expect"].is_array()
            })
        {
            return Err("Invalid or duplicate SQL contract".into());
        }
    }
    if let Some(live) = v.get("live_cases") {
        let xs = live
            .as_array()
            .filter(|xs| (1..=4).contains(&xs.len()))
            .ok_or("Choose 1 to 4 live contracts")?;
        for c in xs {
            let id = c["id"].as_str().unwrap_or("");
            if id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                || !seen.insert(id)
                || !c["path"]
                    .as_str()
                    .is_some_and(crate::release::release_http::valid_path)
                || !c["pointer"].is_string()
                || c.get("expect").is_none()
            {
                return Err("Invalid or duplicate live contract".into());
            }
        }
    }
    let mut ids: BTreeSet<String> = seen.into_iter().map(str::to_owned).collect();
    crate::release::release_command::validate(&v, &mut ids)?;
    Ok(v)
}
/// Checks kept by Philium itself rather than in a registered checkout.
pub(crate) const KEPT: &str = "kept-by-philium";
/// Where a checkout's checks live: a registered checkout, or Philium's own store inside its
/// private data folder, which no agent can read or change and no pull request can touch.
fn checks_dir(ctx: &Ctx, repo: &str, driver: &str) -> Result<std::path::PathBuf, String> {
    if driver == KEPT {
        if repo.is_empty() || !repo.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err("Checkout unavailable".into());
        }
        return Ok(ctx.data_dir.join("checks").join(repo));
    }
    let r = ctx.db.query("SELECT path FROM repos WHERE id=?", [driver])?.pop().ok_or("Driver not registered")?;
    Ok(std::path::PathBuf::from(r["path"].as_str().ok_or("Missing driver path")?))
}
/// Put a checks file into Philium's own store for this checkout and commit it there.
fn keep(ctx: &Ctx, repo: &str, raw: &str, message: &str) -> Result<(), String> {
    spec(raw)?;
    let dir = checks_dir(ctx, repo, KEPT)?;
    std::fs::create_dir_all(dir.join("philium")).map_err(|e| e.to_string())?;
    let git = |args: &[&str]| crate::workspace::git(&dir, args);
    if !dir.join(".git").exists() {
        git(&["init", "-q", "-b", "main"])?;
    }
    std::fs::write(dir.join("philium/sql-contracts.json"), raw).map_err(|e| e.to_string())?;
    git(&["add", "--", "philium/sql-contracts.json"])?;
    git(&["-c", "user.name=Philium", "-c", "user.email=philium@localhost.invalid", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-q", "--allow-empty", "-m", message])?;
    Ok(())
}
const PROPOSALS: &str = "CREATE TABLE IF NOT EXISTS release_check_proposals(id INTEGER PRIMARY KEY AUTOINCREMENT,repo TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,agent TEXT NOT NULL,contracts TEXT NOT NULL,created INTEGER NOT NULL,state TEXT NOT NULL DEFAULT 'proposed')";
/// An agent's proposal for a checkout's checks. It changes nothing until the person accepts it
/// in Review and then confirms the checks. Agents propose facts about committed files and the
/// database only; checks that run a program against a live environment are the person's to set up.
pub(crate) fn propose(ctx: &Ctx, repo: &str, agent: &str, contracts: &Value) -> Result<Value, String> {
    let raw = serde_json::to_string(contracts).map_err(|_| "Invalid checks")?;
    if raw.len() > 32768 {
        return Err("Checks exceed 32 KiB".into());
    }
    let v = spec(&raw).map_err(|e| format!("{e}. Send {{\"cases\":[...]}} with 1 to 8 checks: a file check has id, document (a .json path), pointer and expect; a database check has id, query, seed and expect (an array of rows) and needs a top-level schema (a .sql path)."))?;
    if v.get("live_cases").is_some() || v.get("targets").is_some() {
        return Err("Propose file and database checks only. Checks on a running product are set up by the person.".into());
    }
    ctx.db.with(|c| c.execute_batch(PROPOSALS))?;
    ctx.db.exec("INSERT INTO release_check_proposals(repo,agent,contracts,created) VALUES(?,?,?,?)", params![repo, agent, raw, now()])?;
    ctx.emit("release:proposals", json!({ "repo_id": repo }));
    Ok(json!({"proposed": v["cases"].as_array().map(Vec::len).unwrap_or(0), "next": "The person reviews these in Review. Nothing counts until they confirm them."}))
}
/// What the person is about to confirm, in a shape the form can list line by line.
fn preview(v: &Value) -> Value {
    let cases: Vec<Value> = v["cases"].as_array().into_iter().flatten().map(|c| match c["document"].as_str() {
        Some(doc) => json!({"id":c["id"],"kind":"committed file","what":format!("{doc} at {}", c["pointer"].as_str().unwrap_or("")),"expect":c["expect"],"why":c["why"]}),
        None => json!({"id":c["id"],"kind":"database fact","what":c["query"],"expect":c["expect"],"why":c["why"]}),
    }).collect();
    let live: Vec<Value> = v["live_cases"].as_array().into_iter().flatten().map(|c| json!({"id":c["id"],"kind":"running product (loopback observer)","what":format!("GET {} at {}", c["path"].as_str().unwrap_or(""), c["pointer"].as_str().unwrap_or("")),"expect":c["expect"]})).collect();
    let line = |c: &Value| format!("{} {}", c["program"].as_str().unwrap_or(""), c["args"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|a| if a.contains(' ') { format!("'{a}'") } else { a.to_owned() }).collect::<Vec<_>>().join(" "));
    let targets: Vec<Value> = v["targets"].as_array().into_iter().flatten().map(|t| {
        let checks: Vec<Value> = t["cases"].as_array().into_iter().flatten().map(|c| json!({"id":c["id"],"what":line(c),"expect":if c["pointer"].is_string(){json!({"at":c["pointer"],"equals":c["expect"]})}else if c["expect_text"].is_string(){json!({"output":c["expect_text"]})}else{json!({"output contains":c["expect_contains"]})}})).collect();
        let identity = if t["identity"].is_object() { json!({"what":line(&t["identity"]),"revision":t["identity"]["revision"],"digest":t["identity"]["digest"]}) } else { Value::Null };
        json!({"name":t["name"],"identity":identity,"cases":checks})
    }).collect();
    // The committed files these checks read: each document, and the schema behind the SQL checks.
    let mut files: BTreeSet<String> = v["cases"].as_array().into_iter().flatten().filter_map(|c| c["document"].as_str().map(str::to_owned)).collect();
    if v["cases"].as_array().into_iter().flatten().any(|c| c["document"].is_null()) {
        files.extend(v["schema"].as_str().map(str::to_owned));
    }
    json!({"cases":cases,"live_cases":live,"targets":targets,"programs":crate::release::release_command::programs(v),"release_records":v["release_records"]==true,"files":files})
}
fn observe(schema: &str, c: &Value) -> Option<String> {
    let mut db = Connection::open_in_memory().ok()?;
    db.execute_batch(
        "pragma temp_store=memory;pragma trusted_schema=off;pragma max_page_count=2048;",
    )
    .ok()?;
    let cap: i64 = db
        .query_row("pragma hard_heap_limit=33554432", [], |r| r.get(0))
        .ok()?;
    if !(1..=33554432).contains(&cap) {
        return None;
    }
    db.set_limit(Limit::SQLITE_LIMIT_LENGTH, 262144).ok()?;
    let start = Instant::now();
    db.progress_handler(1000, Some(move || start.elapsed() > Duration::from_secs(1)))
        .ok()?;
    db.authorizer(Some(|c: AuthContext<'_>| {
        if matches!(c.database_name, None | Some("main"))
            && match c.action {
                A::CreateTable { .. }
                | A::CreateIndex { .. }
                | A::CreateView { .. }
                | A::Select
                | A::Read { .. }
                | A::Insert { .. }
                | A::Update { .. }
                | A::Delete { .. }
                | A::Transaction { .. }
                | A::Recursive => true,
                // SQLite asks for this once for every index it creates, to fill it.
                A::Reindex { .. } => true,
                A::Function { function_name: f } => matches!(
                    f,
                    "count"
                        | "min"
                        | "max"
                        | "sum"
                        | "coalesce"
                        | "abs"
                        | "lower"
                        | "upper"
                        | "length"
                ),
                _ => false,
            }
        {
            Z::Allow
        } else {
            Z::Deny
        }
    }))
    .ok()?;
    db.execute_batch(schema).ok()?;
    db.execute_batch(c["seed"].as_str()?).ok()?;
    let mut stmt = db.prepare(c["query"].as_str()?).ok()?;
    let n = stmt.column_count();
    if !stmt.readonly() || n == 0 || n > 16 {
        return None;
    }
    let mut rows = stmt.query([]).ok()?;
    let mut result = vec![];
    let mut size = 0;
    while let Some(r) = rows.next().ok()? {
        if result.len() >= 64 {
            return None;
        }
        let mut cells = vec![];
        for i in 0..n {
            use rusqlite::types::ValueRef::*;
            cells.push(match r.get_ref(i).ok()? {
                Null => Value::Null,
                Integer(i) => json!(i),
                Text(t) if t.len() <= 8192 => json!(std::str::from_utf8(t).ok()?),
                _ => return None,
            });
        }
        size += serde_json::to_vec(&cells).ok()?.len();
        if size > 16384 {
            return None;
        }
        result.push(cells);
    }
    let actual = json!(result);
    Some(format!(
        "{}:{}",
        if c["expect"] == actual {
            "pass"
        } else {
            "mismatch"
        },
        digest(&serde_json::to_vec(&actual).ok()?)
    ))
}
pub fn worker() -> Option<()> {
    let mut b = vec![];
    std::io::stdin().take(270001).read_to_end(&mut b).ok()?;
    if b.len() > 270000 {
        return None;
    }
    let p: Value = serde_json::from_slice(&b).ok()?;
    let schema = p["schema"].as_str()?;
    let cases = p["cases"].as_array()?;
    if cases.len() > 8 {
        return None;
    }
    let rows: Vec<_> = cases
        .iter()
        .map(|c| [observe(schema, c), observe(schema, c)])
        .collect();
    println!("{}", json!(rows));
    Some(())
}
async fn run_one(path: &Path, oid: &str, v: &Value) -> Option<Value> {
    let cases = v["cases"].as_array()?;
    let sql: Vec<_> = cases
        .iter()
        .filter(|c| c.get("document").is_none())
        .collect();
    let rows = if sql.is_empty() {
        Value::Null
    } else {
        run_sql(path, oid, &json!({"schema":v["schema"],"cases":sql}))
            .await
            .unwrap_or(Value::Null)
    };
    let mut i = 0;
    let mut out = vec![];
    for c in cases {
        if let Some(p) = c["document"].as_str() {
            let mut attempts = vec![];
            for _ in 0..2 {
                // Committed documents may be as large as the document reader accepts.
                let s = crate::release::release_intake::local_git_limited(
                    path,
                    &["cat-file", "blob", &format!("{oid}:{p}")],
                    true,
                    1_048_576,
                )
                .await
                .ok();
                attempts.push(s.and_then(|d| crate::release::release_document::observe(&d, c)));
            }
            out.push(json!(attempts));
        } else {
            out.push(rows[i].clone());
            i += 1;
        }
    }
    Some(json!(out))
}
async fn run_sql(path: &Path, oid: &str, v: &Value) -> Option<Value> {
    let schema = local_git(
        path,
        &[
            "cat-file",
            "blob",
            &format!("{oid}:{}", v["schema"].as_str()?),
        ],
    )
    .await
    .ok()?;
    let mut p = tokio::process::Command::new(std::env::current_exe().ok()?)
        .arg("--observe-sql-contract")
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut stdin = p.stdin.take()?;
        stdin
            .write_all(&serde_json::to_vec(&json!({"schema":schema,"cases":v["cases"]})).ok()?)
            .await
            .ok()?;
        drop(stdin);
        let out = p.wait_with_output().await.ok()?;
        if !out.status.success() || out.stdout.len() > 4096 {
            return None;
        }
        serde_json::from_slice(&out.stdout).ok()
    })
    .await
    .ok()
    .flatten()
}
/// True only when the commit is readable and the path is not in its tree.
async fn missing(path: &Path, rev: &str, file: &str) -> bool {
    local_git(path, &["ls-tree", "--name-only", rev, "--", file]).await.is_ok_and(|out| out.is_empty())
}
fn stable<'a>(obs: &'a Value, i: usize) -> Option<&'a str> {
    let a = obs[i][0].as_str()?;
    if Some(a) == obs[i][1].as_str() {
        Some(a)
    } else {
        None
    }
}

pub async fn call(
    ctx: &Ctx,
    method: &str,
    a: &Value,
    repo: &str,
    o: &str,
    path: &Path,
) -> Result<Value, String> {
    ctx.db.with(|c| c.execute_batch(DB))?;
    ctx.db.with(|c|c.execute_batch("CREATE TABLE IF NOT EXISTS release_stage_ports(repo TEXT PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,port INTEGER NOT NULL);CREATE TABLE IF NOT EXISTS release_observer_programs(repo TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,name TEXT NOT NULL,path TEXT NOT NULL,PRIMARY KEY(repo,name));CREATE TABLE IF NOT EXISTS release_confirmations(repo TEXT PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,pin TEXT NOT NULL,confirmed INTEGER NOT NULL)"))?;
    // Keep this checkout's checks in Philium's own store: one checks file is copied in and
    // committed there. The person still reads and confirms them before anything counts.
    if method == "sql_import" {
        let _guard = LANE.try_lock().map_err(|_| "Comparison in progress")?;
        let file = Path::new(a["file"].as_str().map(str::trim).filter(|f| f.starts_with('/')).ok_or("Enter the absolute path of a checks file")?);
        let meta = std::fs::metadata(file).map_err(|_| "That file does not exist")?;
        if !meta.is_file() || meta.len() > 32768 {
            return Err("Choose a checks file under 32 KiB".into());
        }
        let raw = std::fs::read_to_string(file).map_err(|_| "That file cannot be read as text")?;
        keep(ctx, repo, &raw, "Checks imported from a file")?;
        return Ok(json!({"driver": KEPT}));
    }
    // What agents have proposed for this checkout, in the same plain shape as pinned checks.
    if method == "sql_proposals" {
        ctx.db.with(|c| c.execute_batch(PROPOSALS))?;
        let rows = ctx.db.query("SELECT id,agent,contracts,created FROM release_check_proposals WHERE repo=? AND state='proposed' ORDER BY id DESC LIMIT 5", [repo])?;
        return Ok(json!(rows
            .into_iter()
            .filter_map(|r| {
                let v = spec(r["contracts"].as_str()?).ok()?;
                Some(json!({"id":r["id"],"agent":r["agent"],"created":r["created"],"checks":preview(&v)}))
            })
            .collect::<Vec<_>>()));
    }
    // Accepting moves a proposal into Philium's store. The person still has to read and confirm.
    if method == "sql_accept" || method == "sql_dismiss" {
        ctx.db.with(|c| c.execute_batch(PROPOSALS))?;
        let id = a["id"].as_i64().ok_or("Choose a proposal")?;
        let row = ctx.db.query("SELECT contracts FROM release_check_proposals WHERE repo=? AND id=? AND state='proposed'", params![repo, id])?.pop().ok_or("That proposal is no longer open")?;
        let accept = method == "sql_accept";
        if accept {
            let _guard = LANE.try_lock().map_err(|_| "Comparison in progress")?;
            keep(ctx, repo, row["contracts"].as_str().ok_or("Invalid proposal")?, "Checks proposed by an agent and accepted")?;
        }
        ctx.db.exec("UPDATE release_check_proposals SET state=? WHERE repo=? AND id=?", params![if accept { "accepted" } else { "dismissed" }, repo, id])?;
        return Ok(json!({"driver": KEPT}));
    }
    // What to tell an agent that drafts checks. With a verified pull request it names the release.
    if method == "sql_brief" {
        let range = match a["generation"].as_i64() {
            Some(seq) => {
                let rows = ctx.db.query("SELECT pr,base,head FROM release_refs WHERE repo=? AND origin=? AND seq=?", params![repo, o, seq])?;
                let r = rows.first().ok_or("Generation does not belong to this checkout")?;
                format!("for pull request #{}. The target is {} and the release head is {}. Run `git diff --stat {}...{}` and read the changed files that matter", r["pr"].as_i64().unwrap_or(0), r["base"].as_str().unwrap_or(""), r["head"].as_str().unwrap_or(""), r["base"].as_str().unwrap_or(""), r["head"].as_str().unwrap_or(""))
            }
            None => "for this checkout. Read its recent history with `git log --stat -15` and the files that matter".to_owned(),
        };
        return Ok(json!(format!(
            "Draft release checks {range}: data migrations, API descriptions, permissions and configuration defaults. Do not change any file and do not start the product.\n\n\
             A check is one fact that must be true in a release and that a wrong change would break. Propose at most 8, the most important first. Two kinds exist:\n\
             1. A value in a committed JSON file: {{\"id\":\"short-name\",\"why\":\"one plain sentence a manager would understand\",\"document\":\"path/in/repo.json\",\"pointer\":\"/json/pointer\",\"expect\":<the JSON value>}}\n\
             2. A fact about the database after one SQL schema file is applied with SQLite: {{\"id\":\"short-name\",\"why\":\"one plain sentence\",\"seed\":\"INSERT ...;\",\"query\":\"SELECT ...\",\"expect\":[[...rows...]]}}, with the schema file named once at the top as \"schema\":\"path/to/file.sql\".\n\n\
             Send them once with the tool `checks_propose`, as {{\"contracts\":{{\"schema\":\"...\",\"cases\":[...]}}}} (leave out schema when there is no database check). If the tool refuses, fix what it names and send again. \
             Then reply with one plain sentence per check saying what it protects. The person reads and confirms them in Review; nothing counts before that."
        )));
    }
    // Read-only look at a verifier's current checks, before the person confirms them by pinning.
    if method == "sql_preview" {
        let driver = a["driver"].as_str().filter(|d| *d != repo).ok_or("Choose a separate trusted driver checkout")?;
        let dir = checks_dir(ctx, repo, driver)?;
        let p = dir.as_path();
        let pin = local_git(p, &["rev-parse", "--verify", "HEAD^{commit}"]).await?;
        let raw = local_git(p, &["cat-file", "blob", &format!("{pin}:philium/sql-contracts.json")]).await.map_err(|_| "This checkout has no committed philium/sql-contracts.json")?;
        let mut out = preview(&spec(&raw)?);
        out["pin"] = json!(pin);
        return Ok(out);
    }
    if method == "sql_drivers" {
        return Ok(json!(ctx.db.query(
            "SELECT id,name FROM repos WHERE id!=? ORDER BY name,id LIMIT 200",
            [repo]
        )?));
    }
    if method == "sql_profile" {
        return Ok(ctx
            .db
            .query("SELECT p.driver,p.pin,p.blob,d.name AS driver_name,d.path AS driver_path,(SELECT port FROM release_stage_ports s WHERE s.repo=p.repo) AS observer_port,(SELECT confirmed FROM release_confirmations c WHERE c.repo=p.repo AND c.pin=p.pin) AS confirmed FROM sql_profiles p LEFT JOIN repos d ON d.id=p.driver WHERE p.repo=?", [repo])?
            .pop()
            .map(|mut row| {
                let checks = row["blob"].as_str().and_then(|b| spec(b).ok()).map(|v| preview(&v)).unwrap_or(Value::Null);
                row["checks"] = checks;
                row["programs"] = json!(ctx.db.query("SELECT name,path FROM release_observer_programs WHERE repo=? ORDER BY name", [repo]).unwrap_or_default());
                if let Some(o) = row.as_object_mut() {
                    o.remove("blob");
                }
                row
            })
            .unwrap_or(Value::Null));
    }
    if method == "sql_enroll" {
        let _guard = LANE.try_lock().map_err(|_| "Comparison in progress")?;
        let driver = a["driver"]
            .as_str()
            .filter(|d| *d != repo)
            .ok_or("Choose a separate trusted driver checkout")?;
        let dir = checks_dir(ctx, repo, driver)?;
        let p = dir.as_path();
        let common = |dir: &Path| dir.canonicalize().map_err(|_| "Missing checkout");
        let driver_git = local_git(
            p,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?;
        let product_git = local_git(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?;
        if common(Path::new(&driver_git))? == common(Path::new(&product_git))? {
            return Err("Driver cannot share the candidate object repository".into());
        }
        let pin = local_git(p, &["rev-parse", "--verify", "HEAD^{commit}"]).await?;
        let raw = local_git(
            p,
            &[
                "cat-file",
                "blob",
                &format!("{pin}:philium/sql-contracts.json"),
            ],
        )
        .await?;
        let v = spec(&raw)?;
        let snapshot = serde_json::to_string(&v).map_err(|_| "Invalid contract")?;
        if snapshot.len() > 32768 {
            return Err("Driver exceeds 32 KiB".into());
        }
        // Client programs the contract's command checks run. The person says where each one is.
        let mut enrolled = vec![];
        let entered = a["programs"].as_object().cloned().unwrap_or_default();
        for name in crate::release::release_command::programs(&v) {
            let given = entered.get(&name).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).ok_or_else(|| format!("These checks run the {name} client. Enter the absolute path of that program."))?;
            enrolled.push((name.clone(), crate::release::release_command::enroll_path(&name, given, &[p, path])?));
        }
        let port = if a["stage_port"].is_null() {
            0
        } else {
            a["stage_port"]
                .as_u64()
                .filter(|p| (1024..=65535).contains(p))
                .ok_or("Choose an explicit unprivileged local observer port")?
        };
        ctx.db.with(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO sql_profiles(repo,driver,pin,blob) VALUES(?,?,?,?)",
                params![repo, driver, pin, snapshot],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO release_stage_ports(repo,port) VALUES(?,?)",
                params![repo, port as i64],
            )?;
            tx.execute("DELETE FROM release_observer_programs WHERE repo=?", params![repo])?;
            for (name, path) in &enrolled {
                tx.execute("INSERT INTO release_observer_programs(repo,name,path) VALUES(?,?,?)", params![repo, name, path])?;
            }
            // Pinning is the person's confirmation of exactly these checks.
            tx.execute("INSERT OR REPLACE INTO release_confirmations(repo,pin,confirmed) VALUES(?,?,?)", params![repo, pin, now()])?;
            tx.commit()
        })?;
        return Ok(json!({"pin":pin,"cases":v["cases"].as_array().unwrap().len()}));
    }
    let seq = a["generation"].as_i64().ok_or("Select a generation")?;
    let r = ctx
        .db
        .query(
            "SELECT base,head,pr FROM release_refs WHERE repo=? AND origin=? AND seq=?",
            params![repo, o, seq],
        )?
        .pop()
        .ok_or("Generation does not belong to this checkout")?;
    if method == "sql_receipt" {
        let rows = ctx.db.query(
            "SELECT report FROM sql_receipts WHERE repo=? AND seq=? ORDER BY id DESC LIMIT 1",
            params![repo, seq],
        )?;
        return match rows.first() {
            None => Ok(Value::Null),
            Some(row) => serde_json::from_str(row["report"].as_str().unwrap_or(""))
                .map_err(|_| "Invalid receipt".into()),
        };
    }
    if method != "sql_compare" {
        return Err("Unknown contract action".into());
    }
    let _guard = LANE
        .try_lock()
        .map_err(|_| "A local comparison is already running")?;
    let profile = ctx
        .db
        .query(
            "SELECT driver,pin,blob FROM sql_profiles WHERE repo=?",
            [repo],
        )?
        .pop()
        .ok_or("Enroll a trusted driver first")?;
    let raw = profile["blob"].as_str().ok_or("Missing enrolled driver")?;
    let mut v = spec(raw)?;
    let base = r["base"].as_str().ok_or("Missing base")?;
    let head = r["head"].as_str().ok_or("Missing head")?;
    let mut record_pin = Value::Null;
    let mut verified_evidence = json!({});
    let mut evidence_status = json!({});
    let records = v["release_records"] == true;
    if v["release_records"] == true {
        v["artifacts"] = json!({});
        v["release_review"] = Value::Null;
        let load = async {
            let dir = checks_dir(ctx, repo, profile["driver"].as_str()?).ok()?;
            let dp = dir.as_path();
            let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
            let d = std::fs::canonicalize(local_git(dp, &args).await.ok()?).ok()?;
            let p = std::fs::canonicalize(local_git(path, &args).await.ok()?).ok()?;
            if d == p {
                return None;
            }
            let rev = local_git(dp, &["rev-parse", "--verify", "HEAD^{commit}"])
                .await
                .ok()?;
            let pin = profile["pin"].as_str()?;
            if local_git(dp, &["merge-base", "--all", &rev, pin])
                .await
                .ok()?
                != pin
            {
                return None;
            }
            let bytes = crate::release::release_intake::local_git_output(
                dp,
                &[
                    "cat-file",
                    "blob",
                    &format!("{rev}:philium/releases/{head}.json"),
                ],
                true,
            )
            .await
            .ok()?;
            if bytes.len() > 32768 {
                return None;
            }
            let att = crate::release::release_document::strict_value(&bytes)?;
            if att["driver_pin"] != pin
                || att["origin"] != o
                || att["pr"] != r["pr"]
                || att["base"] != base
                || att["head"] != head
            {
                return None;
            }
            let mut evidence = json!({});
            // Why each named evidence file did or did not count, so the operator sees the cause.
            let mut status = json!({});
            if let Some(rows) = att["evidence"].as_object().filter(|m| m.len() <= 12) {
                for (id, r) in rows {
                    let Some(p) = r["path"]
                        .as_str()
                        .filter(|p| p.starts_with("philium/evidence/") && safe_path(p, ".json"))
                    else {
                        status[id] = json!("invalid");
                        continue;
                    };
                    let Some(bytes) = crate::release::release_intake::local_git_output(
                        dp,
                        &["cat-file", "blob", &format!("{rev}:{p}")],
                        true,
                    )
                    .await
                    .ok() else {
                        status[id] = json!("missing");
                        continue;
                    };
                    if bytes.len() > 32768 {
                        status[id] = json!("invalid");
                        continue;
                    }
                    let hash = digest(bytes.as_bytes());
                    if r["sha256"] != hash {
                        status[id] = json!("altered");
                        continue;
                    }
                    let Some(e) = crate::release::release_document::strict_value(&bytes) else {
                        status[id] = json!("invalid");
                        continue;
                    };
                    if e["case"] == id.as_str()
                        && e["head"] == head
                        && e["status"] == "pass"
                        && e["observation"]
                            .as_str()
                            .is_some_and(|s| !s.trim().is_empty())
                    {
                        evidence[id] = json!(hash);
                        status[id] = json!("verified");
                    } else {
                        status[id] = json!("not_for_this_head");
                    }
                }
            }
            Some((rev, att, evidence, status))
        }
        .await;
        if let Some((pin, att, evidence, status)) = load {
            evidence_status = status;
            verified_evidence = evidence;
            record_pin = json!(pin);
            v["artifacts"][head] = att["artifact"].clone();
            v["release_review"] = att;
        }
    }
    let g = graph(path, o, base, head).await?;
    let ancestor = g["merge_base"].as_str().ok_or("Missing common ancestor")?;
    let parents: Vec<&str> = g["commits"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|n| n["oid"] == head)
        .and_then(|x| x["parents"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let preflight = now();
    crate::checks::remember(
        &ctx.db,
        repo,
        preflight,
        crate::environments::call("profiles", json!({})).await,
    )?;
    let mut obs = BTreeMap::new();
    let membership = crate::release::release_members::call(ctx, repo, o, path, seq, false).await?;
    let children = membership["landed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some((r["pr"].as_i64()?, r["oid"].as_str()?)))
        .filter(|(_, oid)| {
            g["commits"]
                .as_array()
                .is_some_and(|cs| cs.iter().any(|c| c["oid"] == *oid))
        })
        .collect::<Vec<_>>();
    let mut pins = BTreeSet::from([head, base, ancestor]);
    if parents.len() == 2 {
        pins.extend(parents.iter().copied());
    }
    for pin in pins {
        obs.insert(pin, run_one(path, pin, &v).await.unwrap_or(Value::Null));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    for (_, pin) in children.iter().take(8) {
        if !obs.contains_key(pin) {
            let Ok(value) = tokio::time::timeout_at(deadline, run_one(path, pin, &v)).await else {
                break;
            };
            obs.insert(*pin, value.unwrap_or(Value::Null));
        }
    }
    let mut cases = vec![];
    for (i, c) in v["cases"].as_array().unwrap().iter().enumerate() {
        let s = |rev: &str| obs.get(rev).and_then(|x| stable(x, i));
        let b = s(base);
        let h = s(head);
        let pass = |r: Option<&str>| r.is_some_and(|s| s.starts_with("pass:"));
        // A check on a file the target does not have is new in this release. There is nothing
        // to compare it with, which is different from a comparison that could not be made.
        let source = c["document"].as_str().or(v["schema"].as_str()).unwrap_or("");
        let fresh = b.is_none() && pass(h) && !source.is_empty() && missing(path, base, source).await && missing(path, ancestor, source).await;
        let state = match (b, h) {
            _ if fresh => "candidate_pass",
            (Some(_), Some(_)) if pass(h) => "candidate_pass",
            (Some(_), Some(_)) if b == h => "same_failure_on_target",
            (Some(_), Some(_)) if pass(b) && pass(s(ancestor)) => {
                if parents.len() == 2 && parents.iter().all(|p| pass(s(p))) {
                    "composed_head_regression"
                } else {
                    "release_range_regression"
                }
            }
            (Some(_), Some(_)) => "failure_unattributed",
            _ => "incomplete",
        };
        let landed_evidence=children.iter().map(|(pr,oid)|{let child=s(oid);json!({"pr":pr,"oid":oid,"result":if child.is_none(){"untested"}else if pass(child){"pass"}else if child==h{"same_failure_as_candidate"}else{"different_failure"}})}).collect::<Vec<_>>();
        cases.push(json!({"id":c["id"],"state":state,"landed_evidence":landed_evidence,"new_at_head":fresh}));
    }
    let blocked = cases.iter().any(|c| {
        matches!(
            c["state"].as_str(),
            Some("composed_head_regression" | "release_range_regression")
        )
    });
    let port = ctx
        .db
        .query("SELECT port FROM release_stage_ports WHERE repo=?", [repo])?
        .pop()
        .and_then(|r| r["port"].as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .filter(|n| *n >= 1024);
    let provenance = stage_probe(port, head, v["artifacts"][head].as_str().unwrap_or("")).await;
    let mut live = vec![];
    for c in v["live_cases"].as_array().into_iter().flatten() {
        let mut observations = vec![];
        if let (Some(port), Some(hash), Some(endpoint)) = (
            port,
            v["artifacts"][head]
                .as_str()
                .and_then(|s| s.strip_prefix("sha256:")),
            c["path"].as_str(),
        ) {
            if provenance["state"] == "match" {
                for _ in 0..2 {
                    observations.push(
                        crate::release::release_http::sample(port, endpoint, head, hash)
                            .await
                            .and_then(|body| crate::release::release_document::observe(&body, c)),
                    );
                }
            }
        }
        let s = match observations.as_slice() {
            [Some(a), Some(b)] if a == b => {
                if a.starts_with("pass:") {
                    "pass"
                } else {
                    "mismatch"
                }
            }
            _ => "unknown",
        };
        live.push(json!({"id":c["id"],"state":s,"observations":observations}));
    }
    // Observation through client programs the person enrolled (a hosted environment's own
    // CLI, kubectl for a local cluster). The commands are the pinned, confirmed ones.
    let home = crate::pilot::real_home().or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from)).unwrap_or_default();
    let program = |name: &str| ctx.db.query("SELECT path FROM release_observer_programs WHERE repo=? AND name=?", params![repo, name]).ok().and_then(|mut r| r.pop()).and_then(|r| r["path"].as_str().map(str::to_owned));
    let argv = |c: &Value| c["args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect::<Vec<_>>()).unwrap_or_default();
    let expected_artifact = v["artifacts"][head].as_str().unwrap_or("").to_owned();
    let mut targets = vec![];
    for t in v["targets"].as_array().cloned().unwrap_or_default() {
        let ident = t["identity"].clone();
        let identify = || async {
            if !ident.is_object() {
                return json!({"state":"absent","count":0});
            }
            let out = match program(ident["program"].as_str().unwrap_or("")) {
                Some(path) => crate::release::release_command::run(&path, &argv(&ident), &home).await,
                None => None,
            };
            let report = out.map(|o| crate::release::release_command::identity_report(&o, &ident, now())).unwrap_or_else(|| json!({}));
            crate::release::release_stage::assess(head, &expected_artifact, &report, now())
        };
        let before = identify().await;
        for c in t["cases"].as_array().into_iter().flatten() {
            let mut observations = vec![];
            // With a declared identity only a matching deployment is sampled. Without one the
            // behavior is still shown, but it can never count toward a decision.
            if before["state"] == "match" || before["state"] == "absent" {
                if let Some(path) = program(c["program"].as_str().unwrap_or("")) {
                    for _ in 0..2 {
                        observations.push(crate::release::release_command::run(&path, &argv(c), &home).await.and_then(|o| crate::release::release_command::judge(&o, c)));
                    }
                }
            }
            let s = match observations.as_slice() {
                [Some(a), Some(b)] if a == b => if a.starts_with("pass:") { "pass" } else { "mismatch" },
                _ => "unknown",
            };
            live.push(json!({"id":c["id"],"state":s,"observations":observations,"target":t["name"]}));
        }
        let after = identify().await;
        targets.push(json!({"name":t["name"],"identity_before":before,"identity_after":after}));
    }
    let after = if live.iter().all(|c| c.get("target").is_some()) {
        Value::Null
    } else {
        stage_probe(port, head, v["artifacts"][head].as_str().unwrap_or("")).await
    };
    let report = json!({"generation":seq,"pr":r["pr"],"observed":now(),"target":base,"head":head,"ancestor":ancestor,"parents":parents,"driver":profile["driver"],"driver_pin":profile["pin"],"contract_digest":digest(raw.as_bytes()),"sqlite":rusqlite::version(),"cases":cases,"observations":obs,"staging":"not_verified","deployment_identity":provenance,"deployment_after":after,"live_cases":live,"release_decision":if blocked{"not_ready_at_tested_head"}else{"incomplete"}});
    let mut report = report;
    report["base"] = json!(base);
    // The independently recorded artifact for exactly this head, or null when there is none.
    report["artifact"] = v["artifacts"][head].clone();
    report["release_records"] = json!(records);
    report["observer_configured"] = json!(port.is_some());
    report["targets"] = json!(targets);
    report["checks_confirmed_ms"] = ctx.db.query("SELECT confirmed FROM release_confirmations WHERE repo=? AND pin=?", params![repo, profile["pin"].as_str()])?.pop().map(|r| r["confirmed"].clone()).unwrap_or(Value::Null);
    let att = &v["release_review"];
    report["review_attestation"] = if att.is_object() {
        json!({"recorded":true,"all_changes_accounted_for":att["all_changes_accounted_for"]==true,"code_review_complete":att["code_review_complete"]==true,"cleanup_verified":att["cleanup_verified"]==true,"unresolved_findings":att["unresolved_findings"].as_array().map(Vec::len),"required_cases":att["required_cases"]})
    } else {
        json!({"recorded":false})
    };
    report["evidence_status"] = evidence_status;
    report["release_record_pin"] = record_pin;
    report["verified_evidence"] = verified_evidence;
    report["review_scope_verified"] = json!(crate::release::release_verify::reviewed(
        &v["release_review"],
        &json!({"pr":r["pr"],"base":base,"head":head}),
        &report
    ));
    ctx.db.exec(
        "INSERT INTO sql_receipts(repo,seq,report) VALUES(?,?,?)",
        params![repo, seq, report.to_string()],
    )?;
    Ok(report)
}

pub(crate) async fn stage_probe(port: Option<u16>, head: &str, digest: &str) -> Value {
    let observed = async {
        let port = port?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .ok()?;
        let mut res = client
            .get(format!(
                "http://127.0.0.1:{port}/.well-known/philium/deployment"
            ))
            .send()
            .await
            .ok()?;
        if res.status() != reqwest::StatusCode::OK {
            return None;
        }
        let mut buf = vec![];
        while let Some(chunk) = res.chunk().await.ok()? {
            if buf.len() + chunk.len() > 32768 {
                return None;
            }
            buf.extend_from_slice(&chunk);
        }
        crate::release::release_document::strict_value(std::str::from_utf8(&buf).ok()?)
            .filter(Value::is_object)
    }
    .await
    .unwrap_or_else(|| {
        if port.is_some() {
            json!({})
        } else {
            Value::Null
        }
    });
    crate::release::release_stage::assess(head, digest, &observed, now())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Checks an agent proposes are refused unless they are well formed and about committed
    /// files or the database, and Philium's own store keeps exactly what was accepted.
    #[test]
    fn proposed_checks_are_validated_and_kept_in_philiums_own_store() {
        let ctx = crate::ctx::Ctx::test();
        let good = json!({"cases":[{"id":"app-private","document":"docs/app.json","pointer":"/public","expect":false}]});
        let bad = propose(&ctx, "r1", "scribe", &json!({"cases":[]})).unwrap_err();
        assert!(bad.contains("1 to 8 checks"), "{bad}");
        let mut live = good.clone();
        live["live_cases"] = json!([{"id":"health","path":"/health","pointer":"/status","expect":"ok"}]);
        assert!(propose(&ctx, "r1", "scribe", &live).unwrap_err().contains("file and database checks only"));

        let raw = good.to_string();
        keep(&ctx, "r1", &raw, "first").unwrap();
        keep(&ctx, "r1", &raw, "same again").unwrap();
        let dir = checks_dir(&ctx, "r1", KEPT).unwrap();
        assert!(dir.starts_with(&ctx.data_dir), "inside the private data folder");
        assert_eq!(std::fs::read_to_string(dir.join("philium/sql-contracts.json")).unwrap(), raw);
        assert_eq!(crate::workspace::git(&dir, &["rev-list", "--count", "HEAD"]).unwrap().trim(), "2");
        assert!(keep(&ctx, "r1", "{\"cases\":[]}", "bad").is_err());
        assert!(checks_dir(&ctx, "../elsewhere", KEPT).is_err());
        assert!(checks_dir(&ctx, "r1", "not-registered").is_err());
    }

    #[test]
    fn schema_with_explicit_indexes_is_observed() {
        let schema = "-- comment\nCREATE TABLE IF NOT EXISTS m (w text NOT NULL, g bigint NOT NULL, u text NOT NULL, at timestamptz, PRIMARY KEY (w, g));\nCREATE UNIQUE INDEX IF NOT EXISTS one_user ON m(w, u);\nCREATE INDEX IF NOT EXISTS by_user ON m(u);";
        let case = |seed: &str, query: &str, expect: Value| json!({"id":"x","seed":seed,"query":query,"expect":expect});
        let kept = observe(schema, &case("INSERT INTO m(w,g,u) VALUES('w1',100,'u1'); INSERT OR IGNORE INTO m(w,g,u) VALUES('w1',200,'u1')", "SELECT g FROM m WHERE u='u1'", json!([[100]])));
        assert!(kept.as_deref().is_some_and(|r| r.starts_with("pass:")), "{kept:?}");
        let wrong = observe(schema, &case("INSERT INTO m(w,g,u) VALUES('w1',100,'u1')", "SELECT count(*) FROM m", json!([[2]])));
        assert!(wrong.as_deref().is_some_and(|r| r.starts_with("mismatch:")), "{wrong:?}");
        // Still refused: anything that is not a table, index or view, and writes in the query.
        assert_eq!(observe("CREATE TABLE t(a); CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 1; END;", &case("SELECT 1", "SELECT 1", json!([[1]]))), None);
        assert_eq!(observe("CREATE TABLE t(a);", &case("SELECT 1", "DELETE FROM t", json!([]))), None);
        assert_eq!(observe("ATTACH DATABASE ':memory:' AS other;", &case("SELECT 1", "SELECT 1", json!([[1]]))), None);
    }
}
