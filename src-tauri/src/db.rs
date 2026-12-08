//! SQLite store (`store.db` in the app data dir). One writer behind a mutex and a
//! small pool of read-only connections: every query here is tiny, and WAL keeps
//! readers cheap. The schema lives in `schema.rs`.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value};

pub struct Db {
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    next_reader: AtomicUsize,
    /// Tells databases open in one process apart, for caches of what was read from them.
    pub id: usize,
}

pub const READ_POOL_SIZE: usize = 3;

fn next_id() -> usize {
    static N: AtomicUsize = AtomicUsize::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}


pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn new_id() -> String {
    use rand::Rng;
    let n: u128 = rand::thread_rng().gen();
    format!("{:x}", n)[..16].to_string()
}

fn apply_tuning_pragmas(c: &Connection) -> Result<(), String> {
    c.execute_batch("PRAGMA cache_size=-16000; PRAGMA temp_store=MEMORY;")
        .map_err(|e| e.to_string())?;
    let _ = c.execute_batch("PRAGMA mmap_size=268435456;");
    Ok(())
}

impl Db {
    pub fn open(path: &Path) -> Result<Db, String> {
        let c = Connection::open(path).map_err(|e| e.to_string())?;
        // Other processes (previews, sqlite3 CLI, a second instance) may hold
        // the write lock briefly: wait instead of failing with SQLITE_BUSY.
        c.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
        c.execute_batch("PRAGMA synchronous=NORMAL;").map_err(|e| e.to_string())?;
        apply_tuning_pragmas(&c)?;
        crate::schema::apply(&c)?;
        let mut readers = Vec::with_capacity(READ_POOL_SIZE);
        let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        for _ in 0..READ_POOL_SIZE {
            if let Ok(r) = Connection::open_with_flags(path, ro_flags) {
                let _ = r.busy_timeout(std::time::Duration::from_secs(5));
                let _ = r.execute_batch("PRAGMA foreign_keys=ON;");
                let _ = apply_tuning_pragmas(&r);
                readers.push(Mutex::new(r));
            }
        }
        Ok(Db {
            writer: Mutex::new(c),
            readers,
            next_reader: AtomicUsize::new(0),
            id: next_id(),
        })
    }

    pub fn memory() -> Db {
        let c = Connection::open_in_memory().unwrap();
        let _ = apply_tuning_pragmas(&c);
        crate::schema::apply(&c).unwrap();
        Db {
            writer: Mutex::new(c),
            readers: Vec::new(),
            next_reader: AtomicUsize::new(0),
            id: next_id(),
        }
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        f(&self.writer.lock().unwrap_or_else(|e| e.into_inner())).map_err(|e| e.to_string())
    }

    /// A long read on a read-only connection, so it never holds up anyone who writes.
    /// Falls back to the writer only where there is no reader (in-memory test databases).
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        self.with_reader(f)
    }

    fn with_reader<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        let len = self.readers.len();
        if len == 0 {
            return self.with(f);
        }
        let start = self.next_reader.fetch_add(1, Ordering::Relaxed);
        for offset in 0..len {
            if let Ok(guard) = self.readers[(start + offset) % len].try_lock() {
                return f(&guard).map_err(|e| e.to_string());
            }
        }
        let guard = self.readers[start % len].lock().unwrap_or_else(|e| e.into_inner());
        f(&guard).map_err(|e| e.to_string())
    }

    pub fn exec(&self, sql: &str, params: impl rusqlite::Params) -> Result<usize, String> {
        self.with(|c| {
            let mut st = c.prepare_cached(sql)?;
            st.execute(params)
        })
    }

    /// Rows as JSON objects keyed by column name.
    pub fn query(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Value>, String> {
        let use_reader = !self.readers.is_empty() && {
            let s = sql.trim_start().as_bytes();
            (s.len() >= 6 && s[..6].eq_ignore_ascii_case(b"SELECT") && !sql.contains("RETURNING"))
                || (s.len() >= 4 && s[..4].eq_ignore_ascii_case(b"WITH") && !sql.contains("INSERT") && !sql.contains("UPDATE") && !sql.contains("DELETE"))
        };
        let run = |c: &Connection| -> rusqlite::Result<Vec<Value>> {
            let mut st = c.prepare_cached(sql)?;
            let names: Vec<String> = st.column_names().into_iter().map(str::to_string).collect();
            let rows = st.query_map(params, |r| {
                let mut m = Map::new();
                for (i, n) in names.iter().enumerate() {
                    use rusqlite::types::ValueRef::*;
                    let v = match r.get_ref(i)? {
                        Null => Value::Null,
                        Integer(x) => Value::from(x),
                        Real(x) => Value::from(x),
                        Text(t) => Value::from(String::from_utf8_lossy(t).to_string()),
                        Blob(_) => Value::Null,
                    };
                    m.insert(n.clone(), v);
                }
                Ok(Value::Object(m))
            })?;
            rows.collect()
        };
        if use_reader {
            self.with_reader(run)
        } else {
            self.with(run)
        }
    }

    pub fn kv_get(&self, k: &str) -> Option<String> {
        self.with_reader(|c| {
            let mut st = c.prepare_cached("SELECT v FROM kv WHERE k=?1")?;
            st.query_row([k], |r| r.get(0))
        })
        .ok()
    }

    pub fn kv_set(&self, k: &str, v: &str) -> Result<(), String> {
        self.exec("INSERT INTO kv(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", [k, v])
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schema_and_query() {
        let db = Db::memory();
        db.kv_set("a", "1").unwrap();
        assert_eq!(db.kv_get("a").as_deref(), Some("1"));
        db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('r','n','/p',1)", []).unwrap();
        let rows = db.query("SELECT * FROM repos", []).unwrap();
        assert_eq!(rows[0]["name"], "n");
        assert_eq!(db.kv_get("missing"), None);
    }

    #[test]
    fn reopen_is_idempotent_and_concurrent_writers_wait() {
        let dir = std::env::temp_dir().join(format!("philium-db-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let a = std::sync::Arc::new(Db::open(&path).unwrap());
        let b = std::sync::Arc::new(Db::open(&path).unwrap()); // schema runs twice: fine
        let mut hs = vec![];
        for (i, db) in [a.clone(), b.clone(), a.clone(), b.clone()].into_iter().enumerate() {
            hs.push(std::thread::spawn(move || {
                for j in 0..50 {
                    db.with(|c| {
                        c.execute_batch("BEGIN IMMEDIATE")?;
                        c.execute("INSERT INTO kv(k,v) VALUES(?1,'x')", [format!("{i}.{j}")])?;
                        c.execute_batch("COMMIT")
                    })
                    .unwrap();
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        let n = a.query("SELECT COUNT(*) AS n FROM kv", []).unwrap()[0]["n"].as_i64();
        assert_eq!(n, Some(200));
        drop((a, b));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn poisoned_connection_lock_still_serves() {
        let db = std::sync::Arc::new(Db::memory());
        let d2 = db.clone();
        let _ = std::thread::spawn(move || {
            let _ = d2.with(|_| -> rusqlite::Result<()> { panic!("boom") });
        })
        .join();
        db.kv_set("a", "1").unwrap();
        assert_eq!(db.kv_get("a").as_deref(), Some("1"));
    }

    #[test]
    fn read_pool_concurrency_and_secondary_indexes() {
        let dir = std::env::temp_dir().join(format!("philium-db-pool-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pool.db");
        let db = std::sync::Arc::new(Db::open(&path).unwrap());
        assert_eq!(db.readers.len(), READ_POOL_SIZE);
        db.kv_set("k1", "v1").unwrap();
        assert_eq!(db.kv_get("k1").as_deref(), Some("v1"));

        // While the writer lock is held, read-only queries and kv_get proceed without blocking on writer.
        let db_reader = db.clone();
        db.with(|_| {
            let val = std::thread::spawn(move || {
                assert_eq!(db_reader.kv_get("k1").as_deref(), Some("v1"));
                let rows = db_reader.query("SELECT v FROM kv WHERE k=?1", ["k1"]).unwrap();
                rows[0]["v"].as_str().unwrap().to_string()
            })
            .join()
            .unwrap();
            assert_eq!(val, "v1");
            Ok(())
        })
        .unwrap();

        let idx_rows = db
            .query("SELECT name FROM sqlite_master WHERE type='index'", [])
            .unwrap();
        let names: Vec<&str> = idx_rows.iter().filter_map(|r| r["name"].as_str()).collect();
        for expected in [
            "worktrees_agent_state",
            "worktrees_repo_state",
            "resources_agent_state",
            "resources_kind_handle_state",
            "terminals_agent_state",
            "agents_parent",
            "agents_repo_state",
            "agent_queue_agent",
            "events_kind_id",
            "events_ts",
        ] {
            assert!(names.contains(&expected), "missing index {expected}");
        }
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }
}
