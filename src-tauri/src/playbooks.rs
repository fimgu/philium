//! Playbooks: one written standard per job (commit, open_pr, review_pr, ...), with user and
//! repo overrides, plus the bundled review policy and grill-me prompt.
//! RPC: playbooks.list, playbooks.get, playbooks.set, playbooks.reset.
use crate::ctx::LockExt;
use crate::ctx::Ctx;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};
pub const JOBS: [&str; 7] = [
    "commit",
    "open_pr",
    "test_pr",
    "review_pr",
    "docs",
    "release",
    "teardown",
];

pub(crate) const REVIEW_POLICY: &str = include_str!("../playbooks/review_pr.md");
pub(crate) const GRILL_ME: &str = include_str!("../playbooks/grill_me.md");

/// Grill-me mode: per-agent setting `grill_me.agent.<id>` overrides per-repo `grill_me.repo.<id>`.
/// Values "1"/"on"/"true" enable, anything else disables. Default off.
pub(crate) fn grill_me_enabled(ctx: &crate::ctx::Ctx, agent_id: &str, repo_id: Option<&str>) -> bool {
    let on = |v: String| matches!(v.trim(), "1" | "on" | "true");
    let agent = ctx.setting(&format!("grill_me.agent.{agent_id}"), "");
    if !agent.is_empty() {
        return on(agent);
    }
    repo_id.map(|r| on(ctx.setting(&format!("grill_me.repo.{r}"), ""))).unwrap_or(false)
}
pub(crate) fn review_policy_digest() -> String {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST
        .get_or_init(|| {
            use sha2::{Digest, Sha256};
            Sha256::digest(REVIEW_POLICY.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        })
        .clone()
}
fn builtin(job: &str) -> Result<&'static str, String> {
    builtin_opt(job).ok_or_else(|| "Unknown playbook job".into())
}
fn builtin_opt(job: &str) -> Option<&'static str> {
    Some(match job {
        "commit" => include_str!("../playbooks/commit.md"),
        "open_pr" => include_str!("../playbooks/open_pr.md"),
        "test_pr" => include_str!("../playbooks/test_pr.md"),
        "review_pr" => REVIEW_POLICY,
        "docs" => include_str!("../playbooks/docs.md"),
        "release" => include_str!("../playbooks/release.md"),
        "teardown" => include_str!("../playbooks/teardown.md"),
        _ => return None,
    })
}
/// Custom playbook names: lowercase letters, digits and underscores, starting with a letter.
fn valid_custom_job(job: &str) -> Result<(), String> {
    let ok = (2..=40).contains(&job.len())
        && job.starts_with(|c: char| c.is_ascii_lowercase())
        && job.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if ok { Ok(()) } else { Err("Playbook names use 2-40 lowercase letters, digits or underscores and start with a letter".into()) }
}
fn custom_jobs(ctx: &Arc<Ctx>) -> Vec<String> {
    ctx.db
        .query("SELECT substr(k,10) AS job FROM kv WHERE k LIKE 'playbook.%' ORDER BY k", [])
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| r["job"].as_str().map(str::to_string))
        .filter(|j| builtin_opt(j).is_none() && valid_custom_job(j).is_ok())
        .collect()
}
fn parse(job: &str, body: &str, source: &str) -> Result<Value, String> {
    let mut lines = body.lines();
    if lines.next() != Some("---") {
        return Err("Playbook requires front matter".into());
    }
    let mut checks = vec![];
    let mut declared = None;
    let mut closed = false;
    for line in lines.by_ref() {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        if let Some(v) = line.strip_prefix("job:") {
            declared = Some(v.trim().to_string())
        }
        if let Some(v) = line.strip_prefix("checks:") {
            let v = v.trim();
            if !v.starts_with('[') || !v.ends_with(']') {
                return Err("checks must be a bracketed list".into());
            }
            checks = v[1..v.len() - 1]
                .split(',')
                .map(|s| s.trim().trim_matches(|c| c == '\'' || c == '"').to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    if !closed || declared.as_deref() != Some(job) {
        return Err("Playbook job must match its name".into());
    }
    let steps: Vec<_> = lines
        .filter_map(|l| {
            let (n, s) = l.trim().split_once('.')?;
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
                Some(s.trim().to_string())
            } else {
                None
            }
        })
        .collect();
    if steps.is_empty() {
        return Err("Playbook requires numbered steps".into());
    }
    Ok(json!({"job":job,"steps":steps,"checks":checks,"body":body,"source":source}))
}

type RepoPlaybookCache = HashMap<PathBuf, ((Option<SystemTime>, u64), Value)>;
static REPO_PLAYBOOK_CACHE: OnceLock<Mutex<RepoPlaybookCache>> = OnceLock::new();
static BUILTIN_PLAYBOOK_CACHE: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();

fn cached_builtin_playbook(job: &str, default: &str) -> Result<Value, String> {
    let cache = BUILTIN_PLAYBOOK_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = cache.lk().get(job).cloned() {
        return Ok(v);
    }
    let mut p = parse(job, default, "builtin")?;
    if job == "review_pr" {
        p["policy_sha256"] = json!(review_policy_digest());
    }
    cache.lk().insert(job.to_string(), p.clone());
    Ok(p)
}

pub fn playbook(ctx: &Arc<Ctx>, job: &str, repo_path: Option<&Path>) -> Result<Value, String> {
    let Some(default) = builtin_opt(job) else {
        valid_custom_job(job)?;
        if let Some(repo) = repo_path {
            let p = repo.join(".philium/playbooks").join(format!("{job}.md"));
            if let Ok(body) = std::fs::read_to_string(&p) {
                return parse(job, &body, "repo");
            }
        }
        return match ctx.db.kv_get(&format!("playbook.{job}")) {
            Some(body) => parse(job, &body, "user"),
            None => Err("Unknown playbook job".into()),
        };
    };
    if job == "review_pr" {
        return cached_builtin_playbook(job, default);
    }
    if let Some(repo) = repo_path {
        let p = repo.join(".philium/playbooks").join(format!("{job}.md"));
        match std::fs::metadata(&p) {
            Ok(md) => {
                let stamp = (md.modified().ok(), md.len());
                let cache = REPO_PLAYBOOK_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
                if let Some((cached_stamp, cached_val)) = cache.lk().get(&p) {
                    if *cached_stamp == stamp {
                        return Ok(cached_val.clone());
                    }
                }
                let body = std::fs::read_to_string(&p).map_err(|e| e.to_string())?;
                let parsed = parse(job, &body, "repo")?;
                cache.lk().insert(p, (stamp, parsed.clone()));
                return Ok(parsed);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    if let Some(body) = ctx.db.kv_get(&format!("playbook.{job}")) {
        return parse(job, &body, "user");
    }
    cached_builtin_playbook(job, default)
}
fn s<'a>(v: &'a Value, k: &str) -> Result<&'a str, String> {
    v[k].as_str().ok_or(format!("Missing {k}"))
}
pub async fn call(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    match method {
        "list" => {
            let mut all = JOBS.iter().map(|j| playbook(ctx, j, None)).collect::<Result<Vec<_>, _>>()?;
            all.extend(custom_jobs(ctx).iter().filter_map(|j| playbook(ctx, j, None).ok()));
            Ok(json!(all))
        }
        "get" => playbook(ctx, s(&args, "job")?, None),
        "set" => {
            let job = s(&args, "job")?;
            if job == "review_pr" { return Err("The bundled review policy cannot be replaced by a playbook override".into()); }
            if builtin_opt(job).is_none() { valid_custom_job(job)?; }
            let body = s(&args, "body")?;
            let v = parse(job, body, "user")?;
            ctx.db.kv_set(&format!("playbook.{job}"), body)?;
            Ok(v)
        }
        "reset" => {
            let job = s(&args, "job")?;
            if builtin_opt(job).is_none() {
                valid_custom_job(job)?;
                ctx.db.exec("DELETE FROM kv WHERE k=?1", [format!("playbook.{job}")])?;
                    return Ok(json!({"job": job, "deleted": true}));
            }
            builtin(job)?;
            ctx.db
                .exec("DELETE FROM kv WHERE k=?1", [format!("playbook.{job}")])?;
            playbook(ctx, job, None)
        }
        _ => Err(format!("Unknown playbooks method: {method}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ctx() -> Arc<Ctx> {
        Ctx::test()
    }
    #[test]
    fn custom_playbooks_create_list_delete() {
        let c = ctx();
        let handle = |c: &Arc<Ctx>, m: &str, a: Value| tauri::async_runtime::block_on(call(c, m, a));
        let body = "---\njob: deploy_staging\nchecks: [no_secrets]\n---\n# Deploy\n1. Ship it.\n";
        assert!(handle(&c, "set", json!({"job": "Bad Name", "body": body})).is_err());
        assert!(handle(&c, "get", json!({"job": "deploy_staging"})).is_err());
        assert_eq!(handle(&c, "set", json!({"job": "deploy_staging", "body": body})).unwrap()["source"], "user");
        let list = handle(&c, "list", json!({})).unwrap();
        assert!(list.as_array().unwrap().iter().any(|p| p["job"] == "deploy_staging"));
        assert_eq!(list.as_array().unwrap().len(), JOBS.len() + 1);
        handle(&c, "reset", json!({"job": "deploy_staging"})).unwrap();
        assert!(handle(&c, "get", json!({"job": "deploy_staging"})).is_err());
        assert!(handle(&c, "set", json!({"job": "review_pr", "body": body})).is_err());
    }
    #[test]
    fn playbook_resolution_and_validation() {
        let c = ctx();
        for job in JOBS {
            let p = playbook(&c, job, None).unwrap();
            assert_eq!(p["source"], "builtin");
            assert!(!p["steps"].as_array().unwrap().is_empty());
        }
        let body = "---\njob: commit\nchecks: [no_coauthor]\n---\n# Commit\n1. Personal step.\n";
        c.db.kv_set("playbook.commit", body).unwrap();
        assert_eq!(playbook(&c, "commit", None).unwrap()["source"], "user");
        let repo = c.root.join("repo");
        std::fs::create_dir_all(repo.join(".philium/playbooks")).unwrap();
        let weaker = body.replace("commit", "review_pr");
        c.db.kv_set("playbook.review_pr", &weaker).unwrap();
        std::fs::write(repo.join(".philium/playbooks/review_pr.md"), &weaker).unwrap();
        let rubric = playbook(&c, "review_pr", Some(&repo)).unwrap();
        assert_eq!(rubric["body"], REVIEW_POLICY);
        assert_eq!(rubric["policy_sha256"], review_policy_digest());
        std::fs::write(
            repo.join(".philium/playbooks/commit.md"),
            body.replace("Personal", "Repo"),
        )
        .unwrap();
        assert_eq!(
            playbook(&c, "commit", Some(&repo)).unwrap()["source"],
            "repo"
        );
        assert_eq!(
            playbook(&c, "commit", Some(&repo)).unwrap()["steps"][0],
            "Repo step."
        );
        assert!(playbook(&c, "../secret", Some(&repo)).is_err());
        assert!(parse("commit", "bad", "user").is_err());
        assert!(parse("docs", body, "user").is_err());
        assert!(parse("commit", "---\njob: commit\n---\nno steps", "user").is_err());
    }
}
