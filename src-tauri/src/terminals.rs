//! RPC: list, open {title?,cwd?,command?}, write {id,data:base64}, resize {id,cols,rows},
//! kill {id}, buffer {id}, rename {id,title}, remove {id} (exited only).
//! Events: terminals:data {id,data:base64,offset} (exclusive byte offset),
//! terminals:exit {id,code}, terminals:changed {id}. Scrollback is memory-only.
use crate::ctx::LockExt;
use crate::{
    ctx::{arg_str, Ctx},
    db,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, OnceLock, Weak},
    time::Duration,
};
const CAP: usize = 256 * 1024;
pub struct Opts {
    pub title: String,
    pub command: Option<Vec<String>>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub agent_id: Option<String>,
}
struct Output {
    ring: VecDeque<u8>,
    pending: Vec<u8>,
    total: u64,
    exit: Option<u32>,
    announced: bool,
}
struct Terminal {
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    process: Mutex<Option<TerminalProcess>>,
    pid: Option<u32>,
    output: Mutex<Output>,
    agent: Option<String>,
}
struct TerminalProcess {
    child: Box<dyn Child + Send + Sync>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}
struct Manager {
    ctx: Weak<Ctx>,
    entries: Mutex<HashMap<String, Arc<Terminal>>>,
    dirty: Mutex<bool>,
    cv: Condvar,
}
impl Manager {
    fn wake(&self) {
        *self.dirty.lk() = true;
        self.cv.notify_one();
    }
}
static MANAGERS: OnceLock<Mutex<HashMap<usize, Arc<Manager>>>> = OnceLock::new();
fn manager(ctx: &Arc<Ctx>) -> Arc<Manager> {
    let mut all = MANAGERS.get_or_init(Default::default).lk();
    all.retain(|_, m| m.ctx.strong_count() > 0);
    all.entry(Arc::as_ptr(ctx) as usize).or_insert_with(|| {
        let m = Arc::new(Manager {
            ctx: Arc::downgrade(ctx),
            entries: Mutex::new(HashMap::new()),
            dirty: Mutex::new(false),
            cv: Condvar::new(),
        });
        let weak = Arc::downgrade(&m);
        std::thread::spawn(move || loop {
            let Some(m) = weak.upgrade() else { break };
            {
                let mut dirty = m.dirty.lk();
                while !*dirty {
                    let (g, _) = m
                        .cv
                        .wait_timeout(dirty, Duration::from_secs(5))
                        .unwrap_or_else(|e| e.into_inner());
                    dirty = g;
                    if m.ctx.strong_count() == 0 {
                        return;
                    }
                }
                *dirty = false;
            }
            drop(m);
            std::thread::sleep(Duration::from_millis(16));
            let Some(m) = weak.upgrade() else { break };
            let Some(ctx) = m.ctx.upgrade() else { break };
            *m.dirty.lk() = false;
            let snapshot: Vec<(String, Arc<Terminal>)> = m
                .entries
                .lk()
                .iter()
                .map(|(id, t)| (id.clone(), t.clone()))
                .collect();
            for (id, t) in snapshot {
                let (chunk, offset, exited) = {
                    let mut out = t.output.lk();
                    let chunk = if out.pending.is_empty() {
                        None
                    } else {
                        Some(std::mem::take(&mut out.pending))
                    };
                    let offset = out.total;
                    let exited = match out.exit {
                        Some(code) if !out.announced => {
                            out.announced = true;
                            Some(code)
                        }
                        _ => None,
                    };
                    (chunk, offset, exited)
                };
                if let Some(bytes) = chunk {
                    ctx.emit("terminals:data", json!({"id":id,"data":B64.encode(bytes),"offset":offset}));
                }
                if let Some(code) = exited {
                    ctx.emit("terminals:exit", json!({"id":id,"code":code}));
                    ctx.notify("terminals");
                }
            }
        });
        m
    }).clone()
}
pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    ctx.db.exec(
        "UPDATE terminals SET state='exited', ended_at=?1 WHERE state='running'",
        [db::now()],
    )?;
    // Terminals of agents that no longer exist can never be opened from anywhere: drop them.
    ctx.db.exec("DELETE FROM terminals WHERE agent_id IS NOT NULL AND agent_id NOT IN (SELECT id FROM agents)", [])?;
    manager(ctx);
    Ok(())
}
/// Called when an agent is removed: its shells are already stopped, so forget them.
pub fn forget_agent(ctx: &Arc<Ctx>, agent_id: &str) {
    kill_agent(ctx, agent_id);
    let ids: Vec<String> = ctx.db.query("SELECT id FROM terminals WHERE agent_id=?1 AND state='exited'", [agent_id]).unwrap_or_default()
        .iter().filter_map(|r| r["id"].as_str().map(str::to_owned)).collect();
    if ids.is_empty() { return; }
    let _ = ctx.db.exec("DELETE FROM terminals WHERE agent_id=?1 AND state='exited'", [agent_id]);
    let m = manager(ctx);
    let mut entries = m.entries.lk();
    for id in &ids { entries.remove(id); }
    drop(entries);
    ctx.emit("terminals:changed", json!({"agent_id":agent_id}));
}
pub fn open(ctx: &Arc<Ctx>, o: Opts) -> Result<String, String> {
    open_in_repo(ctx, o, None)
}
fn open_in_repo(ctx: &Arc<Ctx>, o: Opts, repo_id: Option<&str>) -> Result<String, String> {
    let command = o.command.unwrap_or_else(|| {
        vec![
            std::env::var("SHELL").unwrap_or_else(|_| {
                if cfg!(windows) {
                    "cmd.exe".into()
                } else {
                    "/bin/sh".into()
                }
            }),
            if cfg!(windows) {
                "/Q".into()
            } else {
                "-l".into()
            },
        ]
    });
    let program = command
        .first()
        .filter(|s| !s.is_empty())
        .ok_or("command must not be empty")?;
    let pair = portable_pty::native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| e.to_string())?;
    let mut cmd = CommandBuilder::new(program);
    cmd.args(&command[1..]);
    cmd.cwd(&o.cwd);
    cmd.env_clear();
    // A terminal the person opens is their own login shell: it gets the account home back so
    // their profile, toolchain and cluster settings load. Agent shells keep the private home.
    let own_home = if o.agent_id.is_none() { crate::pilot::real_home() } else { None };
    for (k, v) in std::env::vars().chain(o.env) {
        if crate::hal::is_credential_var(&k) || (own_home.is_some() && crate::pilot::PRIVATE_ENV.contains(&k.as_str())) {
            continue;
        }
        cmd.env(k, v);
    }
    if let Some(home) = &own_home {
        cmd.env("HOME", home);
    }
    cmd.env("TERM", "xterm-256color");
    let reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
    let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
    let mut child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
    drop(pair.slave);
    let id = db::new_id();
    if let Err(e) = ctx.db.exec("INSERT INTO terminals(id,agent_id,title,command,cwd,pid,created_at,repo_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)", rusqlite::params![id,o.agent_id,o.title,serde_json::to_string(&command).unwrap(),o.cwd.to_string_lossy(),child.process_id(),db::now(),repo_id]) { let _ = child.kill(); let _ = child.wait(); return Err(e); }
    let pid = child.process_id();
    if o.agent_id.is_some() {
        crate::util::lower_priority(pid, crate::util::agent_nice(ctx));
    }
    let killer = child.clone_killer();
    // Personal shells are owned by the user, not orphaned agent resources.
    let resource = pid.filter(|_| o.agent_id.is_some()).map(|pid| {
        crate::reaper::register(
            ctx,
            o.agent_id.as_deref(),
            "terminal",
            &pid.to_string(),
            json!({"pid":pid,"pgid":pid,"terminal_id":id}),
        )
    });
    let t = Arc::new(Terminal {
        master: Mutex::new(Some(pair.master)),
        writer: Mutex::new(Some(writer)),
        process: Mutex::new(Some(TerminalProcess { child, killer })),
        pid,
        output: Mutex::new(Output {
            ring: VecDeque::new(),
            pending: Vec::new(),
            total: 0,
            exit: None,
            announced: false,
        }),
        agent: o.agent_id,
    });
    let mgr = manager(ctx);
    mgr.entries
        .lock()
        .unwrap()
        .insert(id.clone(), t.clone());
    let weak_mgr = Arc::downgrade(&mgr);
    let weak = Arc::downgrade(ctx);
    let tid = id.clone();
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0; 8192];
        loop {
            match reader.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    {
                        let mut out = t.output.lk();
                        out.ring.extend(&buf[..n]);
                        out.total += n as u64;
                        if out.ring.len() > CAP {
                            let excess = out.ring.len() - CAP;
                            out.ring.drain(..excess);
                        }
                        // Bound unread event data as well as retained scrollback.
                        out.pending.extend_from_slice(&buf[..n]);
                        if out.pending.len() > CAP {
                            let excess = out.pending.len() - CAP;
                            out.pending.drain(..excess);
                        }
                    }
                    if let Some(m) = weak_mgr.upgrade() {
                        m.wake();
                    }
                }
            }
        }
        drop(reader);
        let code = loop {
            let status = t.process.lk().as_mut().expect("terminal owns its child until exit").child.try_wait();
            match status {
                Ok(Some(status)) => break status.exit_code(),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break 1,
                Ok(None) => {}
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        // The terminal entry keeps its output for inspection after exit. Release
        // the operating-system handles before publishing that it has finished.
        drop(t.writer.lk().take());
        drop(t.master.lk().take());
        drop(t.process.lk().take());
        if let Some(ctx) = weak.upgrade() {
            if let Some(resource) = resource {
                crate::reaper::release(&ctx, &resource);
            }
            let _ = ctx.db.exec(
                "UPDATE terminals SET state='exited',exit_code=?2,ended_at=?3 WHERE id=?1",
                rusqlite::params![tid, code, db::now()],
            );
        }
        t.output.lk().exit = Some(code);
        if let Some(m) = weak_mgr.upgrade() {
            m.wake();
        }
    });
    ctx.emit("terminals:changed", json!({"id":id}));
    ctx.notify("terminals");
    Ok(id)
}
fn get(ctx: &Arc<Ctx>, id: &str) -> Result<Arc<Terminal>, String> {
    manager(ctx)
        .entries
        .lock()
        .unwrap()
        .get(id)
        .cloned()
        .ok_or_else(|| "terminal is no longer attached".into())
}
pub fn write(ctx: &Arc<Ctx>, id: &str, data: &[u8]) -> Result<(), String> {
    let t = get(ctx, id)?;
    let mut writer = t.writer.lk();
    let w = writer.as_mut().ok_or("terminal exited")?;
    w.write_all(data)
        .and_then(|_| w.flush())
        .map_err(|e| e.to_string())
}
pub fn kill(ctx: &Arc<Ctx>, id: &str) -> Result<(), String> {
    let t = get(ctx, id)?;
    let mut process = t.process.lk();
    let Some(process) = process.as_mut() else {
        return Ok(());
    };
    #[cfg(unix)]
    if let Some(pid) = t.pid {
        // The PTY child is a session leader. Signal only its owned process group,
        // before the child is reaped, so PID reuse cannot target an unrelated group.
        if process.child.try_wait().map_err(|e| e.to_string())?.is_none() {
            let rc = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
            if rc == 0 {
                return Ok(());
            }
        } else {
            return Ok(());
        }
    }
    process.killer.kill().map_err(|e| e.to_string())
}
pub fn kill_agent(ctx: &Arc<Ctx>, agent_id: &str) {
    let ids: Vec<_> = manager(ctx)
        .entries
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, t)| t.agent.as_deref() == Some(agent_id))
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        let _ = kill(ctx, &id);
    }
}
fn bytes(ctx: &Arc<Ctx>, id: &str) -> Option<Vec<u8>> {
    Some(
        get(ctx, id)
            .ok()?
            .output
            .lock()
            .unwrap()
            .ring
            .iter()
            .copied()
            .collect(),
    )
}
/// Total bytes ever produced (the exclusive end offset of the stream).
pub fn total(ctx: &Arc<Ctx>, id: &str) -> Option<u64> {
    Some(get(ctx, id).ok()?.output.lk().total)
}
/// Retained bytes from stream offset `from` onwards (clamped to scrollback).
pub fn since(ctx: &Arc<Ctx>, id: &str, from: u64) -> Option<Vec<u8>> {
    let t = get(ctx, id).ok()?;
    let out = t.output.lk();
    let start = out.total - out.ring.len() as u64;
    let skip = from.saturating_sub(start).min(out.ring.len() as u64) as usize;
    Some(out.ring.iter().skip(skip).copied().collect())
}
/// Still attached and its process has not exited.
pub fn alive(ctx: &Arc<Ctx>, id: &str) -> bool {
    get(ctx, id).is_ok_and(|t| t.output.lk().exit.is_none())
}
fn ansi_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-?]*[ -/]*[@-~]|\x1b[@-_]").unwrap()
    })
}
/// Strip terminal escape sequences and carriage returns.
pub fn clean(text: &str) -> String {
    ansi_regex().replace_all(text, "").replace("\r\n", "\n").replace('\r', "")
}
pub fn snapshot(ctx: &Arc<Ctx>, id: &str, max_bytes: usize) -> Option<String> {
    let data = bytes(ctx, id)?;
    let text = String::from_utf8_lossy(&data);
    // Remove OSC strings, CSI sequences, and remaining two-byte escapes.
    let clean = ansi_regex().replace_all(&text, "");
    let mut start = clean.len().saturating_sub(max_bytes);
    while !clean.is_char_boundary(start) {
        start += 1;
    }
    Some(clean[start..].to_string())
}
pub fn shutdown(ctx: &Arc<Ctx>) {
    let ids: Vec<_> = manager(ctx)
        .entries
        .lock()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    for id in ids {
        let _ = kill(ctx, &id);
    }
}
pub async fn call(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    if method == "list" {
        return Ok(json!(ctx.db.query("SELECT t.*,a.name AS agent_name,COALESCE(a.repo_id,t.repo_id) AS workspace_id FROM terminals t LEFT JOIN agents a ON a.id=t.agent_id ORDER BY t.created_at", [])?));
    }
    if method == "open" {
        let command = match args.get("command").filter(|v| !v.is_null()) {
            Some(v) => {
                Some(serde_json::from_value::<Vec<String>>(v.clone()).map_err(|e| e.to_string())?)
            }
            None => None,
        };
        let repo_id = args["repo_id"].as_str();
        let cwd = if let Some(id) = repo_id {
            let r = crate::workspace::repo(ctx,id).ok_or("Unknown checkout for terminal")?;
            crate::workspace::repo_dir(&r)?
        } else { args["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| ctx.root.clone()) };
        return Ok(json!(open_in_repo(
            ctx,
            Opts {
                title: args["title"].as_str().unwrap_or("Terminal").into(),
                command,
                cwd,
                env: vec![],
                agent_id: None
            }, repo_id
        )?));
    }
    if method == "clear_exited" {
        // Only finished shells; anything still running is left alone.
        let ids: Vec<String> = ctx.db.query("SELECT id FROM terminals WHERE state='exited'", [])?
            .iter().filter_map(|r| r["id"].as_str().map(str::to_owned)).collect();
        ctx.db.exec("DELETE FROM terminals WHERE state='exited'", [])?;
        let m = manager(ctx);
        let mut entries = m.entries.lk();
        for id in &ids { entries.remove(id); }
        drop(entries);
        ctx.emit("terminals:changed", json!({"cleared":ids.len()}));
        return Ok(json!({"cleared":ids.len()}));
    }
    let id = arg_str(&args, "id")?;
    match method {
        "write" => {
            write(
                ctx,
                &id,
                &B64.decode(arg_str(&args, "data")?)
                    .map_err(|e| e.to_string())?,
            )?;
        }
        "kill" => kill(ctx, &id)?,
        "buffer" => {
            let (data, offset) = match get(ctx, &id) {
                Ok(t) => {
                    let out = t.output.lk();
                    (out.ring.iter().copied().collect::<Vec<u8>>(), out.total)
                }
                Err(_) => (vec![], 0),
            };
            return Ok(json!({"id":id,"data":B64.encode(data),"offset":offset}));
        }
        "resize" => {
            let cols = args["cols"]
                .as_u64()
                .filter(|n| *n > 0 && *n <= 1000)
                .ok_or("cols must be 1..1000")?;
            let rows = args["rows"]
                .as_u64()
                .filter(|n| *n > 0 && *n <= 1000)
                .ok_or("rows must be 1..1000")?;
            if let Some(master) = get(ctx, &id)?.master.lk().as_ref() {
                master.resize(PtySize {
                    cols: cols as u16,
                    rows: rows as u16,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| e.to_string())?;
            }
        }
        "rename" => {
            let title = arg_str(&args, "title")?;
            if title.trim().is_empty() {
                return Err("title must not be empty".into());
            }
            ctx.db.exec(
                "UPDATE terminals SET title=?2 WHERE id=?1",
                rusqlite::params![id, title],
            )?;
            ctx.emit("terminals:changed", json!({"id":id}));
            ctx.notify("terminals");
        }
        "remove" => {
            if ctx.db.exec(
                "DELETE FROM terminals WHERE id=?1 AND state='exited'",
                [&id],
            )? == 0
            {
                return Err("only exited terminals can be removed".into());
            }
            manager(ctx).entries.lk().remove(&id);
            ctx.emit("terminals:changed", json!({"id":id}));
        }
        _ => return Err(format!("unknown terminals.{method}")),
    }
    Ok(Value::Null)
}
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    fn wait(ctx: &Arc<Ctx>, id: &str) {
        for _ in 0..500 {
            if get(ctx, id).unwrap().output.lk().exit.is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        shutdown(ctx);
        panic!("PTY did not exit");
    }
    fn options(command: &str, agent: Option<&str>) -> Opts {
        Opts {
            title: "test".into(),
            command: Some(vec!["/bin/sh".into(), "-c".into(), command.into()]),
            cwd: std::env::temp_dir(),
            env: vec![],
            agent_id: agent.map(str::to_owned),
        }
    }
    #[tokio::test]
    async fn interactive_lifecycle_and_peer_isolation() {
        let ctx = Ctx::test();
        init(&ctx).unwrap();
        let id = open(
            &ctx,
            options(
                "read answer; printf 'received:%s' \"$answer\"",
                Some("lion"),
            ),
        )
        .unwrap();
        let peer = open(
            &ctx,
            options("read answer; printf 'peer:%s' \"$answer\"", Some("otter")),
        )
        .unwrap();
        call(&ctx, "resize", json!({"id":id,"cols":100,"rows":40}))
            .await
            .unwrap();
        call(&ctx, "rename", json!({"id":id,"title":"Renamed"}))
            .await
            .unwrap();
        assert!(call(&ctx, "remove", json!({"id":id})).await.is_err());
        write(&ctx, &id, b"hello\n").unwrap();
        wait(&ctx, &id);
        assert!(snapshot(&ctx, &id, CAP).unwrap().contains("received:hello"));
        let b = call(&ctx, "buffer", json!({"id":id})).await.unwrap();
        assert!(B64.decode(b["data"].as_str().unwrap()).unwrap().len() > 5);
        assert!(b["offset"].as_u64().unwrap() > 5);
        let active = open(&ctx, options("sleep 60", Some("lion"))).unwrap();
        kill_agent(&ctx, "lion");
        wait(&ctx, &active);
        assert!(get(&ctx, &peer)
            .unwrap()
            .output
            .lock()
            .unwrap()
            .exit
            .is_none());
        write(&ctx, &peer, b"alive\n").unwrap();
        wait(&ctx, &peer);
        assert!(snapshot(&ctx, &peer, CAP).unwrap().contains("peer:alive"));
        call(&ctx, "remove", json!({"id":id})).await.unwrap();
        assert!(snapshot(&ctx, &id, CAP).is_none());
    }
    #[test]
    fn scrubs_credentials_and_bounds_output() {
        let ctx = Ctx::test();
        init(&ctx).unwrap();
        let mut o = options(
            "printf '%s/%s' \"${OPENAI_API_KEY-unset}\" \"$PHILIUM_TEST_VISIBLE\"",
            None,
        );
        o.env = vec![
            ("OPENAI_API_KEY".into(), "must-not-inherit".into()),
            ("PHILIUM_TEST_VISIBLE".into(), "visible".into()),
        ];
        let id = open(&ctx, o).unwrap();
        wait(&ctx, &id);
        assert_eq!(snapshot(&ctx, &id, CAP).unwrap(), "unset/visible");
        let id = open(
            &ctx,
            options("head -c 300000 /dev/zero | tr '\\000' x", None),
        )
        .unwrap();
        wait(&ctx, &id);
        let t = get(&ctx, &id).unwrap();
        let out = t.output.lk();
        assert_eq!(out.ring.len(), CAP);
        assert!(out.pending.len() <= CAP);
        assert_eq!(out.total, 300000);
    }
    #[test]
    fn shutdown_kills_active_shell() {
        let ctx = Ctx::test();
        init(&ctx).unwrap();
        let id = open(&ctx, options("sleep 60", Some("lion"))).unwrap();
        shutdown(&ctx);
        wait(&ctx, &id);
        assert!(get(&ctx, &id)
            .unwrap()
            .output
            .lock()
            .unwrap()
            .exit
            .is_some());
    }
    #[test]
    fn pty_output_and_exit() {
        let ctx = Ctx::test();
        init(&ctx).unwrap();
        let id = open(
            &ctx,
            Opts {
                title: "test".into(),
                command: Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf '\\033[31mhello\\033[0m'; exit 7".into(),
                ]),
                cwd: std::env::temp_dir(),
                env: vec![],
                agent_id: None,
            },
        )
        .unwrap();
        for _ in 0..200 {
            if get(&ctx, &id)
                .unwrap()
                .output
                .lock()
                .unwrap()
                .exit
                .is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(snapshot(&ctx, &id, 100).unwrap(), "hello");
        assert_eq!(snapshot(&ctx, &id, 3).unwrap(), "llo");
        assert_eq!(
            ctx.db
                .query("SELECT exit_code FROM terminals WHERE id=?1", [id])
                .unwrap()[0]["exit_code"],
            7
        );
    }

    #[test]
    fn exited_terminals_keep_output_without_retaining_handles() {
        let ctx = Ctx::test();
        init(&ctx).unwrap();
        for _ in 0..100 {
            let id = open(&ctx, options("printf finished", None)).unwrap();
            wait(&ctx, &id);
            let terminal = get(&ctx, &id).unwrap();
            assert!(terminal.master.lk().is_none());
            assert!(terminal.writer.lk().is_none());
            assert!(terminal.process.lk().is_none());
            assert_eq!(snapshot(&ctx, &id, CAP).as_deref(), Some("finished"));
        }
    }

    fn count(ctx: &Arc<Ctx>, sql: &str) -> i64 {
        ctx.db.query(sql, []).unwrap()[0]["n"].as_i64().unwrap()
    }

    #[tokio::test]
    async fn clear_exited_keeps_running_shells() {
        let ctx = Ctx::test();
        init(&ctx).unwrap();
        let done = open(&ctx, options("exit 0", None)).unwrap();
        wait(&ctx, &done);
        let live = open(&ctx, options("sleep 30", None)).unwrap();
        let r = call(&ctx, "clear_exited", json!({})).await.unwrap();
        assert_eq!(r["cleared"], 1);
        assert!(get(&ctx, &done).is_err());
        assert!(get(&ctx, &live).is_ok());
        assert_eq!(count(&ctx, "SELECT COUNT(*) n FROM terminals"), 1);
        shutdown(&ctx);
    }

    #[test]
    fn removed_agents_lose_their_terminals() {
        let ctx = Ctx::test();
        for id in ["gone", "kept"] {
            ctx.db.exec("INSERT INTO agents(id,name,model_ref,created_at,last_active_at) VALUES(?1,?1,'test',0,0)", [id]).unwrap();
        }
        init(&ctx).unwrap();
        let a = open(&ctx, options("exit 0", Some("gone"))).unwrap();
        let b = open(&ctx, options("exit 0", Some("kept"))).unwrap();
        wait(&ctx, &a);
        wait(&ctx, &b);
        forget_agent(&ctx, "gone");
        assert!(get(&ctx, &a).is_err());
        assert!(get(&ctx, &b).is_ok());
        // A restart also drops rows whose agent row has disappeared.
        ctx.db.exec("DELETE FROM agents WHERE id='kept'", []).unwrap();
        init(&ctx).unwrap();
        assert_eq!(count(&ctx, "SELECT COUNT(*) n FROM terminals"), 0);
    }
}
