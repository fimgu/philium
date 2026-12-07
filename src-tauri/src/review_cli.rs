//! `philium review <restart|status> ...`: drive a PR review from a terminal.
//!
//! The window is the only way to start a review today, which means a review that died (a
//! restart, a provider outage) can only be restarted by someone with the app in front of them.
//! This runs the same backend calls against the same data folder, with no window.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

use crate::ctx::Ctx;
use crate::db::Db;
use crate::gateway::Gateway;
use crate::hal;

/// Usage text, also shown on error.
const USAGE: &str = "Usage:\n  \
    philium review status PR_URL            show the review of a pull request\n  \
    philium review restart PR_URL           start (or restart) the review of a pull request";

/// Run the review CLI. Returns the process exit code, or None when this is not a review command.
pub fn dispatch() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("review") {
        return None;
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("philium review: {e}");
            return Some(3);
        }
    };
    Some(rt.block_on(run(&args[1..])))
}

async fn run(args: &[String]) -> i32 {
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let Some(url) = args.get(1) else {
        eprintln!("{USAGE}");
        return 2;
    };
    if !matches!(cmd, "status" | "restart") {
        eprintln!("philium review: unknown command {cmd}\n\n{USAGE}");
        return 2;
    }
    let data_dir = match data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("philium review: {e}");
            return 3;
        }
    };
    let ctx = match open(&data_dir) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("philium review: {e}");
            return 3;
        }
    };
    let result = match cmd {
        "restart" => restart(&ctx, url).await,
        _ => status(&ctx, url).await,
    };
    match result {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()));
            0
        }
        Err(e) => {
            eprintln!("philium review: {e}");
            3
        }
    }
}

/// The data folder of the installed app. PHILIUM_DATA_DIR overrides it (previews, tests).
fn data_dir() -> Result<PathBuf, String> {
    if let Some(d) = std::env::var_os("PHILIUM_DATA_DIR") {
        if !d.is_empty() {
            return Ok(PathBuf::from(d));
        }
    }
    let home = std::env::var_os("HOME").ok_or("Could not find the home folder")?;
    Ok(PathBuf::from(home).join("Library").join("Application Support").join("app.philium"))
}

fn open(data_dir: &PathBuf) -> Result<Arc<Ctx>, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("data folder: {e}"))?;
    crate::secrets::init(data_dir);
    let db = Db::open(&data_dir.join("philium.db")).map_err(|e| format!("database: {e}"))?;
    let ctx = Ctx::new(db, data_dir.clone(), crate::philium_root(), Gateway::new(hal::random_token(), None), String::new());
    crate::workspace::init(&ctx)?;
    Ok(ctx)
}

/// The repository and pull request a GitHub URL points at, and the review Philium has for it.
fn resolve(ctx: &Arc<Ctx>, url: &str) -> Result<(String, i64, Option<Value>), String> {
    let (origin, pr) = parse_pr_url(url)?;
    let repos = ctx.db.query("SELECT id, remote_url FROM repos", [])?;
    let id = repos
        .into_iter()
        .find(|r| {
            r["remote_url"]
                .as_str()
                .is_some_and(|u| crate::release::release_intake::origin_of(u).is_ok_and(|o| o == origin))
        })
        .and_then(|r| r["id"].as_str().map(str::to_string))
        .ok_or(format!("{origin} is not a repository in Philium"))?;
    let mut rows = ctx.db.query("SELECT * FROM pr_reviews WHERE repo=?1 AND pr=?2 ORDER BY started DESC LIMIT 1", rusqlite::params![id, pr])?;
    let review = rows.pop().map(|r| {
        let mut v = r;
        for key in ["policy", "coverage", "errors"] {
            if let Some(text) = v[key].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()) {
                v[key] = text;
            }
        }
        v
    });
    Ok((id, pr, review))
}

/// `origin` and pull request number from a GitHub pull request URL.
fn parse_pr_url(url: &str) -> Result<(String, i64), String> {
    let rest = url
        .trim()
        .trim_start_matches("https://github.com/")
        .trim_start_matches("http://github.com/")
        .trim_start_matches("github.com/");
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let mut parts = rest.split('/').filter(|s| !s.is_empty());
    let owner = parts.next().ok_or("Not a pull request URL")?;
    let repo = parts.next().ok_or("Not a pull request URL")?;
    if parts.next() != Some("pull") {
        return Err("Not a pull request URL".into());
    }
    let pr: i64 = parts.next().and_then(|s| s.parse().ok()).ok_or("No pull request number in the URL")?;
    Ok((format!("{owner}/{repo}"), pr))
}

async fn status(ctx: &Arc<Ctx>, url: &str) -> Result<Value, String> {
    let (_, pr, review) = resolve(ctx, url)?;
    Ok(json!({"pr": pr, "review": review}))
}

async fn restart(ctx: &Arc<Ctx>, url: &str) -> Result<Value, String> {
    let (repo, pr, review) = resolve(ctx, url)?;
    match review.and_then(|r| r["id"].as_str().map(str::to_string)) {
        // The review exists: restart that one, so its previous results are carried over.
        Some(id) => crate::release::pr_review::call(ctx, "restart", json!({"id": id})).await,
        // No review yet: start one for this pull request.
        None => crate::release::pr_review::call(ctx, "start", json!({"repo_id": repo, "url": format!("https://github.com/{repo}/pull/{pr}")})).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pull_request_urls() {
        assert_eq!(parse_pr_url("https://github.com/adaptive-scale/inventorize/pull/5714").unwrap(), ("adaptive-scale/inventorize".to_string(), 5714));
        assert_eq!(parse_pr_url("https://github.com/a/b/pull/12/files").unwrap(), ("a/b".to_string(), 12));
        assert!(parse_pr_url("https://github.com/a/b").is_err());
        assert!(parse_pr_url("https://github.com/a/b/issues/3").is_err());
    }
}
