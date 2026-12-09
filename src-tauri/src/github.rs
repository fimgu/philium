//! GitHub access through the person's own GitHub CLI sign-ins.
//!
//! Philium keeps no GitHub token of its own. It asks the CLI for the account chosen for each
//! repository when it needs one.
//!
//! rpc `github.*` (all take `repo_id`): `connection`, `accounts`, `connect {login}`,
//! `disconnect`. Event: `github:connection {origin}`.
use crate::ctx::{arg_str, Ctx};
use serde_json::{json, Value};
use std::{path::Path, process::Stdio, time::Duration};

fn slug(s: &str) -> Result<String, String> {
    let parts: Vec<_> = s.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|p| {
            p.is_empty()
                || p.len() > 100
                || p.starts_with('.')
                || !p
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_ .".contains(&b) && b != b' ')
        })
    {
        return Err("Invalid GitHub repository identity".into());
    }
    Ok(s.to_ascii_lowercase())
}
fn origin(s: &str) -> Result<String, String> {
    let r = [
        "https://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
    ]
    .iter()
    .find_map(|p| s.strip_prefix(p))
    .ok_or("Select a checkout with a GitHub origin")?
    .trim_end_matches('/');
    slug(r.strip_suffix(".git").unwrap_or(r))
}
/// GitHub through the GitHub CLI's own sign-in on this Mac, once the person has connected it.
/// Philium keeps no token: it asks the CLI when it needs one, and remembers only which signed-in
/// account reads which origin.
const GH_LOGINS: &str = "origin:github-cli";
fn gh_exe() -> Option<&'static str> {
    ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"].into_iter().find(|p| Path::new(p).is_file())
}
/// Use the person's CLI sign-ins, never ambient tokens or a worktree's GitHub settings.
fn github_command(exe: &str, args: &[&str]) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(exe);
    c.current_dir("/").args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    for k in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "GH_CONFIG_DIR", "GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN", "GH_REPO", "GH_DEBUG", "GH_FORCE_TTY"] {
        c.env_remove(k);
    }
    c.env("GH_PROMPT_DISABLED", "1").env("GH_HOST", "github.com").env("NO_COLOR", "1");
    c
}
async fn gh(args: &[&str]) -> Option<(bool, String, String)> {
    let out = tokio::time::timeout(Duration::from_secs(8), github_command(gh_exe()?, args).output()).await.ok()?.ok()?;
    Some((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned()))
}
/// The account chosen for this origin, or None. Failure to load the chosen account must not
/// become an anonymous or ambient read.
pub(crate) async fn github_read_token(origin: &str) -> Result<Option<String>, String> {
    match selected_login(origin) {
        Some(login) => account_token(&login).await.map(Some),
        None => Ok(None),
    }
}

pub(crate) async fn github_cli_read_token(origin: &str) -> Result<String, String> {
    github_read_token(origin).await?.ok_or_else(||
        format!("Choose a GitHub account for {origin} in Repositories to use the GitHub CLI."))
}

pub(crate) async fn github_write_token(origin: &str, expected: &str) -> Result<String, String> {
    let login = require_login(origin)?;
    if !login.eq_ignore_ascii_case(expected) {
        return Err("The repository's GitHub account changed. Reload and try again.".into());
    }
    let token = account_token(&login).await?;
    verify_github_login(&login, &token).await?;
    if !selected_login(origin).is_some_and(|current| current.eq_ignore_ascii_case(expected)) {
        return Err("The repository's GitHub account changed. Reload and try again.".into());
    }
    Ok(token)
}

async fn verify_github_login(login: &str, token: &str) -> Result<(), String> {
    let identity = run_github(&["api", "user"], None, Some(token), 15).await
        .map_err(|_| format!("Could not verify GitHub account @{login}. Check your sign-in and try again."))?;
    let identity: Value = serde_json::from_str(&identity).map_err(|_| "Invalid GitHub account response")?;
    if !identity["login"].as_str().is_some_and(|actual| actual.eq_ignore_ascii_case(login)) {
        return Err(format!("The GitHub CLI did not authenticate as @{login}. Check the account's sign-in."));
    }
    Ok(())
}

pub(crate) async fn run_github(args: &[&str], input: Option<&str>, token: Option<&str>, secs: u64) -> Result<String, String> {
    let exe = gh_exe().ok_or("Install the GitHub CLI (gh) and run `gh auth login --hostname github.com`.")?;
    run_github_at(exe, args, input, token, secs).await
}

pub(crate) async fn run_github_at(exe: &str, args: &[&str], input: Option<&str>, token: Option<&str>, secs: u64) -> Result<String, String> {
    use tokio::io::AsyncWriteExt;
    let token = token.filter(|t| !t.trim().is_empty()).ok_or("No GitHub credential was supplied")?;
    let mut c = github_command(exe, args);
    if input.is_some() { c.stdin(Stdio::piped()); }
    c.env("GH_TOKEN", token);
    let mut child = c.spawn().map_err(|_| "Could not start the GitHub CLI")?;
    let stdin = child.stdin.take();
    let send = async {
        if let (Some(text), Some(mut w)) = (input, stdin) {
            w.write_all(text.as_bytes()).await.map_err(|_| "Could not send the request to the GitHub CLI")?;
        }
        Ok::<(), &str>(())
    };
    let wait = async { child.wait_with_output().await.map_err(|_| "The GitHub CLI failed") };
    let (_, out) = tokio::time::timeout(Duration::from_secs(secs), async { tokio::try_join!(send, wait) })
        .await
        .map_err(|_| "The GitHub CLI timed out")??;
    if !out.status.success() {
        let why: String = String::from_utf8_lossy(&out.stderr).trim().chars().take(400).collect();
        let body: String = String::from_utf8_lossy(&out.stdout).trim().chars().take(400).collect();
        return Err(format!("GitHub CLI: {} {}", why, body).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
/// The accounts the CLI is signed in to on github.com, the active one first as the CLI lists them.
fn gh_accounts(status: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in status.lines() {
        if let Some(rest) = line.split("Logged in to github.com account ").nth(1) {
            if let Some(name) = rest.split_whitespace().next().filter(|n| n.len() <= 39 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
                if !out.iter().any(|x| x == name) {
                    out.push(name.to_owned());
                }
            }
        }
    }
    out
}
async fn gh_token(login: &str) -> Option<String> {
    let (ok, stdout, _) = gh(&["auth", "token", "--hostname", "github.com", "--user", login]).await?;
    let token = stdout.trim().to_owned();
    if !ok || token.len() < 20 || token.len() > 300 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    Some(token)
}
fn gh_logins() -> serde_json::Map<String, Value> {
    crate::secrets::get(GH_LOGINS).and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}
pub(crate) fn selected_login(origin: &str) -> Option<String> {
    gh_logins().get(&origin.to_ascii_lowercase())?.as_str().map(str::to_owned)
}
fn account_required(origin: &str) -> String {
    format!("Choose a GitHub account for {origin} in Repositories before posting.")
}
pub(crate) fn require_login(origin: &str) -> Result<String, String> {
    selected_login(origin).ok_or_else(|| account_required(origin))
}
async fn account_token(login: &str) -> Result<String, String> {
    gh_token(login).await.ok_or_else(|| format!("GitHub account @{login} is unavailable. Sign in again with `gh auth login --hostname github.com` or change this repository's account."))
}
async fn list_accounts() -> Result<Vec<String>, String> {
    if gh_exe().is_none() {
        return Err("Install the GitHub CLI (gh) and run `gh auth login --hostname github.com`.".into());
    }
    let (_, out, err) = gh(&["auth", "status", "--hostname", "github.com"]).await.ok_or("The GitHub CLI did not answer")?;
    Ok(gh_accounts(&format!("{out}\n{err}")))
}
fn save_login(origin: &str, login: Option<&str>) -> Result<(), String> {
    static UPDATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = UPDATE.lock().map_err(|_| "Could not update GitHub accounts")?;
    let mut map = gh_logins();
    match login {
        Some(login) => { map.insert(origin.to_owned(), json!(login)); }
        None => { map.remove(origin); }
    }
    crate::secrets::set(GH_LOGINS, &Value::Object(map).to_string())
}
/// The `owner/name` a checkout's remote points at.
/// `owner/repo` and number from a pasted GitHub pull request link. Accepts what people paste:
/// with or without scheme or `www.`, trailing `/files`, query or fragment.
pub(crate) fn parse_pr_url(url: &str) -> Result<(String, i64), String> {
    const BAD: &str = "Paste a GitHub pull request link, like github.com/owner/repo/pull/123";
    let s = url.trim();
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let s = s.strip_prefix("www.").unwrap_or(s);
    let rest = s.strip_prefix("github.com/").ok_or(BAD)?;
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let mut parts = rest.split('/').filter(|p| !p.is_empty());
    let (Some(owner), Some(repo), Some("pull"), Some(n)) = (parts.next(), parts.next(), parts.next(), parts.next()) else { return Err(BAD.into()) };
    let pr = n.parse::<i64>().ok().filter(|v| *v > 0).ok_or("That link has no valid pull request number")?;
    Ok((format!("{owner}/{repo}"), pr))
}

pub(crate) fn origin_of(remote_url: &str) -> Result<String, String> {
    origin(remote_url)
}

/// Make a pull request's commits present in `dir`, fetching them read-only from GitHub with
/// the repository's account when they are missing. Only objects and one ref under
/// `refs/philium/pr/` are added: no branch, HEAD or working file changes.
pub async fn ensure_commits(dir: &Path, origin: &str, pr: i64, shas: &[&str]) -> Result<(), String> {
    let has = |s: &str| git(dir, &["cat-file", "-e", &format!("{s}^{{commit}}")], &[]).is_ok();
    let missing: Vec<&str> = shas.iter().copied().filter(|s| !has(s)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut env = vec![];
    if let Some(token) = github_read_token(origin).await? {
        use base64::Engine;
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
        env = vec![("GIT_CONFIG_COUNT", "1".to_string()), ("GIT_CONFIG_KEY_0", "http.extraHeader".to_string()), ("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {basic}"))];
    }
    let url = format!("https://github.com/{origin}.git");
    let mut args: Vec<String> = vec!["fetch".into(), "--quiet".into(), "--no-tags".into(), url, format!("+refs/pull/{pr}/head:refs/philium/pr/{pr}")];
    args.extend(missing.iter().map(|s| s.to_string()));
    let dir2 = dir.to_path_buf();
    tokio::task::spawn_blocking(move || git(&dir2, &args.iter().map(String::as_str).collect::<Vec<_>>(), &env))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("could not fetch #{pr} from GitHub: {e}"))?;
    for s in shas {
        if !has(s) {
            return Err(format!("{} is not on GitHub or not readable with this account", &s[..12]));
        }
    }
    Ok(())
}

fn git(dir: &Path, args: &[&str], env: &[(&str, String)]) -> Result<String, String> {
    let mut c = std::process::Command::new("git");
    c.arg("-C").arg(dir).args(["-c", "core.hooksPath=/dev/null"]).args(args).env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().map_err(|e| format!("git: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().chars().take(400).collect())
    }
}

pub async fn call(ctx: &Ctx, method: &str, a: Value) -> Result<Value, String> {
    let repo = arg_str(&a, "repo_id")?;
    let remote = crate::repos::get(&ctx.db, &repo)?;
    let o = origin(remote.as_ref().map(|r| r.remote()).unwrap_or(""))?;
    match method {
 "accounts" => Ok(json!({"accounts": list_accounts().await?})),
 "connect" => {
    let requested = arg_str(&a, "login")?;
    let accounts = list_accounts().await?;
    let login = accounts.iter().find(|login| login.eq_ignore_ascii_case(&requested))
        .ok_or("That GitHub account is not signed in. Run `gh auth login --hostname github.com` and reload accounts.")?;
    let token = account_token(login).await?;
    verify_github_login(login, &token).await?;
    let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8)).user_agent("Philium").build().map_err(|e| e.to_string())?;
    let response = client.get(format!("https://api.github.com/repos/{o}")).bearer_auth(&token).send().await
        .map_err(|_| "Could not reach GitHub to verify repository access. Try again.")?;
    if !response.status().is_success() {
        return Err(format!("@{login} could not access {o} (GitHub HTTP {}). Check repository permissions and organization SSO.", response.status().as_u16()));
    }
    save_login(&o, Some(login))?;
    ctx.log_event("origin_connected", None, &json!({"origin":"github.com","through":"github-cli"}));
    ctx.emit("github:connection", json!({"origin": o}));
    Ok(json!({"login":login,"origin":o}))
 }
 "disconnect" => {
    save_login(&o, None)?;
    ctx.emit("github:connection", json!({"origin": o}));
    Ok(json!({"login":null}))
 }
 "connection" => Ok(json!({"login":selected_login(&o),"origin":o})),
        _ => Err("Unknown github action".into()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_pasted_pull_request_links() {
        let ok = |u: &str| super::parse_pr_url(u).unwrap();
        let want = ("adaptive-scale/inventorize".to_string(), 5911);
        for u in [
            "github.com/adaptive-scale/inventorize/pull/5911",
            "https://github.com/adaptive-scale/inventorize/pull/5911",
            "http://www.github.com/adaptive-scale/inventorize/pull/5911/",
            " https://github.com/adaptive-scale/inventorize/pull/5911/files?w=1#diff ",
        ] {
            assert_eq!(ok(u), want, "{u}");
        }
        for u in ["", "github.com/a/b", "https://github.com/a/b/issues/3", "https://github.com/a/b/pull/x", "https://github.com/a/b/pull/0", "https://gitlab.com/a/b/pull/1", "https://github.com.evil.io/a/b/pull/1"] {
            assert!(super::parse_pr_url(u).is_err(), "{u}");
        }
    }

    use super::*;

    #[test]
    fn the_github_cli_accounts_are_read_from_its_status() {
        let status = "github.com\n  ✓ Logged in to github.com account first-one (keyring)\n  - Active account: true\n  - Token: gho_************\n\n  ✓ Logged in to github.com account second (keyring)\n  ✓ Logged in to github.com account first-one (keyring)\n";
        assert_eq!(gh_accounts(status), ["first-one", "second"]);
        assert!(gh_accounts("You are not logged into any GitHub hosts. To log in, run: gh auth login").is_empty());
        assert!(gh_accounts("Logged in to github.com account bad/name (keyring)").is_empty());
    }
}
