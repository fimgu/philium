//! Typed store for pull request reviews: one struct per row ([`Review`], [`Item`], [`Note`])
//! and every query on the `pr_*` tables. State moves still go through `review::state::apply`;
//! a scan test keeps `pr_*` SQL out of every other module.

use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;
use serde_json::{json, Value};

use crate::db::{new_id, now, Db};
use crate::review::pr_policy::Policy;

/// One review run of one pull request head.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Review {
    pub id: String,
    pub repo: String,
    pub origin: String,
    pub pr: i64,
    pub base: String,
    pub head: String,
    pub state: String,
    pub verdict: String,
    pub lead: Option<String>,
    /// The person's own pull request: only ever a comment.
    pub own: bool,
    pub title: String,
    pub url: String,
    /// Started by the watcher, not by the person.
    pub auto: bool,
    pub started: i64,
    pub finished: Option<i64>,
    pub posted_url: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    /// The review this one reruns.
    pub prev: Option<String>,
    /// What the GitHub snapshot fetched against what existed, per kind.
    pub coverage: Value,
    pub errors: Value,
    pub github_login: Option<String>,
    pub policy: Policy,
    pub mode: Option<String>,
    pub level: Option<String>,
    pub tokens_used: i64,
    pub would_post: Option<String>,
    /// The pull request moved to this head and the person has not rerun yet.
    pub new_head: Option<String>,
}

impl Review {
    pub fn lead(&self) -> Option<&str> {
        self.lead.as_deref().filter(|l| !l.is_empty())
    }
    pub fn level(&self) -> &str {
        self.level.as_deref().unwrap_or("standard")
    }
    pub fn mode(&self) -> &str {
        self.mode.as_deref().unwrap_or("observe")
    }
    /// The row as the JSON object the UI reads.
    pub fn json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

fn review_row(r: &Row) -> rusqlite::Result<Review> {
    let text = |k: &str| -> rusqlite::Result<Option<String>> { r.get(k) };
    let parsed = |k: &str, empty: Value| -> rusqlite::Result<Value> { Ok(text(k)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(empty)) };
    Ok(Review {
        id: r.get("id")?,
        repo: r.get("repo")?,
        origin: r.get("origin")?,
        pr: r.get("pr")?,
        base: r.get("base")?,
        head: r.get("head")?,
        state: r.get("state")?,
        verdict: r.get("verdict")?,
        lead: r.get("lead")?,
        own: r.get::<_, i64>("own")? != 0,
        title: r.get("title")?,
        url: r.get("url")?,
        auto: r.get::<_, i64>("auto")? != 0,
        started: r.get("started")?,
        finished: r.get("finished")?,
        posted_url: r.get("posted_url")?,
        summary: r.get("summary")?,
        error: r.get("error")?,
        prev: r.get("prev")?,
        coverage: parsed("coverage", json!({}))?,
        errors: parsed("errors", json!([]))?,
        github_login: r.get("github_login")?,
        // An unreadable policy parses to the default, which never approves.
        policy: text("policy")?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
        mode: r.get("mode")?,
        level: r.get("level")?,
        tokens_used: r.get("tokens_used")?,
        would_post: r.get("would_post")?,
        new_head: r.get("new_head")?,
    })
}

fn reviews(db: &Db, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Review>, String> {
    db.read(|c| c.prepare_cached(sql)?.query_map(p, review_row)?.collect())
}

fn one(db: &Db, sql: &str, p: impl rusqlite::Params) -> Result<Option<Review>, String> {
    db.read(|c| c.prepare_cached(sql)?.query_row(p, review_row).optional())
}

fn count(db: &Db, sql: &str, p: impl rusqlite::Params) -> Result<i64, String> {
    db.read(|c| c.query_row(sql, p, |r| r.get(0)))
}

pub fn get(db: &Db, id: &str) -> Result<Review, String> {
    one(db, "SELECT * FROM pr_reviews WHERE id=?1", [id])?.ok_or_else(|| "No such review".into())
}

/// The newest review of a repository, or of one of its pull requests.
pub fn latest(db: &Db, repo: &str, pr: Option<i64>) -> Result<Option<Review>, String> {
    match pr {
        Some(pr) => one(db, "SELECT * FROM pr_reviews WHERE repo=?1 AND pr=?2 ORDER BY started DESC LIMIT 1", params![repo, pr]),
        None => one(db, "SELECT * FROM pr_reviews WHERE repo=?1 ORDER BY started DESC LIMIT 1", [repo]),
    }
}

pub fn list(db: &Db, repo: &str, limit: i64) -> Result<Vec<Review>, String> {
    reviews(db, "SELECT * FROM pr_reviews WHERE repo=?1 ORDER BY started DESC LIMIT ?2", params![repo, limit])
}

/// Reviews in any of `states`, oldest first.
pub fn in_states(db: &Db, states: &[&str]) -> Result<Vec<Review>, String> {
    let all = reviews(db, "SELECT * FROM pr_reviews ORDER BY started", [])?;
    Ok(all.into_iter().filter(|r| states.contains(&r.state.as_str())).collect())
}

/// One pull request's reviews in any of `states`, newest first.
pub fn of_pr(db: &Db, repo: &str, pr: i64, states: &[&str]) -> Result<Vec<Review>, String> {
    let all = reviews(db, "SELECT * FROM pr_reviews WHERE repo=?1 AND pr=?2 ORDER BY started DESC", params![repo, pr])?;
    Ok(all.into_iter().filter(|r| states.is_empty() || states.contains(&r.state.as_str())).collect())
}

pub fn count_state(db: &Db, state: &str) -> Result<i64, String> {
    count(db, "SELECT count(*) FROM pr_reviews WHERE state=?1", [state])
}

/// Running reviews led by `lead`.
pub fn running_led_by(db: &Db, lead: &str) -> Result<Vec<Review>, String> {
    reviews(db, "SELECT * FROM pr_reviews WHERE lead=?1 AND state='running'", [lead])
}

/// Live reviews of a repository an agent may work on, newest first.
pub fn working_in(db: &Db, repo: &str) -> Result<Vec<Review>, String> {
    reviews(db, "SELECT * FROM pr_reviews WHERE repo=?1 AND state IN ('running','needs_you') ORDER BY started DESC", [repo])
}

/// Has this account ever had a review of this pull request?
pub fn ever_reviewed(db: &Db, repo: &str, pr: i64, login: &str) -> Result<bool, String> {
    Ok(count(db, "SELECT count(*) FROM pr_reviews WHERE repo=?1 AND pr=?2 AND github_login=?3", params![repo, pr, login])? > 0)
}

/// The latest review per pull request that may follow a new head, with the head it reviewed.
/// Only the latest review of each PR counts, so one the person stopped, that failed or that was
/// marked done is not resurrected through an older posted one. A review halted at its token
/// budget waits for the person.
pub fn follow_candidates(db: &Db, repo: &str, login: &str) -> Result<Vec<Review>, String> {
    reviews(
        db,
        "SELECT r.* FROM pr_reviews r \
         WHERE r.repo=?1 AND r.github_login=?2 AND r.state IN ('posted','observed','running','needs_you') \
         AND r.started = (SELECT MAX(l.started) FROM pr_reviews l WHERE l.repo=r.repo AND l.pr=r.pr AND l.github_login=r.github_login) \
         AND NOT EXISTS (SELECT 1 FROM pr_items i WHERE i.review=r.id AND i.key='budget') \
         ORDER BY r.started DESC",
        params![repo, login],
    )
}

/// Leads of this run plus any lead a finished earlier run of the same pull request left behind,
/// that still exist as agents.
pub fn leads_to_clean(db: &Db, r: &Review) -> Result<Vec<String>, String> {
    db.read(|c| {
        c.prepare_cached(
            "SELECT DISTINCT p.lead FROM pr_reviews p JOIN agents a ON a.id=p.lead \
             WHERE p.repo=?1 AND p.pr=?2 AND (p.id=?3 OR p.state IN ('superseded','stopped','failed','done'))",
        )?
        .query_map(params![r.repo, r.pr, r.id], |row| row.get(0))?
        .collect()
    })
}

pub fn needing_you(db: &Db) -> i64 {
    count(db, "SELECT count(*) FROM pr_reviews WHERE state='needs_you'", []).unwrap_or(0)
}

/// Insert a new review. `id`, `state` and `started` are taken from `r`.
pub fn insert(db: &Db, r: &Review) -> Result<(), String> {
    db.exec(
        "INSERT INTO pr_reviews(id,repo,origin,pr,base,head,state,verdict,own,title,url,auto,started,prev,coverage,errors,github_login,policy,mode,level)
         VALUES(?1,?2,?3,?4,?5,?6,?7,'pending',?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
        params![
            r.id, r.repo, r.origin, r.pr, r.base, r.head, r.state, r.own as i64, r.title, r.url, r.auto as i64, r.started, r.prev,
            r.coverage.to_string(), r.errors.to_string(), r.github_login, serde_json::to_string(&r.policy).unwrap_or_default(), r.mode, r.level
        ],
    )?;
    Ok(())
}

pub fn set_lead(db: &Db, id: &str, lead: &str) -> Result<(), String> {
    db.exec("UPDATE pr_reviews SET lead=?1 WHERE id=?2", params![lead, id]).map(|_| ())
}

/// Record that the pull request moved to `head`. True when this is news.
pub fn set_new_head(db: &Db, id: &str, head: &str) -> Result<bool, String> {
    Ok(db.exec("UPDATE pr_reviews SET new_head=?1 WHERE id=?2 AND head<>?1 AND new_head IS NOT ?1", params![head, id])? > 0)
}

pub fn set_tokens_used(db: &Db, id: &str, used: i64) -> Result<(), String> {
    db.exec("UPDATE pr_reviews SET tokens_used=?1 WHERE id=?2", params![used, id]).map(|_| ())
}

// -------- Items --------

/// One checklist item.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Item {
    pub id: String,
    pub review: String,
    pub key: String,
    /// comment, review, thread, claim, ci, note or risk.
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub url: String,
    pub author: String,
    /// Written by a person, not a bot.
    pub human: bool,
    pub required: bool,
    pub path: Option<String>,
    pub line: Option<i64>,
    pub status: String,
    pub severity: Option<i64>,
    pub origin: Option<String>,
    pub evidence: Option<String>,
    /// The agent that recorded the result.
    pub agent: Option<String>,
    /// none, needed, confirmed or refuted.
    pub verify: String,
    pub verifier: Option<String>,
    pub verify_evidence: Option<String>,
    pub prev_status: Option<String>,
    pub prev_evidence: Option<String>,
    pub updated: i64,
    /// runtime, source_trace or runtime_and_source.
    pub basis: Option<String>,
    /// Why this check went to a stronger model; None while the cheap tier handles it.
    pub escalation: Option<String>,
    /// The earlier head this result was carried forward from, unchanged since.
    pub carried: Option<String>,
}

impl Item {
    pub fn is_comment(&self) -> bool {
        matches!(self.kind.as_str(), "comment" | "review" | "thread")
    }
}

fn item_row(r: &Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get("id")?,
        review: r.get("review")?,
        key: r.get("key")?,
        kind: r.get("kind")?,
        title: r.get("title")?,
        detail: r.get("detail")?,
        url: r.get("url")?,
        author: r.get("author")?,
        human: r.get::<_, i64>("human")? != 0,
        required: r.get::<_, i64>("required")? != 0,
        path: r.get("path")?,
        line: r.get("line")?,
        status: r.get("status")?,
        severity: r.get("severity")?,
        origin: r.get("origin")?,
        evidence: r.get("evidence")?,
        agent: r.get("agent")?,
        verify: r.get("verify")?,
        verifier: r.get("verifier")?,
        verify_evidence: r.get("verify_evidence")?,
        prev_status: r.get("prev_status")?,
        prev_evidence: r.get("prev_evidence")?,
        updated: r.get("updated")?,
        basis: r.get("basis")?,
        escalation: r.get("escalation")?,
        carried: r.get("carried")?,
    })
}

pub fn items(db: &Db, review: &str) -> Result<Vec<Item>, String> {
    db.read(|c| c.prepare_cached("SELECT * FROM pr_items WHERE review=?1 ORDER BY updated, key")?.query_map([review], item_row)?.collect())
}

pub fn item(db: &Db, id: &str) -> Result<Option<Item>, String> {
    db.read(|c| c.prepare_cached("SELECT * FROM pr_items WHERE id=?1")?.query_row([id], item_row).optional())
}

pub fn item_count(db: &Db, review: &str) -> Result<i64, String> {
    count(db, "SELECT count(*) FROM pr_items WHERE review=?1", [review])
}

/// Add an item; one with a key the review already has is ignored. Returns the new id.
pub fn insert_item(db: &Db, review: &str, it: &Item) -> Result<String, String> {
    let id = new_id();
    db.exec(
        "INSERT OR IGNORE INTO pr_items(id,review,key,kind,title,detail,url,author,human,required,path,line,status,evidence,updated)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
        params![id, review, it.key, it.kind, it.title, it.detail, it.url, it.author, it.human as i64, it.required as i64, it.path, it.line, if it.status.is_empty() { "open" } else { &it.status }, it.evidence, now()],
    )?;
    Ok(id)
}

/// Remember an earlier run's result on the item with the same key.
pub fn set_prev(db: &Db, review: &str, key: &str, status: &str, evidence: Option<&str>) -> Result<(), String> {
    db.exec("UPDATE pr_items SET prev_status=?1, prev_evidence=?2 WHERE review=?3 AND key=?4", params![status, evidence, review, key]).map(|_| ())
}

/// What an agent recorded on an item.
pub struct Result_<'a> {
    pub status: &'a str,
    pub evidence: &'a str,
    pub severity: Option<i64>,
    pub origin: Option<&'a str>,
    pub agent: &'a str,
    pub path: Option<&'a str>,
    pub line: Option<i64>,
    pub verify_needed: bool,
    pub basis: Option<&'a str>,
}

pub fn record(db: &Db, id: &str, r: &Result_) -> Result<(), String> {
    db.exec(
        "UPDATE pr_items SET status=?1, evidence=?2, severity=?3, origin=?4, agent=?5, path=COALESCE(?6,path), line=COALESCE(?7,line),
         verify=CASE WHEN ?8=1 THEN 'needed' ELSE 'none' END, verifier=NULL, verify_evidence=NULL, basis=COALESCE(?9,basis), updated=?10 WHERE id=?11",
        params![r.status, r.evidence, r.severity, r.origin, r.agent, r.path, r.line, r.verify_needed as i64, r.basis, now(), id],
    )
    .map(|_| ())
}

pub fn confirm(db: &Db, id: &str, verifier: &str, evidence: &str, severity: Option<i64>, origin: Option<&str>) -> Result<(), String> {
    db.exec(
        "UPDATE pr_items SET verify='confirmed', verifier=?1, verify_evidence=?2, severity=?3, origin=?4, updated=?5 WHERE id=?6",
        params![verifier, evidence, severity, origin, now(), id],
    )
    .map(|_| ())
}

/// A refuted result reopens the item, keeping why in `prev_evidence`.
pub fn refute(db: &Db, id: &str, verifier: &str, evidence: &str) -> Result<(), String> {
    db.exec("UPDATE pr_items SET status='open', verify='refuted', verifier=?1, prev_evidence=?2, updated=?3 WHERE id=?4", params![verifier, evidence, now(), id]).map(|_| ())
}

/// The person marks a blocked item not needed.
pub fn waive(db: &Db, id: &str, evidence: &str) -> Result<(), String> {
    db.exec(
        "UPDATE pr_items SET status='not_applicable', evidence=?1, verify='none', verifier=NULL, verify_evidence=NULL, prev_status='blocked', prev_evidence=evidence, updated=?2 WHERE id=?3 AND status='blocked'",
        params![evidence, now(), id],
    )
    .map(|_| ())
}

/// Copy an earlier run's settled result onto this run's item with the same key, noting the
/// head it came from.
pub fn carry(db: &Db, review: &str, old: &Item, from_head: &str) -> Result<(), String> {
    db.exec(
        "UPDATE pr_items SET status=?1, evidence=?2, severity=?3, origin=?4, agent=?5, verify=?6, verifier=?7, verify_evidence=?8, basis=?9, escalation=?10, carried=?11, updated=?12 WHERE review=?13 AND key=?14",
        params![old.status, old.evidence, old.severity, old.origin, old.agent, old.verify, old.verifier, old.verify_evidence, old.basis, old.escalation, from_head, now(), review, old.key],
    )
    .map(|_| ())
}

/// Send the item to a stronger model, saying why. The first reason sticks.
pub fn escalate(db: &Db, id: &str, reason: &str) -> Result<(), String> {
    db.exec("UPDATE pr_items SET escalation=?1, updated=?2 WHERE id=?3 AND escalation IS NULL", params![reason, now(), id]).map(|_| ())
}

// -------- Notes --------

/// Something the person wants checked on every review of a pull request.
#[derive(Clone, Debug, Serialize)]
pub struct Note {
    pub id: String,
    pub text: String,
    /// Required: a failure blocks.
    pub must: bool,
    pub created: i64,
}

pub fn notes(db: &Db, repo: &str, pr: i64) -> Result<Vec<Note>, String> {
    db.read(|c| {
        c.prepare_cached("SELECT id,text,must,created FROM pr_notes WHERE repo=?1 AND pr=?2 ORDER BY created")?
            .query_map(params![repo, pr], |r| Ok(Note { id: r.get(0)?, text: r.get(1)?, must: r.get::<_, i64>(2)? != 0, created: r.get(3)? }))?
            .collect()
    })
}

pub fn add_note(db: &Db, repo: &str, pr: i64, text: &str, must: bool) -> Result<String, String> {
    let id = new_id();
    db.exec("INSERT INTO pr_notes(id,repo,pr,text,must,created) VALUES(?1,?2,?3,?4,?5,?6)", params![id, repo, pr, text, must as i64, now()])?;
    Ok(id)
}

pub fn remove_note(db: &Db, id: &str) -> Result<(), String> {
    db.exec("DELETE FROM pr_notes WHERE id=?1", [id]).map(|_| ())
}

// -------- Agents and spend --------

/// Remember an agent as part of a review's tree, so its spend counts after it is removed.
pub fn add_member(db: &Db, review: &str, agent: &str, name: &str) -> Result<(), String> {
    db.exec("INSERT OR IGNORE INTO pr_review_agents(review,agent_id,name) VALUES(?1,?2,?3)", params![review, agent, name]).map(|_| ())
}

/// Every agent that ever worked on a review, as (id, name).
pub fn members(db: &Db, review: &str) -> Result<Vec<(String, String)>, String> {
    db.read(|c| c.prepare_cached("SELECT agent_id,name FROM pr_review_agents WHERE review=?1")?.query_map([review], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
}

/// Tokens one agent spent since `since`, from the gateway ledger (keyed by name or id).
pub fn agent_tokens(db: &Db, id: &str, name: &str, since: i64) -> Result<i64, String> {
    count(db, "SELECT COALESCE(SUM(tokens_in-MIN(tokens_cached,tokens_in)+MIN(tokens_cached,tokens_in)/10+tokens_out),0) FROM requests WHERE (agent_id=?1 OR agent_id=?2) AND ts>=?3", params![id, name, since])
}

/// What one agent spent since `since`: tokens, estimated dollars (None when nothing was
/// priced) and whether any of it ran on a subscription (included, not billed per token).
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Spend {
    pub tokens: i64,
    pub cost: Option<f64>,
    pub included: bool,
}

pub fn agent_spend(db: &Db, id: &str, name: &str, since: i64) -> Result<Spend, String> {
    db.read(|c| {
        c.query_row(
            "SELECT COALESCE(SUM(tokens_in-MIN(tokens_cached,tokens_in)+MIN(tokens_cached,tokens_in)/10+tokens_out),0), SUM(cost), COALESCE(MAX(billing='included'),0) FROM requests WHERE (agent_id=?1 OR agent_id=?2) AND ts>=?3",
            params![id, name, since],
            |r| Ok(Spend { tokens: r.get(0)?, cost: r.get(1)?, included: r.get::<_, i64>(2)? != 0 }),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_round_trip_with_typed_flags_and_parsed_json() {
        let db = Db::memory();
        let r = Review { id: "rv".into(), repo: "r".into(), origin: "o/r".into(), pr: 3, base: "b".into(), head: "h".into(), state: "running".into(), own: true, started: 5, coverage: json!({"checks":{"fetched":1,"total":2}}), errors: json!([]), ..Default::default() };
        insert(&db, &r).unwrap();
        let got = get(&db, "rv").unwrap();
        assert!(got.own && !got.auto);
        assert_eq!(got.coverage["checks"]["total"], 2);
        assert_eq!(got.verdict, "pending");
        assert_eq!(got.json()["own"], true);
        let id = insert_item(&db, "rv", &Item { key: "k".into(), kind: "risk".into(), title: "t".into(), human: false, required: true, ..Default::default() }).unwrap();
        insert_item(&db, "rv", &Item { key: "k".into(), kind: "risk".into(), title: "dup".into(), ..Default::default() }).unwrap();
        let items = items(&db, "rv").unwrap();
        assert_eq!(items.len(), 1, "a repeated key is ignored");
        assert_eq!((items[0].id.as_str(), items[0].status.as_str(), items[0].required, items[0].human), (id.as_str(), "open", true, false));
        let n = add_note(&db, "r", 3, "check upgrade", true).unwrap();
        assert!(notes(&db, "r", 3).unwrap()[0].must);
        remove_note(&db, &n).unwrap();
        assert!(notes(&db, "r", 3).unwrap().is_empty());
    }

    /// No `pr_*` table SQL outside the store (state moves live in state.rs).
    #[test]
    fn review_sql_lives_only_here() {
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
                if !name.ends_with(".rs") || ["store.rs", "state.rs", "schema.rs"].contains(&name.as_str()) || name.ends_with("_tests.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                let body = text.split("#[cfg(test)]").next().unwrap();
                for (i, line) in body.lines().enumerate() {
                    if ["pr_reviews", "pr_items", "pr_notes", "pr_review_agents"].iter().any(|t| line.contains(&format!("FROM {t}")) || line.contains(&format!("INTO {t}")) || line.contains(&format!("UPDATE {t}"))) {
                        bad.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "review SQL outside review/store.rs: {bad:?}");
    }
}
