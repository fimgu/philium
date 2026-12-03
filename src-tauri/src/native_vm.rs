//! Throwaway macOS test machines for native E2E, so agents never wait for a person to set up a
//! runner. When an agent asks for a macOS lease and no registered runner is free, Philium clones a
//! golden VM (tart, Apple Virtualization), starts `runner.mjs` inside it, registers it as a runner
//! for that agent only, and deletes the whole VM when the lease ends. A fresh VM per lease is the
//! strongest reset there is.
//!
//! The golden VM is built once from the newest macOS base image the host can run, discovered at
//! runtime from Cirrus Labs' public image templates (nothing about versions is compiled in), and
//! is rebuilt by itself when a newer base is published or the setup script changes.
//!
//! Every VM Philium creates is recorded in `native_vms` and with the reaper; only recorded VMs are
//! ever stopped or deleted.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::ctx::Ctx;
use crate::db::{new_id, now};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS native_vms(name TEXT PRIMARY KEY, kind TEXT NOT NULL, agent TEXT, runner TEXT, golden TEXT,
  base TEXT, resource TEXT, state TEXT NOT NULL, detail TEXT, created INTEGER NOT NULL, destroyed INTEGER);
"#;

/// The runner and the one-time image setup ship inside Philium, so a VM always gets this build's runner.
const RUNNER_JS: &str = include_str!("../../scripts/native-runner/runner.mjs");
const SETUP_SH: &str = include_str!("native_vm_setup.sh");
/// runner.mjs's own default port; inside a private VM nothing else uses it.
const RUNNER_PORT: u16 = 7381;
/// Public templates that define Cirrus Labs' macOS base images (one `vanilla-<name>` per release).
const TEMPLATES_REPO: &str = "cirruslabs/macos-image-templates";
const IMAGE_REGISTRY: &str = "ghcr.io";
const IMAGE_ORG: &str = "cirruslabs";
const VM_PREFIX: &str = "phl-vm-";
const GOLDEN_PREFIX: &str = "phl-golden-";
const PREP_PREFIX: &str = "phl-prep-";
/// Apple's Virtualization framework runs at most two macOS guests at a time.
const APPLE_MACOS_GUEST_LIMIT: usize = 2;
const BASE_RECHECK_MS: i64 = 24 * 3600 * 1000;

static PREPARING: Mutex<Option<String>> = Mutex::new(None);
static PREP_ERROR: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn init_schema(ctx: &Ctx) -> Result<(), String> {
    ctx.db.with(|c| c.execute_batch(SCHEMA))?;
    // Windows VMs (`native_win`) share the table; mem_mb is what a running VM takes from the host.
    for sql in ["ALTER TABLE native_vms ADD COLUMN os TEXT NOT NULL DEFAULT 'macos'", "ALTER TABLE native_vms ADD COLUMN mem_mb INTEGER"] {
        let _ = ctx.db.with(|c| c.execute_batch(sql));
    }
    Ok(())
}

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    init_schema(ctx)?;
    // VMs left by a crash or a quit: anything not backing an active lease goes.
    let c = ctx.clone();
    let started = now();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        sweep(&c, started).await;
    });
    Ok(())
}

// ---------------------------------------------------------------- tools

fn which(prog: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.join(prog))
        .find(|p| p.is_file())
}

fn tart() -> Result<PathBuf, String> {
    which("tart").ok_or_else(|| "tart is not installed (it runs the macOS test VMs): brew install tart".to_string())
}

async fn tart_run(args: &[&str], input: Option<&[u8]>, timeout: Duration) -> Result<String, String> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = tokio::process::Command::new(tart()?);
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("tart: {e}"))?;
    if let (Some(data), Some(mut sin)) = (input, child.stdin.take()) {
        sin.write_all(data).await.map_err(|e| format!("tart stdin: {e}"))?;
        drop(sin);
    }
    let what = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| format!("tart {what} timed out after {}s", timeout.as_secs()))?
        .map_err(|e| format!("tart {what}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = format!("{}\n{}", stdout.trim(), err.trim()).trim().chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
        Err(format!("tart {what} failed: {tail}"))
    }
}

/// Host size, so VMs fit next to everything else on this machine.
pub(crate) fn host_mem_mb() -> u64 {
    std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
        .map(|b| b / (1024 * 1024))
        .unwrap_or(8192)
}

pub(crate) fn vm_size(host_mb: u64, host_cpus: usize) -> (usize, u64) {
    let cpus = (host_cpus / 3).max(2);
    let mem = (host_mb / 4).clamp(4096, 8192);
    (cpus, mem)
}

/// How many test VMs may run at once: a third of the host's memory, within Apple's guest limit.
pub(crate) fn vm_capacity(host_mb: u64, vm_mb: u64) -> usize {
    ((host_mb / 3 / vm_mb.max(1)) as usize).clamp(1, APPLE_MACOS_GUEST_LIMIT)
}

fn size(ctx: &Ctx) -> (usize, u64, usize) {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let host = host_mem_mb();
    let (c, m) = vm_size(host, cpus);
    let cap = ctx.setting("native.vm.max", "").parse::<usize>().ok().filter(|n| *n > 0).map(|n| n.min(APPLE_MACOS_GUEST_LIMIT)).unwrap_or_else(|| vm_capacity(host, m));
    (c, m, cap)
}

/// Whether this Mac can run test VMs, and why not.
pub fn availability(ctx: &Ctx) -> Result<(), String> {
    // Unit tests never start real VMs unless a test turns them on.
    let default = if cfg!(test) { "false" } else { "true" };
    if ctx.setting("native.vm.enabled", default) != "true" {
        return Err("Test VMs are turned off (setting native.vm.enabled)".into());
    }
    if !(cfg!(target_os = "macos") && cfg!(target_arch = "aarch64")) {
        return Err("macOS test VMs need Philium on an Apple silicon Mac".into());
    }
    tart().map(|_| ())
}

// ---------------------------------------------------------------- base image discovery

/// `UniversalMac_27.2_26B123_Restore.ipsw` → (27, "27.2").
pub(crate) fn ipsw_version(hcl: &str) -> Option<(u32, String)> {
    let re = regex::Regex::new(r#"from_ipsw\s*=\s*"[^"]*UniversalMac_(\d+)((?:\.\d+)*)_"#).ok()?;
    let c = re.captures(hcl)?;
    let major: u32 = c[1].parse().ok()?;
    Some((major, format!("{}{}", &c[1], &c[2])))
}

/// The newest release the host can run as a guest (a guest never newer than the host).
pub(crate) fn pick_release(mut releases: Vec<(String, u32, String)>, host_major: u32) -> Vec<(String, u32, String)> {
    releases.retain(|r| r.1 <= host_major);
    releases.sort_by(|a, b| b.1.cmp(&a.1));
    releases
}

fn host_major() -> u32 {
    std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).split('.').next().and_then(|s| s.trim().parse().ok()))
        .unwrap_or(0)
}

pub(crate) fn http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder().timeout(Duration::from_secs(20)).user_agent("philium").build().map_err(|e| e.to_string())
}

async fn registry_digest(repo: &str) -> Result<String, String> {
    let c = http()?;
    let tok: Value = c
        .get(format!("https://{IMAGE_REGISTRY}/token?scope=repository:{repo}:pull"))
        .send().await.map_err(|e| e.to_string())?
        .json().await.map_err(|e| e.to_string())?;
    let r = c
        .head(format!("https://{IMAGE_REGISTRY}/v2/{repo}/manifests/latest"))
        .bearer_auth(tok["token"].as_str().unwrap_or(""))
        .header("Accept", "application/vnd.oci.image.manifest.v1+json")
        .send().await.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("{repo}: {}", r.status()));
    }
    r.headers().get("docker-content-digest").and_then(|v| v.to_str().ok()).map(str::to_string).ok_or_else(|| format!("{repo}: no digest"))
}

async fn discover_base() -> Result<Value, String> {
    let c = http()?;
    let list: Vec<Value> = c
        .get(format!("https://api.github.com/repos/{TEMPLATES_REPO}/contents/templates"))
        .send().await.map_err(|e| e.to_string())?
        .json().await.map_err(|e| e.to_string())?;
    let mut releases = Vec::new();
    for f in list {
        let Some(file) = f["name"].as_str() else { continue };
        let Some(name) = file.strip_prefix("vanilla-").and_then(|s| s.strip_suffix(".pkr.hcl")) else { continue };
        let Some(url) = f["download_url"].as_str() else { continue };
        let Ok(text) = c.get(url).send().await.map_err(|e| e.to_string()) else { continue };
        if let Some((major, version)) = ipsw_version(&text.text().await.unwrap_or_default()) {
            releases.push((name.to_string(), major, version));
        }
    }
    let host = host_major();
    let mut errors = Vec::new();
    for (name, _, version) in pick_release(releases, host) {
        let repo = format!("{IMAGE_ORG}/macos-{name}-base");
        match registry_digest(&repo).await {
            Ok(d) => return Ok(json!({"reference": format!("{IMAGE_REGISTRY}/{repo}@{d}"), "digest": d, "release": name, "version": version, "checked": now()})),
            Err(e) => errors.push(e),
        }
    }
    Err(format!("No macOS base image found for this host (macOS {host}): {}", errors.join("; ")))
}

/// The base to build from: the person's own image if set, else the newest discovered one
/// (rechecked daily, the last known one when offline).
async fn base(ctx: &Ctx) -> Result<Value, String> {
    let own = ctx.setting("native.vm.macos_image", "");
    if !own.is_empty() {
        return Ok(json!({"reference": own, "digest": own, "release": "custom", "version": ""}));
    }
    let cached: Option<Value> = ctx.db.kv_get("native.vm.base").and_then(|s| serde_json::from_str(&s).ok());
    if let Some(c) = &cached {
        if now() - c["checked"].as_i64().unwrap_or(0) < BASE_RECHECK_MS {
            return Ok(c.clone());
        }
    }
    match discover_base().await {
        Ok(b) => {
            let _ = ctx.db.kv_set("native.vm.base", &b.to_string());
            Ok(b)
        }
        Err(e) => cached.ok_or(e),
    }
}

fn golden_name(base: &Value) -> String {
    let d = Sha256::digest(format!("{}\n{SETUP_SH}", base["digest"].as_str().unwrap_or("")).as_bytes());
    let h: String = d.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{GOLDEN_PREFIX}{}-{h}", base["release"].as_str().unwrap_or("macos"))
}

// ---------------------------------------------------------------- golden image

async fn local_vms() -> Result<Vec<String>, String> {
    let out = tart_run(&["list", "--source", "local", "--format", "json"], None, Duration::from_secs(30)).await?;
    let v: Vec<Value> = serde_json::from_str(&out).map_err(|e| format!("tart list: {e}"))?;
    Ok(v.into_iter().filter_map(|x| x["Name"].as_str().map(str::to_string)).collect())
}

fn set_phase(p: Option<String>) {
    if let Ok(mut g) = PREPARING.lock() {
        *g = p;
    }
}

/// The golden VM to clone. Built in the background the first time (and after a newer base or a
/// setup change); an older golden keeps serving leases meanwhile.
async fn golden(ctx: &Arc<Ctx>) -> Result<String, String> {
    let b = base(ctx).await?;
    let want = golden_name(&b);
    let local = local_vms().await?;
    if local.contains(&want) {
        return Ok(want);
    }
    start_prepare(ctx, b, want.clone());
    let older = ctx
        .db
        .query("SELECT name FROM native_vms WHERE os='macos' AND kind='golden' AND state='ready' ORDER BY created DESC", [])?
        .into_iter()
        .filter_map(|r| r["name"].as_str().map(str::to_string))
        .find(|n| local.contains(n));
    if let Some(o) = older {
        return Ok(o);
    }
    let phase = PREPARING.lock().ok().and_then(|g| g.clone());
    let err = PREP_ERROR.lock().ok().and_then(|g| g.clone());
    Err(match (phase, err) {
        (Some(p), _) => format!("Blocked for now: Philium is preparing the macOS test VM ({p}). This happens once; a first download of the base image can take a while. Call native_lease acquire again in a few minutes."),
        (None, Some(e)) => format!("Preparing the macOS test VM failed: {e}. Philium retries on the next acquire."),
        (None, None) => "Philium is preparing the macOS test VM. Call native_lease acquire again in a few minutes.".into(),
    })
}

fn start_prepare(ctx: &Arc<Ctx>, base: Value, want: String) {
    {
        let Ok(mut g) = PREPARING.lock() else { return };
        if g.is_some() {
            return;
        }
        *g = Some("starting".into());
    }
    let ctx = ctx.clone();
    tauri::async_runtime::spawn(async move {
        let r = prepare(&ctx, &base, &want).await;
        if let Ok(mut e) = PREP_ERROR.lock() {
            *e = r.as_ref().err().cloned();
        }
        match &r {
            Ok(()) => ctx.log_event("native:vm_golden_ready", None, &json!({"golden": want, "base": base["reference"]})),
            Err(e) => ctx.log_event("native:vm_golden_failed", None, &json!({"golden": want, "error": e})),
        }
        set_phase(None);
        ctx.emit("native:changed", json!({"vm": "golden"}));
    });
}

async fn prepare(ctx: &Arc<Ctx>, base: &Value, want: &str) -> Result<(), String> {
    let reference = base["reference"].as_str().ok_or("no base image")?;
    let prep = format!("{PREP_PREFIX}{}", &new_id()[..8]);
    record(ctx, &prep, "prep", None, Some(want), Some(reference))?;
    let r = async {
        set_phase(Some(format!("getting the macOS {} base image", base["version"].as_str().unwrap_or(""))));
        tart_run(&["clone", reference, &prep], None, Duration::from_secs(6 * 3600)).await?;
        let (cpus, mem, _) = size(ctx);
        tart_run(&["set", &prep, "--cpu", &cpus.to_string(), "--memory", &mem.to_string()], None, Duration::from_secs(60)).await?;
        set_phase(Some("booting it".into()));
        boot(ctx, &prep)?;
        wait_exec(&prep, Duration::from_secs(300)).await?;
        set_phase(Some("installing the runner and test permissions".into()));
        let out = tart_run(&["exec", "-i", &prep, "bash", "-s"], Some(SETUP_SH.as_bytes()), Duration::from_secs(1800)).await?;
        if !out.contains("PHILIUM_SETUP_OK") {
            return Err(format!("setup did not finish: {}", out.chars().rev().take(400).collect::<String>().chars().rev().collect::<String>()));
        }
        set_phase(Some("saving the image".into()));
        shutdown(&prep).await?;
        tart_run(&["rename", &prep, want], None, Duration::from_secs(60)).await?;
        Ok::<(), String>(())
    }
    .await;
    if let Err(e) = r {
        let _ = destroy(ctx, &prep).await;
        return Err(e);
    }
    ctx.db.exec("UPDATE native_vms SET name=?2, kind='golden', state='ready' WHERE name=?1", params![prep, want])?;
    // Older goldens: clones are independent copies, so they can go now. Philium names them, so
    // ones this database does not know (another data dir, a test) are found by name too.
    let mut old: Vec<String> = ctx.db.query("SELECT name FROM native_vms WHERE os='macos' AND kind='golden' AND state='ready' AND name!=?1", [want])?
        .into_iter().filter_map(|o| o["name"].as_str().map(str::to_string)).collect();
    old.extend(local_vms().await.unwrap_or_default().into_iter().filter(|n| n.starts_with(GOLDEN_PREFIX) && n != want));
    old.sort();
    old.dedup();
    for n in old {
        if ctx.db.query("SELECT name FROM native_vms WHERE name=?1", [&n])?.is_empty() {
            let _ = tart_run(&["delete", &n], None, Duration::from_secs(120)).await;
        } else {
            let _ = destroy(ctx, &n).await;
        }
    }
    Ok(())
}

/// Shut the guest down from inside so every write reaches the disk, then wait for the VM to stop.
async fn shutdown(name: &str) -> Result<(), String> {
    let _ = tart_run(&["exec", name, "sh", "-c", "sync; sudo -n shutdown -h now"], None, Duration::from_secs(60)).await;
    let end = std::time::Instant::now() + Duration::from_secs(300);
    while std::time::Instant::now() < end {
        let out = tart_run(&["list", "--format", "json"], None, Duration::from_secs(30)).await?;
        let stopped = serde_json::from_str::<Value>(&out)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .any(|v| v["Name"].as_str() == Some(name) && v["State"].as_str() == Some("stopped"));
        if stopped {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    tart_run(&["stop", name, "--timeout", "60"], None, Duration::from_secs(120)).await.map(|_| ())
}

/// `tart run` lives as long as the VM; it is detached so a Philium restart does not kill a lease.
fn boot(ctx: &Ctx, name: &str) -> Result<(), String> {
    let dir = ctx.data_dir.join("native").join("vm");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let log = std::fs::File::create(dir.join(format!("{name}.log"))).map_err(|e| e.to_string())?;
    let tart = tart()?;
    let mut cmd = match which("nice") {
        Some(n) => {
            let mut c = std::process::Command::new(n);
            c.arg("-n").arg("10").arg(tart);
            c
        }
        None => std::process::Command::new(tart),
    };
    cmd.args(["run", name, "--no-graphics"])
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("tart run: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

async fn wait_exec(name: &str, max: Duration) -> Result<(), String> {
    let end = std::time::Instant::now() + max;
    let mut last = String::new();
    while std::time::Instant::now() < end {
        match tart_run(&["exec", name, "true"], None, Duration::from_secs(15)).await {
            Ok(_) => return Ok(()),
            Err(e) => last = e,
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    Err(format!("{name} did not come up: {last}"))
}

fn record(ctx: &Ctx, name: &str, kind: &str, agent: Option<&str>, golden: Option<&str>, base: Option<&str>) -> Result<(), String> {
    ctx.db.exec(
        "INSERT INTO native_vms(name,kind,agent,golden,base,state,created) VALUES(?1,?2,?3,?4,?5,'starting',?6)",
        params![name, kind, agent, golden, base, now()],
    )?;
    Ok(())
}

// ---------------------------------------------------------------- per-lease VMs

/// A fresh macOS VM with a runner, registered for `agent` only. Returns the runner id.
pub async fn provision(ctx: &Arc<Ctx>, agent: &str, minutes: i64) -> Result<String, String> {
    availability(ctx)?;
    // First: while the image is being prepared, say so (the prep VM holds a slot meanwhile).
    let golden = golden(ctx).await?;
    let (cpus, mem, cap) = size(ctx);
    let busy = ctx.db.query("SELECT name,kind,agent FROM native_vms WHERE os='macos' AND state IN ('starting','running') AND kind IN ('lease','prep')", [])?;
    if busy.len() >= cap {
        if busy.iter().any(|r| r["kind"] == "prep") {
            return Err("Blocked for now: Philium is updating the macOS test VM image, which uses this Mac's VM slot. Call native_lease acquire again in a few minutes.".into());
        }
        let who: Vec<String> = busy.iter().filter_map(|r| r["agent"].as_str()).filter_map(|a| crate::agents::get_row(ctx, a)).filter_map(|r| r["name"].as_str().map(str::to_string)).collect();
        return Err(format!("Busy: all {cap} macOS test VM slot(s) on this Mac are in use{}. Try again when one is released.",
            if who.is_empty() { String::new() } else { format!(" (by {})", who.join(", ")) }));
    }
    budget_check(ctx, mem)?;
    let name = format!("{VM_PREFIX}{}", &new_id()[..10]);
    record(ctx, &name, "lease", Some(agent), Some(&golden), None)?;
    let res = crate::reaper::register(ctx, Some(agent), "native_vm", &name, json!({"golden": golden}));
    ctx.db.exec("UPDATE native_vms SET resource=?2 WHERE name=?1", params![name, res])?;
    match start_lease_vm(ctx, &name, &golden, cpus, mem, minutes).await {
        Ok(rid) => {
            ctx.db.exec("UPDATE native_vms SET runner=?2, state='running' WHERE name=?1", params![name, rid])?;
            ctx.log_event("native:vm_started", Some(agent), &json!({"vm": name, "golden": golden}));
            Ok(rid)
        }
        Err(e) => {
            let _ = destroy(ctx, &name).await;
            Err(format!("Could not start a macOS test VM: {e}"))
        }
    }
}

async fn start_lease_vm(ctx: &Arc<Ctx>, name: &str, golden: &str, cpus: usize, mem: u64, minutes: i64) -> Result<String, String> {
    tart_run(&["clone", golden, name], None, Duration::from_secs(600)).await?;
    tart_run(&["set", name, "--cpu", &cpus.to_string(), "--memory", &mem.to_string(), "--random-mac"], None, Duration::from_secs(60)).await?;
    boot(ctx, name)?;
    let ip = tart_run(&["ip", name, "--wait", "180"], None, Duration::from_secs(200)).await?.trim().to_string();
    ip.parse::<std::net::IpAddr>().map_err(|_| format!("tart ip gave `{ip}`"))?;
    wait_exec(name, Duration::from_secs(180)).await?;
    // This build's runner, a token only Philium knows, and a lease limit that matches the lease.
    let token = crate::hal::random_token() + &crate::hal::random_token();
    let token_sha: String = Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let cfg = json!({"listen": format!("0.0.0.0:{RUNNER_PORT}"), "token_sha256": token_sha, "reset_paths": crate::native_fixture::signin_reset_paths(),
        "installers": {}, "max_timeout_s": (minutes.max(5) * 60) + 600});
    tart_run(&["exec", "-i", name, "sh", "-c", "mkdir -p ~/phl && cat > ~/phl/runner.mjs"], Some(RUNNER_JS.as_bytes()), Duration::from_secs(60)).await?;
    tart_run(&["exec", "-i", name, "sh", "-c", "umask 077 && cat > ~/phl/runner.json"], Some(cfg.to_string().as_bytes()), Duration::from_secs(60)).await?;
    tart_run(&["exec", name, "sh", "-c", "mkdir -p ~/Library/LaunchAgents && cp ~/phl/app.philium.runner.plist ~/Library/LaunchAgents/ && launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/app.philium.runner.plist"], None, Duration::from_secs(60)).await?;
    let base_url = format!("http://{ip}:{RUNNER_PORT}");
    let end = std::time::Instant::now() + Duration::from_secs(120);
    let mut last = String::new();
    while std::time::Instant::now() < end {
        match crate::native::call(ctx, "runner_register", json!({"name": name, "base_url": base_url, "token": token})).await {
            Ok(r) if r["info"]["gui"]["session"] == true => return r["id"].as_str().map(str::to_string).ok_or_else(|| "runner registration returned no id".into()),
            Ok(r) => last = format!("no GUI session yet: {}", r["info"]["gui"]),
            Err(e) => last = e,
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    Err(format!("the runner in the VM did not become ready: {last}"))
}

/// Stop and delete a VM Philium recorded, and forget its runner. Unrecorded VMs are never touched.
pub async fn destroy(ctx: &Arc<Ctx>, name: &str) -> Result<Value, String> {
    let Some(row) = ctx.db.query("SELECT * FROM native_vms WHERE name=?1", [name])?.pop() else {
        return Err(format!("{name} is not a VM Philium created"));
    };
    if row["os"].as_str() == Some("windows") {
        return Box::pin(crate::native_win::destroy(ctx, name)).await;
    }
    if row["state"].as_str() == Some("destroyed") {
        return Ok(json!({"vm": name, "note": "already deleted"}));
    }
    let _ = tart_run(&["stop", name, "--timeout", "10"], None, Duration::from_secs(60)).await;
    let del = tart_run(&["delete", name], None, Duration::from_secs(120)).await;
    let gone = match &del {
        Ok(_) => true,
        Err(_) => !local_vms().await.map(|l| l.contains(&name.to_string())).unwrap_or(false),
    };
    if !gone {
        let e = del.err().unwrap_or_default();
        ctx.db.exec("UPDATE native_vms SET detail=?2 WHERE name=?1", params![name, e])?;
        return Err(e);
    }
    if let Some(rid) = row["runner"].as_str() {
        crate::native::forget_runner(ctx, rid);
    }
    ctx.db.exec("UPDATE native_vms SET state='destroyed', destroyed=?2 WHERE name=?1", params![name, now()])?;
    if let Some(res) = row["resource"].as_str() {
        crate::reaper::release(ctx, res);
    }
    ctx.emit("native:changed", json!({"vm": name}));
    Ok(json!({"vm": name, "deleted": true}))
}

/// The VM behind a runner, if Philium created it for leases.
pub fn vm_of_runner(ctx: &Ctx, runner: &str) -> Option<String> {
    ctx.db
        .query("SELECT name FROM native_vms WHERE runner=?1 AND kind='lease' AND state!='destroyed'", [runner])
        .ok()?
        .pop()
        .and_then(|r| r["name"].as_str().map(str::to_string))
}

/// The agent a Philium-made VM's runner belongs to (other agents never lease it).
pub fn vm_owner(ctx: &Ctx, runner: &str) -> Option<String> {
    ctx.db
        .query("SELECT agent FROM native_vms WHERE runner=?1 AND kind='lease' AND state!='destroyed'", [runner])
        .ok()?
        .pop()
        .and_then(|r| r["agent"].as_str().map(str::to_string))
}

/// Blocking teardown for the reaper.
pub fn destroy_blocking(ctx: &Arc<Ctx>, name: &str) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    let c = ctx.clone();
    let n = name.to_string();
    std::thread::spawn(move || rt.block_on(destroy(&c, &n)))
        .join()
        .map_err(|_| "VM teardown panicked".to_string())?
        .map(|_| ())
}

async fn sweep(ctx: &Arc<Ctx>, started: i64) {
    // Only VMs from before this start: one being provisioned right now has no lease yet.
    let Ok(rows) = ctx.db.query(
        "SELECT v.name FROM native_vms v WHERE v.os='macos' AND v.state!='destroyed' AND v.kind IN ('lease','prep') AND v.created < ?1
         AND NOT EXISTS(SELECT 1 FROM native_leases l WHERE l.runner=v.runner AND l.state IN ('active','acquiring'))",
        [started],
    ) else { return };
    for r in rows {
        if let Some(n) = r["name"].as_str() {
            if PREPARING.lock().map(|g| g.is_some()).unwrap_or(false) && n.starts_with(PREP_PREFIX) {
                continue;
            }
            let _ = destroy(ctx, n).await;
        }
    }
}

pub fn status(ctx: &Ctx) -> Value {
    let avail = availability(ctx);
    let (cpus, mem, cap) = size(ctx);
    let vms = ctx.db.query("SELECT name,kind,agent,state,created FROM native_vms WHERE os='macos' AND state!='destroyed' ORDER BY created", []).unwrap_or_default();
    json!({
        "available": avail.is_ok(), "detail": avail.err(),
        "preparing": PREPARING.lock().ok().and_then(|g| g.clone()),
        "last_error": PREP_ERROR.lock().ok().and_then(|g| g.clone()),
        "base": ctx.db.kv_get("native.vm.base").and_then(|s| serde_json::from_str::<Value>(&s).ok()),
        "size": {"cpus": cpus, "memory_mb": mem, "max_running": cap},
        "vms": vms,
    })
}

/// Memory all of Philium's test VMs (macOS and Windows together) may take: half the host unless
/// set, so the person's own work and the agents keep the rest.
pub(crate) fn vm_budget_mb(ctx: &Ctx) -> u64 {
    ctx.setting("native.vm.memory_mb", "").parse::<u64>().ok().filter(|n| *n > 0).unwrap_or_else(|| host_mem_mb() / 2)
}

/// Whether one more VM needing `need_mb` fits next to the ones already running.
pub(crate) fn budget_check(ctx: &Ctx, need_mb: u64) -> Result<(), String> {
    let (_, mac_mem, _) = size(ctx);
    let rows = ctx.db.query(
        "SELECT name,os,agent,COALESCE(mem_mb,?1) AS mem FROM native_vms WHERE state IN ('starting','running') AND kind IN ('lease','prep')",
        [mac_mem as i64],
    )?;
    let used: u64 = rows.iter().filter_map(|r| r["mem"].as_i64()).map(|m| m.max(0) as u64).sum();
    let budget = vm_budget_mb(ctx);
    if used + need_mb <= budget {
        return Ok(());
    }
    let what: Vec<String> = rows.iter().map(|r| format!("{} {}", r["os"].as_str().unwrap_or(""), r["name"].as_str().unwrap_or(""))).collect();
    Err(format!("Busy: test VMs on this Mac already use {used} of {budget} MB ({}), and this one needs {need_mb} MB. Try again when one is released (the limit is the setting native.vm.memory_mb).", what.join(", ")))
}

/// Operator: build (or rebuild) the golden image now instead of on the first lease.
pub async fn prepare_now(ctx: &Arc<Ctx>) -> Result<Value, String> {
    availability(ctx)?;
    match golden(ctx).await {
        Ok(g) => Ok(json!({"golden": g, "ready": true})),
        Err(e) => Ok(json!({"ready": false, "detail": e})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_release_from_a_template() {
        let hcl = "source \"tart-cli\" \"tart\" {\n  from_ipsw    = \"https://x/UniversalMac_27.2_26B123_Restore.ipsw\"\n}";
        assert_eq!(ipsw_version(hcl), Some((27, "27.2".into())));
        assert_eq!(ipsw_version("from_ipsw = \"latest\""), None);
    }

    #[test]
    fn picks_the_newest_release_the_host_can_run() {
        let r = vec![("a".to_string(), 15, "15.0".to_string()), ("c".into(), 27, "27.2".into()), ("b".into(), 26, "26.1".into())];
        let p = pick_release(r.clone(), 26);
        assert_eq!(p.first().map(|x| x.0.as_str()), Some("b"));
        assert_eq!(pick_release(r, 27)[0].0, "c");
    }

    #[test]
    fn sizes_vms_from_the_host() {
        assert_eq!(vm_size(16384, 10), (3, 4096));
        assert_eq!(vm_size(65536, 16), (5, 8192));
        assert_eq!(vm_capacity(16384, 4096), 1);
        assert_eq!(vm_capacity(65536, 8192), 2);
    }

    #[test]
    fn macos_and_windows_vms_share_one_memory_budget() {
        let ctx = Ctx::test();
        init_schema(&ctx).unwrap();
        ctx.db.kv_set("setting.native.vm.memory_mb", "9000").unwrap();
        assert!(budget_check(&ctx, 5000).is_ok());
        ctx.db.exec("INSERT INTO native_vms(name,kind,state,created,os,mem_mb) VALUES('phl-wvm-a','lease','running',1,'windows',5000)", []).unwrap();
        let e = budget_check(&ctx, 4096).unwrap_err();
        assert!(e.contains("5000 of 9000") && e.contains("windows phl-wvm-a"), "{e}");
        ctx.db.exec("UPDATE native_vms SET state='destroyed'", []).unwrap();
        assert!(budget_check(&ctx, 4096).is_ok());
    }

    #[test]
    fn golden_names_change_with_the_base_and_setup() {
        let a = golden_name(&json!({"digest": "sha256:1", "release": "x"}));
        let b = golden_name(&json!({"digest": "sha256:2", "release": "x"}));
        assert!(a.starts_with(GOLDEN_PREFIX) && a != b);
    }

    #[tokio::test]
    async fn never_deletes_a_vm_it_did_not_record() {
        let ctx = Ctx::test();
        ctx.db.with(|c| c.execute_batch(SCHEMA)).unwrap();
        let e = destroy(&ctx, "someone-elses-vm").await.unwrap_err();
        assert!(e.contains("not a VM Philium created"), "{e}");
    }
}
