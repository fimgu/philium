//! Per-file edit locks for a shared checkout (issue #5, item 32).
//!
//! Every agent of a tree edits the tree's one checkout. HAL asks Philium before each edit
//! there (permission rule `edit ** ask`), and Philium answers from this table: the first agent
//! to edit a file holds it until its turn ends, it stops, or it leaves the file alone for
//! [`LEASE_MS`]. Another agent's edit of a held file is denied, and `file_locks` tells it who
//! holds the file. Locks live in memory: a restart stops every agent, so none would survive.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::ctx::LockExt;

/// How long a lock outlives its holder's last edit of the file.
pub const LEASE_MS: i64 = 120_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Holder {
    pub agent: String,
    pub name: String,
    pub at: i64,
}

/// checkout -> file -> holder.
type Table = HashMap<String, HashMap<String, Holder>>;

fn table() -> &'static Mutex<Table> {
    static T: OnceLock<Mutex<Table>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// A workspace-relative path in one canonical form, or None when it is not inside the
/// checkout (absolute or escaping): those are not the tree's files and stay with the person.
pub fn file_key(resource: &str) -> Option<String> {
    let r = resource.trim();
    if r.is_empty() || r.starts_with('/') || r.starts_with('~') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for p in r.split('/') {
        match p {
            "" | "." => {}
            ".." => return None,
            p => parts.push(p),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Claim `file` in `checkout` for `agent`. Ok when it is free, expired or already the agent's;
/// otherwise the holder.
pub fn claim(checkout: &str, file: &str, agent: &str, name: &str, now: i64) -> Result<(), Holder> {
    let mut t = table().lk();
    let files = t.entry(checkout.to_string()).or_default();
    if let Some(h) = files.get(file) {
        if h.agent != agent && now - h.at < LEASE_MS {
            return Err(h.clone());
        }
    }
    files.insert(file.to_string(), Holder { agent: agent.into(), name: name.into(), at: now });
    Ok(())
}

/// Drop every lock `agent` holds (its turn ended or it stopped).
pub fn release(agent: &str) {
    let mut t = table().lk();
    for files in t.values_mut() {
        files.retain(|_, h| h.agent != agent);
    }
    t.retain(|_, f| !f.is_empty());
}

/// Live locks in `checkout`: (file, holder), by file.
pub fn held(checkout: &str, now: i64) -> Vec<(String, Holder)> {
    let t = table().lk();
    let mut v: Vec<(String, Holder)> = t
        .get(checkout)
        .map(|f| f.iter().filter(|(_, h)| now - h.at < LEASE_MS).map(|(k, h)| (k.clone(), h.clone())).collect())
        .unwrap_or_default();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_inside_the_checkout_only() {
        assert_eq!(file_key("./src/a.rs").as_deref(), Some("src/a.rs"));
        assert_eq!(file_key("src//a.rs").as_deref(), Some("src/a.rs"));
        assert_eq!(file_key("/etc/hosts"), None);
        assert_eq!(file_key("../x"), None);
        assert_eq!(file_key("a/../../x"), None);
        assert_eq!(file_key("."), None);
    }

    #[test]
    fn edits_to_one_file_are_serialized_and_others_land() {
        let co = "/co/locks-test";
        // Two helpers on different files both land.
        assert!(claim(co, "a.rs", "h1", "ann", 0).is_ok());
        assert!(claim(co, "b.rs", "h2", "bob", 0).is_ok());
        // The same file is busy for the other agent, and says who holds it.
        let busy = claim(co, "a.rs", "h2", "bob", 10).unwrap_err();
        assert_eq!(busy.name, "ann");
        assert!(claim(co, "a.rs", "h1", "ann", 20).is_ok(), "the holder edits again");
        assert_eq!(held(co, 30).len(), 2);
        // Released at the holder's turn end, or expired after the lease.
        release("h1");
        assert!(claim(co, "a.rs", "h2", "bob", 40).is_ok());
        assert!(claim(co, "b.rs", "h3", "cy", 40 + LEASE_MS).is_ok());
        // Another checkout is independent.
        assert!(claim("/co/other", "a.rs", "h1", "ann", 50).is_ok());
        release("h2");
        release("h3");
        release("h1");
        assert!(held(co, 0).is_empty());
    }
}
