//! The whole database schema, versioned. Every table lives here and nowhere else: modules
//! read and write their tables but never create or alter them.
//!
//! `PRAGMA user_version` records how many steps of [`STEPS`] a file has run. A new step is
//! appended (never edited) and runs once on every database older than it.
//!
//! The store starts fresh in [`FILE`]. Nothing is read from the old `philium.db`: on first
//! launch it is renamed with a dated suffix and left alone (see [`retire_old`]).

use std::path::{Path, PathBuf};

use rusqlite::Connection;

/// The database file in the app data dir.
pub const FILE: &str = "store.db";
/// The database file Philium used before the store was rebuilt (issue #5).
pub const OLD_FILE: &str = "philium.db";

/// Schema steps in order. Index + 1 is the `user_version` after the step runs.
const STEPS: &[&str] = &[V1, V2, V3];

/// Version this build expects.
pub fn version() -> i64 {
    STEPS.len() as i64
}

const V1: &str = r#"
CREATE TABLE IF NOT EXISTS access_grants (
  id TEXT PRIMARY KEY,
  agent_id TEXT,
  source_repo_id TEXT,
  target_kind TEXT NOT NULL,
  target_repo_id TEXT,
  target_path TEXT NOT NULL,
  label TEXT NOT NULL,
  scopes TEXT NOT NULL,
  lifetime TEXT NOT NULL,
  uses_remaining INTEGER,
  strict_allowed INTEGER NOT NULL DEFAULT 0,
  created_by TEXT NOT NULL DEFAULT 'user',
  created_at INTEGER NOT NULL,
  revoked_at INTEGER
);
CREATE TABLE IF NOT EXISTS access_requests (
  id TEXT PRIMARY KEY,
  agent_id TEXT NOT NULL,
  agent_name TEXT NOT NULL,
  agent_repo_id TEXT,
  strict INTEGER NOT NULL DEFAULT 0,
  provider TEXT NOT NULL DEFAULT '',
  target_kind TEXT NOT NULL,
  target_hint TEXT NOT NULL,
  resolved_repo_id TEXT,
  resolved_repo_name TEXT,
  resolved_path TEXT,
  requested_scopes TEXT NOT NULL,
  reason TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending',
  grant_id TEXT,
  decision_note TEXT,
  created_at INTEGER NOT NULL,
  resolved_at INTEGER
);
CREATE TABLE IF NOT EXISTS agent_mail_delivery (
  message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  repo_id TEXT NOT NULL, model_ref TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS agent_queue (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  text TEXT NOT NULL, images TEXT NOT NULL DEFAULT '[]', created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS agents (
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, role TEXT NOT NULL DEFAULT 'worker',
  model_ref TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'idle',
  parent_id TEXT REFERENCES agents(id) ON DELETE SET NULL,
  repo_id TEXT REFERENCES repos(id) ON DELETE SET NULL,
  strict INTEGER NOT NULL DEFAULT 0,
  hal_session_id TEXT, token_hash TEXT, port_base INTEGER,
  created_at INTEGER NOT NULL, last_active_at INTEGER NOT NULL, base_ref TEXT, route_reason TEXT);
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, kind TEXT NOT NULL,
  agent_id TEXT, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS mail_reads(message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,agent TEXT NOT NULL,read_at INTEGER NOT NULL,PRIMARY KEY(message_id,agent));
CREATE TABLE IF NOT EXISTS messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT, from_agent TEXT NOT NULL, to_target TEXT NOT NULL,
  body TEXT NOT NULL, guard_findings TEXT, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS models (
  provider_id TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  model_id TEXT NOT NULL, display TEXT, context_window INTEGER,
  price_in REAL, price_out REAL, enabled INTEGER NOT NULL DEFAULT 1,
  discovered_at INTEGER NOT NULL, price_cache_read REAL, price_source TEXT, priced_at INTEGER, PRIMARY KEY (provider_id, model_id));
CREATE TABLE IF NOT EXISTS pr_items(id TEXT PRIMARY KEY, review TEXT NOT NULL REFERENCES pr_reviews(id) ON DELETE CASCADE,
  key TEXT NOT NULL, kind TEXT NOT NULL, title TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', url TEXT NOT NULL DEFAULT '',
  author TEXT NOT NULL DEFAULT '', human INTEGER NOT NULL DEFAULT 1, required INTEGER NOT NULL DEFAULT 1,
  path TEXT, line INTEGER, status TEXT NOT NULL DEFAULT 'open', severity INTEGER, origin TEXT, evidence TEXT,
  agent TEXT, verify TEXT NOT NULL DEFAULT 'none', verifier TEXT, verify_evidence TEXT,
  prev_status TEXT, prev_evidence TEXT, updated INTEGER NOT NULL, basis TEXT, UNIQUE(review,key));
CREATE TABLE IF NOT EXISTS pr_notes(id TEXT PRIMARY KEY, repo TEXT NOT NULL, pr INTEGER NOT NULL, text TEXT NOT NULL,
  must INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS pr_review_agents(review TEXT NOT NULL REFERENCES pr_reviews(id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY(review,agent_id));
CREATE TABLE IF NOT EXISTS pr_reviews(id TEXT PRIMARY KEY, repo TEXT NOT NULL, origin TEXT NOT NULL, pr INTEGER NOT NULL,
  base TEXT NOT NULL, head TEXT NOT NULL, state TEXT NOT NULL, verdict TEXT NOT NULL DEFAULT 'pending',
  lead TEXT, own INTEGER NOT NULL DEFAULT 0, title TEXT NOT NULL DEFAULT '', url TEXT NOT NULL DEFAULT '',
  auto INTEGER NOT NULL DEFAULT 0, started INTEGER NOT NULL, finished INTEGER,
  posted_url TEXT, summary TEXT, error TEXT, prev TEXT, coverage TEXT, errors TEXT, github_login TEXT, policy TEXT, mode TEXT, level TEXT, tokens_used INTEGER NOT NULL DEFAULT 0, would_post TEXT);
CREATE TABLE IF NOT EXISTS providers (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL,
  base_url TEXT NOT NULL DEFAULT '', trust TEXT NOT NULL DEFAULT 'trusted',
  guard_mode TEXT NOT NULL DEFAULT 'redact', enabled INTEGER NOT NULL DEFAULT 1,
  models_cached_at INTEGER, default_model TEXT, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS repos (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE,
  default_branch TEXT NOT NULL DEFAULT 'main', integration_branch TEXT,
  remote_url TEXT, added_at INTEGER NOT NULL, root_commits TEXT);
CREATE TABLE IF NOT EXISTS requests (
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, agent_id TEXT,
  provider_id TEXT NOT NULL, model TEXT NOT NULL, status INTEGER,
  tokens_in INTEGER NOT NULL DEFAULT 0, tokens_out INTEGER NOT NULL DEFAULT 0,
  tokens_cached INTEGER NOT NULL DEFAULT 0, ttft_ms INTEGER, duration_ms INTEGER,
  tps REAL, cost REAL, guard_action TEXT, repo_id TEXT, billing TEXT);
CREATE TABLE IF NOT EXISTS resources (
  id TEXT PRIMARY KEY, agent_id TEXT, kind TEXT NOT NULL, handle TEXT NOT NULL,
  meta TEXT, state TEXT NOT NULL DEFAULT 'live', created_at INTEGER NOT NULL,
  released_at INTEGER, repo_id TEXT);
CREATE TABLE IF NOT EXISTS sandbox_egress(
    id TEXT PRIMARY KEY, ts INTEGER NOT NULL, agent TEXT NOT NULL, host TEXT NOT NULL,
    port INTEGER NOT NULL, allowed INTEGER NOT NULL, bytes INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS skills (
  name TEXT PRIMARY KEY, description TEXT NOT NULL, body TEXT NOT NULL,
  files TEXT NOT NULL DEFAULT '{}', source TEXT NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS stats_seen (session TEXT NOT NULL, activity_id INTEGER NOT NULL, PRIMARY KEY(session,activity_id));
CREATE TABLE IF NOT EXISTS teardown_proposals (
  id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, reason TEXT NOT NULL,
  unsaved INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'pending',
  created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS terminals (
  id TEXT PRIMARY KEY, agent_id TEXT, repo_id TEXT REFERENCES repos(id) ON DELETE SET NULL, title TEXT NOT NULL, command TEXT NOT NULL,
  cwd TEXT NOT NULL, pid INTEGER, exit_code INTEGER, state TEXT NOT NULL DEFAULT 'running',
  created_at INTEGER NOT NULL, ended_at INTEGER);
CREATE TABLE IF NOT EXISTS usage_samples (provider_id TEXT NOT NULL, window TEXT NOT NULL, ts INTEGER NOT NULL, pct REAL NOT NULL, resets_at INTEGER, PRIMARY KEY(provider_id, window, ts));
CREATE TABLE IF NOT EXISTS worktrees (
  id TEXT PRIMARY KEY, repo_id TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL,
  path TEXT NOT NULL UNIQUE, branch TEXT NOT NULL, base_commit TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'active', created_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS access_grants_agent_revoked ON access_grants(agent_id, revoked_at);
CREATE INDEX IF NOT EXISTS access_grants_source_repo_revoked ON access_grants(source_repo_id, revoked_at);
CREATE INDEX IF NOT EXISTS access_requests_agent_status ON access_requests(agent_id, status);
CREATE INDEX IF NOT EXISTS access_requests_status_created ON access_requests(status, created_at);
CREATE INDEX IF NOT EXISTS agent_queue_agent ON agent_queue(agent_id);
CREATE INDEX IF NOT EXISTS agents_parent ON agents(parent_id);
CREATE INDEX IF NOT EXISTS agents_repo_state ON agents(repo_id, state);
CREATE INDEX IF NOT EXISTS events_kind_id ON events(kind, id);
CREATE INDEX IF NOT EXISTS events_ts ON events(ts);
CREATE INDEX IF NOT EXISTS pr_reviews_lookup ON pr_reviews(repo,pr,started);
CREATE UNIQUE INDEX IF NOT EXISTS proposal_pending ON teardown_proposals(resource_id) WHERE state='pending';
CREATE INDEX IF NOT EXISTS requests_repo_ts ON requests(repo_id, ts);
CREATE INDEX IF NOT EXISTS requests_ts ON requests(ts);
CREATE INDEX IF NOT EXISTS resources_agent_state ON resources(agent_id, state);
CREATE INDEX IF NOT EXISTS resources_kind_handle_state ON resources(kind, handle, state);
CREATE INDEX IF NOT EXISTS sandbox_egress_ts ON sandbox_egress(ts);
CREATE INDEX IF NOT EXISTS terminals_agent_state ON terminals(agent_id, state);
CREATE INDEX IF NOT EXISTS worktrees_agent_state ON worktrees(agent_id, state);
CREATE INDEX IF NOT EXISTS worktrees_repo_state ON worktrees(repo_id, state);
"#;

/// Review items record why a check went to a stronger model (issue #5, item 26); read-only
/// helpers work in their tree root's checkout instead of their own worktree (items 27, 32).
const V2: &str = "ALTER TABLE pr_items ADD COLUMN escalation TEXT;
ALTER TABLE agents ADD COLUMN checkout_of TEXT;
ALTER TABLE pr_items ADD COLUMN carried TEXT;
ALTER TABLE pr_reviews ADD COLUMN new_head TEXT;";

/// Repo memory (issue #5, item 40, see `memory.rs`): notes agents and the person keep per repo,
/// with who wrote each and what replaced it. `memories_fts` is the BM25 index over them.
const V3: &str = "CREATE TABLE IF NOT EXISTS memories (
  id TEXT PRIMARY KEY, repo_id TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  kind TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL DEFAULT '', keys TEXT NOT NULL DEFAULT '', files TEXT NOT NULL DEFAULT '[]',
  topic TEXT, source TEXT NOT NULL, author TEXT, status TEXT NOT NULL DEFAULT 'active',
  replaced_by TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  uses INTEGER NOT NULL DEFAULT 0, used_at INTEGER);
CREATE INDEX IF NOT EXISTS memories_repo_status ON memories(repo_id, status);
CREATE INDEX IF NOT EXISTS memories_topic ON memories(repo_id, topic);
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(id UNINDEXED, title, body, files, keys, tokenize='porter unicode61');";

/// Bring `c` up to [`version`]. Each step runs in its own transaction with its version bump,
/// so a crash mid-step leaves the previous version intact. A file newer than this build is
/// refused rather than written with a schema it does not know.
pub fn apply(c: &Connection) -> Result<(), String> {
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;").map_err(|e| e.to_string())?;
    let at: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    if at > version() {
        return Err(format!("database schema v{at} is newer than this Philium (v{}); update Philium", version()));
    }
    for (i, step) in STEPS.iter().enumerate().skip(at as usize) {
        let n = i as i64 + 1;
        c.execute_batch(&format!("BEGIN; {step}\nPRAGMA user_version={n}; COMMIT;"))
            .map_err(|e| {
                let _ = c.execute_batch("ROLLBACK;");
                format!("schema step {n}: {e}")
            })?;
    }
    Ok(())
}

/// Rename the old database (and its WAL/SHM side files) to `philium.db.old-YYYY-MM-DD` the
/// first time the new store is created. Never reads, deletes or overwrites it. Returns the
/// new name of the main file when one was renamed.
pub fn retire_old(data_dir: &Path) -> Option<PathBuf> {
    if data_dir.join(FILE).exists() {
        return None;
    }
    let old = data_dir.join(OLD_FILE);
    if !old.exists() {
        return None;
    }
    let date = chrono_date();
    let mut base = format!("{OLD_FILE}.old-{date}");
    let mut n = 1;
    while data_dir.join(&base).exists() {
        n += 1;
        base = format!("{OLD_FILE}.old-{date}-{n}");
    }
    let target = data_dir.join(&base);
    if let Err(e) = std::fs::rename(&old, &target) {
        eprintln!("philium: could not set aside {}: {e}", old.display());
        return None;
    }
    for side in ["-wal", "-shm"] {
        let from = data_dir.join(format!("{OLD_FILE}{side}"));
        if from.exists() {
            if let Err(e) = std::fs::rename(&from, data_dir.join(format!("{base}{side}"))) {
                eprintln!("philium: could not set aside {}: {e}", from.display());
            }
        }
    }
    Some(target)
}

/// Today's UTC date as YYYY-MM-DD, without a date crate.
fn chrono_date() -> String {
    let days = (crate::db::now() / 86_400_000) as i64;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_file_reaches_current_version_and_reapply_is_a_noop() {
        let c = Connection::open_in_memory().unwrap();
        apply(&c).unwrap();
        let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, version());
        apply(&c).unwrap();
        for t in ["repos", "agents", "pr_reviews", "requests", "access_grants", "skills"] {
            let n: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1", [t], |r| r.get(0)).unwrap();
            assert_eq!(n, 1, "{t}");
        }
        let task_id: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('agents') WHERE name='task_id')", [], |r| r.get(0)).unwrap();
        assert!(!task_id, "agents.task_id belonged to the Board and is gone");
    }

    #[test]
    fn newer_file_is_refused() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(&format!("PRAGMA user_version={}", version() + 1)).unwrap();
        assert!(apply(&c).unwrap_err().contains("newer"));
    }

    #[test]
    fn old_database_is_set_aside_untouched_once() {
        let dir = crate::ctx::test_dir("philium-retire");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(OLD_FILE), b"old").unwrap();
        std::fs::write(dir.join(format!("{OLD_FILE}-wal")), b"wal").unwrap();
        let moved = retire_old(&dir).expect("renamed");
        assert_eq!(std::fs::read(&moved).unwrap(), b"old");
        assert!(moved.file_name().unwrap().to_str().unwrap().starts_with("philium.db.old-20"));
        assert_eq!(std::fs::read(format!("{}-wal", moved.display())).unwrap(), b"wal");
        assert!(!dir.join(OLD_FILE).exists());
        // Once the new store exists, an old file that reappears is never touched.
        std::fs::write(dir.join(FILE), b"").unwrap();
        std::fs::write(dir.join(OLD_FILE), b"again").unwrap();
        assert!(retire_old(&dir).is_none());
        assert_eq!(std::fs::read(dir.join(OLD_FILE)).unwrap(), b"again");
    }

    #[test]
    fn date_is_civil() {
        let d = chrono_date();
        assert_eq!(d.len(), 10);
        assert!(d.starts_with("20"));
    }

    /// Tables are created only here: no `CREATE TABLE` or `ALTER TABLE` elsewhere outside tests.
    #[test]
    fn schema_lives_only_here() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut bad = Vec::new();
        let mut stack = vec![root];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() { stack.push(p); continue; }
                let name = p.file_name().unwrap().to_str().unwrap().to_string();
                if !name.ends_with(".rs") || name == "schema.rs" || name.ends_with("_tests.rs") { continue; }
                let text = std::fs::read_to_string(&p).unwrap();
                let body = text.split("#[cfg(test)]").next().unwrap();
                for (i, line) in body.lines().enumerate() {
                    if line.contains("CREATE TABLE") || line.contains("ALTER TABLE") || line.contains("CREATE INDEX") {
                        bad.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "schema outside schema.rs: {bad:?}");
    }
}
