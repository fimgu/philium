//! Supervisor: every long-running background job is registered here with a name, an owner
//! and the reason it runs, and can be listed and cancelled. Shutdown cancels everything.
//!
//! Async jobs are aborted at their next await point. Thread jobs get a [`Cancel`] and must
//! wait with [`Cancel::sleep`], which returns `false` once they should stop. A scan test fails
//! on a looping background task spawned any other way.
//!
//! rpc (`supervisor.*`): list {}, cancel {id}

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use crate::ctx::LockExt;

/// Stop signal for a thread job.
#[derive(Clone, Default)]
pub struct Cancel(Arc<(Mutex<bool>, Condvar)>);

impl Cancel {
    pub fn cancel(&self) {
        *self.0 .0.lk() = true;
        self.0 .1.notify_all();
    }
    pub fn is_cancelled(&self) -> bool {
        *self.0 .0.lk()
    }
    /// Wait `d`, waking early on cancel. `true` means keep going.
    pub fn sleep(&self, d: Duration) -> bool {
        let g = self.0 .0.lk();
        let (g, _) = self.0 .1.wait_timeout_while(g, d, |c| !*c).unwrap_or_else(|e| e.into_inner());
        !*g
    }
}

enum Stop {
    Task(tauri::async_runtime::JoinHandle<()>),
    Thread(Cancel),
}

struct Job {
    name: String,
    owner: String,
    reason: String,
    started: i64,
    stop: Option<Stop>,
}

fn jobs() -> &'static Mutex<HashMap<u64, Job>> {
    static J: OnceLock<Mutex<HashMap<u64, Job>>> = OnceLock::new();
    J.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_id() -> u64 {
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

fn register(name: &str, owner: &str, reason: &str) -> u64 {
    let id = next_id();
    jobs().lk().insert(id, Job { name: name.into(), owner: owner.into(), reason: reason.into(), started: crate::db::now(), stop: None });
    id
}

fn finished(id: u64) {
    jobs().lk().remove(&id);
}

/// Run `fut` on the async runtime as a registered job. It leaves the list when it ends.
pub fn spawn<F>(name: &str, owner: &str, reason: &str, fut: F) -> u64
where
    F: Future<Output = ()> + Send + 'static,
{
    let id = register(name, owner, reason);
    let h = tauri::async_runtime::spawn(async move {
        fut.await;
        finished(id);
    });
    if let Some(j) = jobs().lk().get_mut(&id) {
        j.stop = Some(Stop::Task(h));
    }
    id
}

/// Run `f` on its own OS thread as a registered job. `f` must wait with [`Cancel::sleep`].
pub fn spawn_thread<F>(name: &str, owner: &str, reason: &str, f: F) -> u64
where
    F: FnOnce(Cancel) + Send + 'static,
{
    let id = register(name, owner, reason);
    let cancel = Cancel::default();
    if let Some(j) = jobs().lk().get_mut(&id) {
        j.stop = Some(Stop::Thread(cancel.clone()));
    }
    let spawned = std::thread::Builder::new().name(format!("philium-{name}")).spawn(move || {
        f(cancel);
        finished(id);
    });
    if let Err(e) = spawned {
        eprintln!("philium: could not start {name}: {e}");
        finished(id);
    }
    id
}

/// Every running job, oldest first.
pub fn list() -> Vec<Value> {
    let mut out: Vec<(u64, Value)> = jobs()
        .lk()
        .iter()
        .map(|(id, j)| (*id, json!({"id": id, "name": j.name, "owner": j.owner, "reason": j.reason, "started": j.started})))
        .collect();
    out.sort_by_key(|(id, _)| *id);
    out.into_iter().map(|(_, v)| v).collect()
}

/// Stop job `id`. `false` when there is no such job.
pub fn cancel(id: u64) -> bool {
    let Some(j) = jobs().lk().remove(&id) else { return false };
    match j.stop {
        Some(Stop::Task(h)) => h.abort(),
        Some(Stop::Thread(c)) => c.cancel(),
        None => {}
    }
    true
}

/// Stop everything. Called when Philium exits.
pub fn shutdown() {
    let ids: Vec<u64> = jobs().lk().keys().copied().collect();
    for id in ids {
        cancel(id);
    }
}

pub async fn call(method: &str, args: Value) -> Result<Value, String> {
    match method {
        "list" => Ok(json!(list())),
        "cancel" => {
            let id = args["id"].as_u64().ok_or("id is required")?;
            if cancel(id) { Ok(Value::Null) } else { Err(crate::ctx::not_found("No such job")) }
        }
        _ => Err(format!("unknown supervisor method {method}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shutdown cancels every job, so these tests take turns.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn has(id: u64) -> bool {
        list().iter().any(|j| j["id"] == id)
    }

    #[test]
    fn jobs_register_list_and_cancel() {
        let _s = SERIAL.lk();
        let owner = format!("test-{}", next_id());
        let a = spawn("tick", &owner, "test loop", async {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let b = spawn_thread("sweep", &owner, "test thread", move |c| {
            while c.sleep(Duration::from_secs(60)) {}
            tx.send(()).unwrap();
        });
        assert!(has(a) && has(b));
        let row = list().into_iter().find(|j| j["id"] == a).unwrap();
        assert_eq!((row["name"].as_str(), row["owner"].as_str(), row["reason"].as_str()), (Some("tick"), Some(owner.as_str()), Some("test loop")));
        assert!(cancel(a));
        assert!(!has(a) && !cancel(a), "a cancelled job is gone and cannot be cancelled twice");
        assert!(cancel(b));
        rx.recv_timeout(Duration::from_secs(2)).expect("the thread job woke and stopped");
    }

    #[test]
    fn finished_jobs_leave_the_list() {
        let _s = SERIAL.lk();
        let (tx, rx) = std::sync::mpsc::channel();
        let id = spawn_thread("once", "test", "one shot", move |_| tx.send(()).unwrap());
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for _ in 0..100 {
            if !has(id) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("finished job still listed");
    }

    #[test]
    fn shutdown_cancels_everything() {
        let _s = SERIAL.lk();
        let (tx, rx) = std::sync::mpsc::channel();
        let id = spawn_thread("idle", "test-shutdown", "waits", move |c| {
            while c.sleep(Duration::from_secs(60)) {}
            tx.send(()).unwrap();
        });
        shutdown();
        assert!(!has(id));
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    /// A background loop (a spawn whose body loops) must be a supervisor job. Short-lived
    /// helpers (one request, one connection, one child process) are left alone; a loop that
    /// ends on its own says so with `// unsupervised: <why>` just above the spawn.
    #[test]
    fn background_loops_are_registered() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut bad = Vec::new();
        let mut stack = vec![root];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                if !name.ends_with(".rs") || name == "supervisor.rs" || name.ends_with("_tests.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                // Only the trailing test module is skipped; `#[cfg(test)]` also marks single items.
                let body = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                let lines: Vec<&str> = body.lines().collect();
                for (i, line) in lines.iter().enumerate() {
                    let at = ["async_runtime::spawn(", "tokio::spawn(", "thread::spawn(", ".spawn(move"].iter().filter_map(|s| line.find(s).map(|p| p + s.len())).min();
                    let Some(at) = at else { continue };
                    // The spawned body: from the opening paren to the one that closes it.
                    let rest = format!("{}\n{}", &line[at..], lines[i + 1..].join("\n"));
                    let mut depth = 1i32;
                    let end = rest.char_indices().find(|&(_, c)| {
                        depth += match c { '(' => 1, ')' => -1, _ => 0 };
                        depth == 0
                    });
                    let spawned = &rest[..end.map_or(rest.len(), |(e, _)| e)];
                    let loops = spawned.lines().any(|l| {
                        let t = l.trim_start();
                        t.starts_with("loop {") || t.starts_with("while ") || t.contains("|| loop {")
                    }) || line.contains("|| loop {");
                    let excused = lines[i.saturating_sub(3)..i].iter().any(|l| l.contains("// unsupervised:"));
                    if loops && !excused {
                        bad.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "background loops not registered with the supervisor: {bad:?}");
    }
}
