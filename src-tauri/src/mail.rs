//! Agent mail: `mail_send` / `mail_read` between agents of one workspace or helper family,
//! and cross-repo with a `communicate` grant. Idle agents get their mail delivered.
use crate::ctx::Ctx;
use crate::db::now;
use serde_json::{json, Value};
use std::sync::Arc;

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    ctx.db.with(|c| c.execute_batch("CREATE TABLE IF NOT EXISTS mail_reads(message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,agent TEXT NOT NULL,read_at INTEGER NOT NULL,PRIMARY KEY(message_id,agent));"))
}

/// Root of an agent's helper family: follow parent_id to the top (bounded against cycles).
fn family_root(ctx: &Ctx, name: &str) -> Option<(String, Value)> {
    let mut row = ctx.db.query("SELECT id,parent_id,repo_id,strict FROM agents WHERE name=?1", [name]).ok()?.pop()?;
    let first = row.clone();
    for _ in 0..32 {
        let Some(p) = row["parent_id"].as_str().map(str::to_string) else { break };
        match ctx.db.query("SELECT id,parent_id,repo_id,strict FROM agents WHERE id=?1", [&p]).ok().and_then(|mut v| v.pop()) {
            Some(r) => row = r,
            None => break,
        }
    }
    Some((row["id"].as_str()?.to_string(), first))
}

/// Two agents in the same workspace and the same non-Strict helper family (same root lead).
/// Routed helpers can run on other models than their lead, yet still report to it and to siblings.
pub fn same_helper_family(ctx: &Ctx, a: &str, b: &str) -> bool {
    let (Some((ra, xa)), Some((rb, xb))) = (family_root(ctx, a), family_root(ctx, b)) else { return false };
    ra == rb
        && xa["repo_id"].is_string()
        && xa["repo_id"] == xb["repo_id"]
        && xa["strict"].as_i64() != Some(1)
        && xb["strict"].as_i64() != Some(1)
}

pub fn send(ctx: &Arc<Ctx>, from: &str, to: &str, body: &str) -> Result<Value, String> {
    if body.trim().is_empty() || to.trim().is_empty() {
        return Err("Recipient and message are required".into());
    }
    let mut text = body.to_owned();
    let mut findings = crate::guard::Findings::default();
    crate::guard::scan_text(&mut text, true, &mut findings);
    let cross_repo_allowed = if from != "you" && !matches!(to, "all" | "you") {
        let sender = ctx.db.query("SELECT id,repo_id,strict FROM agents WHERE name=?1", [from]).ok().and_then(|mut v| v.pop());
        let recip = ctx.db.query("SELECT id,repo_id,strict FROM agents WHERE name=?1", [to]).ok().and_then(|mut v| v.pop());
        match (sender, recip) {
            (Some(s), Some(r)) if s["strict"].as_i64() != Some(1) && r["strict"].as_i64() != Some(1) => {
                match (s["id"].as_str(), s["repo_id"].as_str(), r["repo_id"].as_str()) {
                    (Some(sid), Some(sr), Some(rr)) if sr != rr => crate::access::can_communicate(ctx, sid, rr),
                    _ => false,
                }
            }
            _ => false,
        }
    } else {
        false
    };
    // Routed helpers may run on other models than their family: let the family reach each other.
    let direct_ok = cross_repo_allowed || (from != "you" && same_helper_family(ctx, from, to));
    let msg=ctx.db.with(|c|{
        let tx = c.unchecked_transaction()?;
        tx.execute("INSERT INTO messages(from_agent,to_target,body,guard_findings,created_at) VALUES(?1,?2,?3,?4,?5)",rusqlite::params![from,to,text,json!(findings).to_string(),now()])?;
        let id = tx.last_insert_rowid();
        if direct_ok {
            tx.execute("INSERT INTO agent_mail_delivery SELECT ?1,a.id,a.repo_id,a.model_ref FROM agents a JOIN repos r ON r.id=a.repo_id WHERE a.name=?2 AND a.strict=0 AND ?2 NOT IN ('all','you')",rusqlite::params![id,to])?;
        } else {
            tx.execute("INSERT INTO agent_mail_delivery SELECT ?1,a.id,a.repo_id,a.model_ref FROM agents a JOIN repos r ON r.id=a.repo_id WHERE a.name=?2 AND ?2 NOT IN ('all','you') AND (?3='you' OR EXISTS(SELECT 1 FROM agents s WHERE s.name=?3 AND s.repo_id=a.repo_id AND s.model_ref=a.model_ref AND s.strict=a.strict))",rusqlite::params![id,to,from])?;
        }
        tx.commit()?; Ok(id)
    })?;
    let v = ctx
        .db
        .query("SELECT * FROM messages WHERE id=?1", [msg])?
        .remove(0);
    ctx.emit("mail:new", v.clone());
    ctx.notify("mail");
    // A report or a redirect reaches an idle agent's conversation without anyone polling.
    if let Some(agent) = ctx.db.query("SELECT agent_id FROM agent_mail_delivery WHERE message_id=?1", [msg])?.pop() {
        if let Some(id) = agent["agent_id"].as_str() {
            crate::agents::deliver_mail(ctx, id);
        }
    }
    Ok(v)
}
/// Unread mail an idle agent is told about on its own: from the person, from its lead, from
/// a helper it started, or an authorized cross-repo message (`communicate` grant). Mail between
/// unrelated same-repo peers stays in the inbox. Marks it read.
pub fn take_deliverable(ctx: &Arc<Ctx>, id: &str, name: &str) -> Result<Vec<Value>, String> {
    let rows = ctx.db.query("SELECT m.id,m.from_agent,m.body FROM agent_mail_delivery d JOIN agents a ON a.id=d.agent_id AND a.repo_id=d.repo_id AND a.model_ref=d.model_ref JOIN messages m ON m.id=d.message_id LEFT JOIN mail_reads r ON r.message_id=m.id AND r.agent=a.name LEFT JOIN agents s ON s.name=m.from_agent WHERE a.id=?1 AND r.read_at IS NULL AND (m.from_agent='you' OR s.id=a.parent_id OR s.parent_id=a.id OR (s.repo_id IS NOT NULL AND a.repo_id IS NOT NULL AND s.repo_id!=a.repo_id AND s.strict=0 AND a.strict=0)) ORDER BY m.id LIMIT 20", [id])?;
    finish_inbox(ctx, name, rows.clone(), true)?;
    Ok(rows)
}

pub fn agent_inbox(ctx: &Arc<Ctx>, id: &str, name: &str, unread: bool) -> Result<Value,String> {
    let rows = ctx.db.query("SELECT m.*,r.read_at AS recipient_read_at FROM agent_mail_delivery d JOIN agents a ON a.id=d.agent_id AND a.repo_id=d.repo_id AND a.model_ref=d.model_ref JOIN messages m ON m.id=d.message_id LEFT JOIN mail_reads r ON r.message_id=m.id AND r.agent=a.name WHERE a.id=?1 AND (?2=0 OR r.read_at IS NULL) ORDER BY m.id DESC LIMIT 100", rusqlite::params![id,unread])?;
    finish_inbox(ctx,name,rows,true)
}

fn finish_inbox(ctx: &Arc<Ctx>,agent: &str,rows: Vec<Value>,mark_read: bool) -> Result<Value,String> {
    if mark_read {
        ctx.db.with(|c| {
            let tx = c.unchecked_transaction()?;
            for r in &rows {
                tx.execute(
                    "INSERT OR IGNORE INTO mail_reads(message_id,agent,read_at) VALUES(?1,?2,?3)",
                    rusqlite::params![r["id"].as_i64(), agent, now()],
                )?;
            }
            tx.commit()
        })?;
    }
    Ok(json!(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mail_is_redacted_delivered_and_marked_read() {
        let c = Ctx::test();
        init(&c).unwrap();
        c.db.exec("INSERT INTO repos(id,name,path,added_at) VALUES('r1','r1','/tmp/philium-mail-r1',0)", []).unwrap();
        for (id, name) in [("a1", "alice"), ("a2", "bob")] {
            c.db.exec("INSERT INTO agents(id,name,model_ref,repo_id,created_at,last_active_at) VALUES(?1,?2,'p/m','r1',0,0)", [id, name]).unwrap();
        }
        let secret = "sk-ant-abcdefghijklmnopqrstuvwxyz1234567890";
        let msg = send(&c, "alice", "bob", secret).unwrap();
        assert!(!msg["body"].as_str().unwrap().contains(secret));
        assert_ne!(msg["guard_findings"], "{}");
        assert_eq!(agent_inbox(&c, "a2", "bob", true).unwrap().as_array().unwrap().len(), 1);
        assert!(agent_inbox(&c, "a2", "bob", true).unwrap().as_array().unwrap().is_empty());
        assert!(send(&c, "alice", "", "x").is_err());
        assert!(send(&c, "alice", "bob", " ").is_err());
    }
}
