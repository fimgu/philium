//! Typed store for registered repositories. All reads and writes of the `repos` table go
//! through here, so callers get a [`Repo`] instead of a JSON row; a scan test keeps
//! `INSERT`/`UPDATE`/`DELETE` on `repos` out of every other module.
//!
//! This is the store pattern for other entities: one struct per row, load and save
//! functions taking `&Db`, and SQL that lives only in the entity's module.

use std::path::PathBuf;

use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;
use serde_json::Value;

use crate::db::{now, Db};

/// One registered checkout.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Repo {
    pub id: String,
    pub name: String,
    pub path: String,
    pub default_branch: String,
    pub integration_branch: Option<String>,
    pub remote_url: Option<String>,
    pub added_at: i64,
    /// Comma-separated root commits, which identify the repository after it moves.
    pub root_commits: Option<String>,
}

const COLS: &str = "id,name,path,default_branch,integration_branch,remote_url,added_at,root_commits";

fn from_row(r: &Row) -> rusqlite::Result<Repo> {
    Ok(Repo {
        id: r.get(0)?,
        name: r.get(1)?,
        path: r.get(2)?,
        default_branch: r.get(3)?,
        integration_branch: r.get(4)?,
        remote_url: r.get(5)?,
        added_at: r.get(6)?,
        root_commits: r.get(7)?,
    })
}

impl Repo {
    pub fn dir(&self) -> PathBuf {
        PathBuf::from(&self.path)
    }
    pub fn remote(&self) -> &str {
        self.remote_url.as_deref().unwrap_or("")
    }
    /// The row as the JSON object the UI and older callers read.
    pub fn json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

pub fn get(db: &Db, id: &str) -> Result<Option<Repo>, String> {
    db.read(|c| c.prepare_cached(&format!("SELECT {COLS} FROM repos WHERE id=?1"))?.query_row([id], from_row).optional())
}

pub fn by_path(db: &Db, path: &str) -> Result<Option<Repo>, String> {
    db.read(|c| c.prepare_cached(&format!("SELECT {COLS} FROM repos WHERE path=?1"))?.query_row([path], from_row).optional())
}

/// Exact name first, then a case-insensitive match.
pub fn by_name(db: &Db, name: &str) -> Result<Option<Repo>, String> {
    db.read(|c| {
        c.prepare_cached(&format!("SELECT {COLS} FROM repos WHERE name=?1 OR LOWER(name)=LOWER(?1) ORDER BY CASE WHEN name=?1 THEN 0 ELSE 1 END LIMIT 1"))?
            .query_row([name], from_row)
            .optional()
    })
}

/// Every repository, by name.
pub fn list(db: &Db) -> Result<Vec<Repo>, String> {
    db.read(|c| {
        let mut st = c.prepare_cached(&format!("SELECT {COLS} FROM repos ORDER BY LOWER(name), name"))?;
        let rows = st.query_map([], from_row)?;
        rows.collect()
    })
}

pub fn exists(db: &Db, id: &str) -> bool {
    get(db, id).ok().flatten().is_some()
}

/// Register a checkout. `path` must be unique.
pub fn insert(db: &Db, id: &str, name: &str, path: &str, default_branch: &str, remote_url: Option<&str>, root_commits: Option<&str>) -> Result<Repo, String> {
    db.exec(
        "INSERT INTO repos(id,name,path,default_branch,remote_url,added_at,root_commits) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![id, name, path, default_branch, remote_url, now(), root_commits],
    )?;
    get(db, id)?.ok_or_else(|| "Repository registration failed".into())
}

/// Point a moved checkout at its new folder. A missing `remote_url` keeps the old one.
pub fn set_location(db: &Db, id: &str, path: &str, remote_url: Option<&str>, root_commits: &str) -> Result<(), String> {
    db.exec(
        "UPDATE repos SET path=?2, remote_url=COALESCE(?3, remote_url), root_commits=?4 WHERE id=?1",
        params![id, path, remote_url, root_commits],
    )
    .map(drop)
}

pub fn set_root_commits(db: &Db, id: &str, root_commits: &str) -> Result<(), String> {
    db.exec("UPDATE repos SET root_commits=?2 WHERE id=?1", params![id, root_commits]).map(drop)
}

pub fn set_default_branch(db: &Db, id: &str, branch: &str) -> Result<(), String> {
    db.exec("UPDATE repos SET default_branch=?2 WHERE id=?1", params![id, branch]).map(drop)
}

/// `None` clears it: agents then merge to the default branch.
pub fn set_integration_branch(db: &Db, id: &str, branch: Option<&str>) -> Result<(), String> {
    db.exec("UPDATE repos SET integration_branch=?2 WHERE id=?1", params![id, branch]).map(drop)
}

pub fn delete(db: &Db, id: &str) -> Result<(), String> {
    db.exec("DELETE FROM repos WHERE id=?1", [id]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_load_update_delete() {
        let db = Db::memory();
        let r = insert(&db, "r1", "Shop", "/src/shop", "main", Some("git@github.com:o/shop.git"), Some("abc")).unwrap();
        assert_eq!((r.name.as_str(), r.default_branch.as_str(), r.remote()), ("Shop", "main", "git@github.com:o/shop.git"));
        assert_eq!(by_path(&db, "/src/shop").unwrap().unwrap().id, "r1");
        assert_eq!(by_name(&db, "shop").unwrap().unwrap().id, "r1", "case-insensitive fallback");
        assert!(insert(&db, "r2", "dup", "/src/shop", "main", None, None).is_err(), "path is unique");

        set_default_branch(&db, "r1", "trunk").unwrap();
        set_integration_branch(&db, "r1", Some("next")).unwrap();
        set_location(&db, "r1", "/moved/shop", None, "abc,def").unwrap();
        let r = get(&db, "r1").unwrap().unwrap();
        assert_eq!(r.default_branch, "trunk");
        assert_eq!(r.integration_branch.as_deref(), Some("next"));
        assert_eq!(r.path, "/moved/shop");
        assert_eq!(r.remote(), "git@github.com:o/shop.git", "no new remote keeps the old one");
        assert_eq!(r.root_commits.as_deref(), Some("abc,def"));
        assert_eq!(r.json()["integration_branch"], "next");

        set_integration_branch(&db, "r1", None).unwrap();
        assert_eq!(get(&db, "r1").unwrap().unwrap().integration_branch, None);
        insert(&db, "r0", "alpha", "/src/alpha", "main", None, None).unwrap();
        assert_eq!(list(&db).unwrap().iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["r0", "r1"]);
        delete(&db, "r1").unwrap();
        assert!(!exists(&db, "r1"));
        assert!(get(&db, "missing").unwrap().is_none());
    }

    /// Writes to `repos` live only in this module.
    #[test]
    fn repo_writes_live_only_here() {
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
                if !name.ends_with(".rs") || name == "repos.rs" || name == "schema.rs" || name.ends_with("_tests.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                let body = text.split("#[cfg(test)]").next().unwrap();
                for (i, line) in body.lines().enumerate() {
                    if ["INSERT INTO repos", "UPDATE repos", "DELETE FROM repos", "FROM repos"].iter().any(|s| line.contains(s)) {
                        bad.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "repos SQL outside repos.rs: {bad:?}");
    }
}
