//! Throwaway Windows test machines for native E2E, the Windows half of `native_vm`. When an agent
//! asks for a Windows lease and no registered runner is free, Philium starts a fresh Windows VM on
//! this Mac, runs `runner.mjs` in its desktop session, registers it for that agent only, and
//! deletes the whole VM when the lease ends.
//!
//! Windows runs under QEMU/KVM in a container (the dockur Windows image, which installs Windows
//! unattended from Microsoft's own media) inside a Philium-owned colima VM with nested
//! virtualization. The person's own colima profiles and docker context are never touched: Philium
//! uses its own profile and its own docker config folder.
//!
//! A golden install is made once (the image digest is discovered at runtime and pinned to the
//! golden; Node and Git are the newest releases at install time) and kept as a plain folder. Each
//! lease gets a copy-on-write clone of it, so a lease starts from the same clean Windows every time.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::ctx::Ctx;
use crate::db::{new_id, now};

const RUNNER_JS: &str = include_str!("../../scripts/native-runner/runner.mjs");
const SETUP_PS1: &str = include_str!("native_win_setup.ps1");
/// dockur runs `C:\OEM\install.bat` once, at the first logon after the unattended install.
const INSTALL_BAT: &str = "@echo off\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File \"C:\\OEM\\setup.ps1\"\r\n";
const RUNNER_PORT: u16 = 7381;
/// The Philium-owned colima profile. Never `default`, never one the person made.
const PROFILE: &str = "philium-win";
const HUB_AUTH: &str = "https://auth.docker.io/token";
const HUB_REGISTRY: &str = "https://registry-1.docker.io";
const VM_PREFIX: &str = "phl-wvm-";
const GOLDEN_PREFIX: &str = "phl-wgolden-";
const PREP_PREFIX: &str = "phl-wprep-";
/// QEMU, the container and samba next to the guest's own memory.
const GUEST_OVERHEAD_MB: u64 = 1024;
/// The colima VM's own Linux and docker.
const COLIMA_BASE_MB: u64 = 512;
const BASE_RECHECK_MS: i64 = 24 * 3600 * 1000;

static PREPARING: Mutex<Option<String>> = Mutex::new(None);
static PREP_ERROR: Mutex<Option<String>> = Mutex::new(None);
/// When the last install attempt failed; the next one waits `PREP_RETRY_S` so a broken setup
/// is reported to agents instead of being restarted on every acquire.
static PREP_FAILED_AT: Mutex<Option<i64>> = Mutex::new(None);
const PREP_RETRY_S: i64 = 600;
/// One colima start/stop at a time.
static COLIMA: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    let c = ctx.clone();
    let started = now();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(25)).await;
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

/// Where the Windows disks live (big: the installed image is tens of GB). Setting
/// `native.vm.windows_dir` moves it, e.g. to an external disk. Not the data folder: colima mounts
/// this into its VM through /etc/fstab, which silently drops a path with a space in it
/// ("Application Support"), and docker then fills colima's own small disk instead.
fn root(ctx: &Ctx) -> PathBuf {
    let custom = ctx.setting("native.vm.windows_dir", "");
    if !custom.trim().is_empty() {
        return PathBuf::from(custom.trim());
    }
    ctx.root.join(".native-win")
}

fn check_root(dir: &std::path::Path) -> Result<(), String> {
    let s = dir.to_string_lossy();
    if s.chars().any(char::is_whitespace) || !dir.is_absolute() {
        return Err(format!("The Windows VM folder must be an absolute path without spaces (colima cannot mount it otherwise): {s}. Change the setting native.vm.windows_dir."));
    }
    Ok(())
}

/// Docker and colima read this instead of ~/.docker, so the person's contexts stay as they are.
fn docker_config(ctx: &Ctx) -> PathBuf {
    root(ctx).join("docker-config")
}

async fn run(ctx: &Ctx, prog: &str, args: &[String], timeout: Duration) -> Result<String, String> {
    let bin = which(prog).ok_or_else(|| format!("{prog} is not installed (it runs the Windows test VMs): brew install colima docker"))?;
    let cfg = docker_config(ctx);
    std::fs::create_dir_all(&cfg).map_err(|e| e.to_string())?;
    let mut cmd = match which("nice") {
        Some(n) => {
            let mut c = tokio::process::Command::new(n);
            c.arg("-n").arg("10").arg(&bin);
            c
        }
        None => tokio::process::Command::new(&bin),
    };
    cmd.args(args)
        .env("DOCKER_CONFIG", &cfg)
        .env_remove("DOCKER_HOST")
        .env_remove("DOCKER_CONTEXT")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let what = format!("{prog} {}", args.iter().take(2).cloned().collect::<Vec<_>>().join(" "));
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| format!("{what} timed out after {}s", timeout.as_secs()))?
        .map_err(|e| format!("{what}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = format!("{}\n{}", stdout.trim(), err.trim()).trim().chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
        Err(format!("{what} failed: {tail}"))
    }
}

fn strs(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// The guest size, the per-VM footprint on the host, and how many may run at once.
pub(crate) fn win_size(host_mb: u64, host_cpus: usize) -> (usize, u64, u64) {
    let (cpus, mem) = crate::native_vm::vm_size(host_mb, host_cpus);
    (cpus, mem, mem + GUEST_OVERHEAD_MB)
}

fn size(ctx: &Ctx) -> (usize, u64, u64, usize) {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let host = crate::native_vm::host_mem_mb();
    let (c, m, foot) = win_size(host, cpus);
    let cap = ctx.setting("native.vm.windows_max", "").parse::<usize>().ok().filter(|n| *n > 0).unwrap_or_else(|| ((host / 3 / foot) as usize).max(1));
    (c, m, foot, cap)
}

/// Whether this Mac can run Windows test VMs, and why not.
pub fn availability(ctx: &Ctx) -> Result<(), String> {
    let default = if cfg!(test) { "false" } else { "true" };
    if ctx.setting("native.vm.enabled", default) != "true" {
        return Err("Test VMs are turned off (setting native.vm.enabled)".into());
    }
    if ctx.setting("native.vm.windows", "true") != "true" {
        return Err("Windows test VMs are turned off (setting native.vm.windows)".into());
    }
    if !(cfg!(target_os = "macos") && cfg!(target_arch = "aarch64")) {
        return Err("Windows test VMs need Philium on an Apple silicon Mac".into());
    }
    for p in ["colima", "docker"] {
        if which(p).is_none() {
            return Err(format!("{p} is not installed (it runs the Windows test VMs): brew install colima docker"));
        }
    }
    check_root(&root(ctx))?;
    Ok(())
}

// ---------------------------------------------------------------- colima

async fn colima_socket(ctx: &Ctx) -> Option<String> {
    let out = run(ctx, "colima", &strs(&["status", "-p", PROFILE, "--json"]), Duration::from_secs(30)).await.ok()?;
    let v: Value = serde_json::from_str(out.trim()).ok()?;
    v["docker_socket"].as_str().map(str::to_string)
}

/// The Philium colima VM, started on demand with room for `cap` Windows guests.
async fn colima_up(ctx: &Ctx) -> Result<String, String> {
    let _g = COLIMA.lock().await;
    let dir = root(ctx);
    check_root(&dir)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if let Some(s) = colima_socket(ctx).await {
        if mount_works(ctx, &dir).await.is_ok() {
            return Ok(s);
        }
        // Started earlier with another folder: restart it with this one.
        run(ctx, "colima", &strs(&["stop", "-p", PROFILE]), Duration::from_secs(300)).await?;
    }
    let (cpus, _, foot, cap) = size(ctx);
    let mem_gib = ((cap as u64 * foot + COLIMA_BASE_MB) as f64 / 1024.0).ceil();
    let args = vec![
        "start".into(), "-p".into(), PROFILE.into(),
        "--vm-type".into(), "vz".into(), "--nested-virtualization".into(),
        "--runtime".into(), "docker".into(),
        "--cpu".into(), cpus.to_string(), "--memory".into(), mem_gib.to_string(),
        // Only Philium's own folder goes in, writable; not the home folder.
        "--mount".into(), format!("{}:w", dir.display()),
        "--activate=false".into(), "--ssh-config=false".into(),
    ];
    run(ctx, "colima", &args, Duration::from_secs(900)).await.map_err(|e| {
        if e.contains("nested") { format!("This Mac cannot run Windows test VMs (nested virtualization needs an M3 or newer and macOS 15+): {e}") } else { e }
    })?;
    if let Err(e) = mount_works(ctx, &dir).await {
        return Err(format!("colima started but {} is not shared into its VM, so Windows disks would land on colima's own small disk ({e}). Check `colima status -p {PROFILE}`.", dir.display()));
    }
    colima_socket(ctx).await.ok_or_else(|| "colima started but reports no docker socket".into())
}

/// Whether the host folder is really mounted in the colima VM: a file written here is visible there.
async fn mount_works(ctx: &Ctx, dir: &std::path::Path) -> Result<(), String> {
    let probe = dir.join(format!(".mount-probe-{}", &new_id()[..8]));
    std::fs::write(&probe, b"ok").map_err(|e| format!("writing {}: {e}", probe.display()))?;
    let r = run(ctx, "colima", &["ssh".into(), "-p".into(), PROFILE.into(), "--".into(), "cat".into(), probe.to_string_lossy().into()], Duration::from_secs(60)).await;
    let _ = std::fs::remove_file(&probe);
    match r {
        Ok(o) if o.trim() == "ok" => Ok(()),
        Ok(o) => Err(format!("the probe read back {:?}", o.trim())),
        Err(e) => Err(e),
    }
}

/// Stop the Philium colima VM when no Windows VM needs it, to give the memory back.
async fn colima_down_if_idle(ctx: &Ctx) {
    let busy = ctx
        .db
        .query("SELECT name FROM native_vms WHERE os='windows' AND state IN ('starting','running') AND kind IN ('lease','prep')", [])
        .map(|r| !r.is_empty())
        .unwrap_or(true);
    if busy || PREPARING.lock().map(|g| g.is_some()).unwrap_or(true) {
        return;
    }
    let _g = COLIMA.lock().await;
    if colima_socket(ctx).await.is_some() {
        let _ = run(ctx, "colima", &strs(&["stop", "-p", PROFILE]), Duration::from_secs(300)).await;
    }
}

async fn docker(ctx: &Ctx, sock: &str, args: &[String], timeout: Duration) -> Result<String, String> {
    let host = if sock.contains("://") { sock.to_string() } else { format!("unix://{sock}") };
    let mut a = vec!["--host".to_string(), host];
    a.extend_from_slice(args);
    run(ctx, "docker", &a, timeout).await
}

// ---------------------------------------------------------------- image discovery

/// The dockur Windows image for this CPU (the ARM build installs Windows 11 on ARM).
fn image_repo() -> &'static str {
    if cfg!(target_arch = "aarch64") { "dockurr/windows-arm" } else { "dockurr/windows" }
}

async fn hub_digest(repo: &str) -> Result<String, String> {
    let c = crate::native_vm::http()?;
    let tok: Value = c
        .get(HUB_AUTH)
        .query(&[("service", "registry.docker.io"), ("scope", &format!("repository:{repo}:pull"))])
        .send().await.map_err(|e| e.to_string())?
        .json().await.map_err(|e| e.to_string())?;
    let r = c
        .head(format!("{HUB_REGISTRY}/v2/{repo}/manifests/latest"))
        .bearer_auth(tok["token"].as_str().unwrap_or(""))
        .header("Accept", "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json")
        .send().await.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("{repo}: {}", r.status()));
    }
    r.headers().get("docker-content-digest").and_then(|v| v.to_str().ok()).map(str::to_string).ok_or_else(|| format!("{repo}: no digest"))
}

/// The image to install from: the person's own if set, else the newest published one, pinned by
/// digest (rechecked daily, the last known one when offline).
async fn base(ctx: &Ctx) -> Result<Value, String> {
    let own = ctx.setting("native.vm.windows_image", "");
    if !own.is_empty() {
        return Ok(json!({"reference": own, "digest": own}));
    }
    let cached: Option<Value> = ctx.db.kv_get("native.win.base").and_then(|s| serde_json::from_str(&s).ok());
    if let Some(c) = &cached {
        if now() - c["checked"].as_i64().unwrap_or(0) < BASE_RECHECK_MS {
            return Ok(c.clone());
        }
    }
    let repo = image_repo();
    match hub_digest(repo).await {
        Ok(d) => {
            let b = json!({"reference": format!("{repo}@{d}"), "digest": d, "checked": now()});
            let _ = ctx.db.kv_set("native.win.base", &b.to_string());
            Ok(b)
        }
        Err(e) => cached.ok_or(e),
    }
}

fn golden_name(base: &Value) -> String {
    let d = Sha256::digest(format!("{}\n{SETUP_PS1}\n{INSTALL_BAT}", base["digest"].as_str().unwrap_or("")).as_bytes());
    let h: String = d.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{GOLDEN_PREFIX}{h}")
}

// ---------------------------------------------------------------- golden install

fn set_phase(p: Option<String>) {
    if let Ok(mut g) = PREPARING.lock() {
        *g = p;
    }
}

fn golden_ready(ctx: &Ctx, name: &str) -> bool {
    root(ctx).join(name).join("golden.json").is_file()
}

async fn golden(ctx: &Arc<Ctx>) -> Result<(String, String), String> {
    let b = base(ctx).await?;
    let want = golden_name(&b);
    if golden_ready(ctx, &want) {
        return Ok((want, b["reference"].as_str().unwrap_or("").to_string()));
    }
    start_prepare(ctx, b, want.clone());
    let older = ctx
        .db
        .query("SELECT name,base FROM native_vms WHERE os='windows' AND kind='golden' AND state='ready' ORDER BY created DESC", [])?
        .into_iter()
        .find(|r| r["name"].as_str().is_some_and(|n| golden_ready(ctx, n)));
    if let Some(o) = older {
        return Ok((o["name"].as_str().unwrap_or("").into(), o["base"].as_str().unwrap_or("").into()));
    }
    let phase = PREPARING.lock().ok().and_then(|g| g.clone());
    let err = PREP_ERROR.lock().ok().and_then(|g| g.clone());
    Err(match (phase, err) {
        (Some(p), _) => format!("Blocked for now: Philium is installing the Windows test VM ({p}). This happens once and takes about an hour (Windows downloads from Microsoft and installs unattended). Call native_lease acquire again in a few minutes."),
        (None, Some(e)) => format!("Installing the Windows test VM failed: {e}. Philium retries automatically within {} minutes; a Windows lease is not possible until then.", PREP_RETRY_S / 60),
        (None, None) => "Philium is installing the Windows test VM. Call native_lease acquire again in a few minutes.".into(),
    })
}

fn start_prepare(ctx: &Arc<Ctx>, base: Value, want: String) {
    if PREP_FAILED_AT.lock().ok().and_then(|g| *g).is_some_and(|t| now() - t < PREP_RETRY_S) {
        return;
    }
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
        if let Ok(mut t) = PREP_FAILED_AT.lock() {
            *t = r.is_err().then(now);
        }
        match &r {
            Ok(()) => ctx.log_event("native:win_golden_ready", None, &json!({"golden": want, "base": base["reference"]})),
            Err(e) => ctx.log_event("native:win_golden_failed", None, &json!({"golden": want, "error": e})),
        }
        set_phase(None);
        colima_down_if_idle(&ctx).await;
        ctx.emit("native:changed", json!({"vm": "windows-golden"}));
    });
}

fn record(ctx: &Ctx, name: &str, kind: &str, agent: Option<&str>, golden: Option<&str>, base: Option<&str>, mem: u64) -> Result<(), String> {
    ctx.db.exec(
        "INSERT INTO native_vms(name,kind,agent,golden,base,state,created,os,mem_mb) VALUES(?1,?2,?3,?4,?5,'starting',?6,'windows',?7)",
        params![name, kind, agent, golden, base, now(), mem as i64],
    )?;
    Ok(())
}

/// dockur env for a guest of this size.
fn guest_env(cpus: usize, mem: u64) -> Vec<String> {
    vec!["-e".into(), format!("CPU_CORES={cpus}"), "-e".into(), format!("RAM_SIZE={mem}M")]
}

/// The QEMU/KVM container. Windows' own NAT forwards the runner port into the guest. `storage` is
/// a host folder (a lease's cloned disk) or a docker volume name (the install, see `prepare`).
fn run_args(name: &str, storage: &str, share: &Path, oem: Option<&Path>, cpus: usize, mem: u64, image: &str) -> Vec<String> {
    let mut a: Vec<String> = strs(&["run", "-d", "--name", name, "--device", "/dev/kvm", "--device", "/dev/net/tun", "--cap-add", "NET_ADMIN", "--stop-timeout", "120"]);
    a.extend(["--label".into(), "app.philium.vm=1".into()]);
    a.extend(["-p".into(), format!("127.0.0.1::{RUNNER_PORT}")]);
    a.extend(["-v".into(), format!("{storage}:/storage"), "-v".into(), format!("{}:/shared", share.display())]);
    if let Some(o) = oem {
        a.extend(["-v".into(), format!("{}:/oem:ro", o.display())]);
    }
    a.extend(guest_env(cpus, mem));
    a.push(image.into());
    a
}

async fn prepare(ctx: &Arc<Ctx>, base: &Value, want: &str) -> Result<(), String> {
    let reference = base["reference"].as_str().ok_or("no Windows image")?.to_string();
    let prep = format!("{PREP_PREFIX}{}", &new_id()[..8]);
    let (cpus, mem, foot, _) = size(ctx);
    if let Err(e) = crate::native_vm::budget_check(ctx, foot) {
        return Err(format!("waiting for memory: {e}"));
    }
    record(ctx, &prep, "prep", None, Some(want), Some(&reference), foot)?;
    let dir = root(ctx).join(&prep);
    let r = async {
        let (storage, share, oem) = (dir.join("storage"), dir.join("share"), dir.join("oem"));
        for d in [&storage, &share, &oem] {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        std::fs::write(oem.join("install.bat"), INSTALL_BAT).map_err(|e| e.to_string())?;
        std::fs::write(oem.join("setup.ps1"), SETUP_PS1).map_err(|e| e.to_string())?;
        set_phase(Some("starting the Linux VM that hosts Windows".into()));
        let sock = colima_up(ctx).await?;
        set_phase(Some("getting the Windows installer image".into()));
        docker(ctx, &sock, &strs(&["pull", &reference]), Duration::from_secs(3600)).await?;
        set_phase(Some("downloading and installing Windows".into()));
        // The install runs on a docker volume inside colima, not the Mac folder: dockur unpacks
        // read-only driver trees into /storage/tmp and deletes them as root, which the Mac
        // refuses over virtiofs (exit 84). Only the finished disk is copied out below.
        docker(ctx, &sock, &strs(&["volume", "create", "--label", "app.philium.vm=1", &prep]), Duration::from_secs(60)).await?;
        docker(ctx, &sock, &run_args(&prep, &prep, &share, Some(&oem), cpus, mem, &reference), Duration::from_secs(120)).await?;
        let end = std::time::Instant::now() + Duration::from_secs(4 * 3600);
        loop {
            if share.join("PHILIUM_SETUP_OK").is_file() {
                break;
            }
            if let Ok(m) = std::fs::read_to_string(share.join("PHILIUM_SETUP_FAILED")) {
                return Err(format!("Windows setup failed: {}", m.trim()));
            }
            if std::time::Instant::now() > end {
                return Err("Windows install did not finish within 4 hours".into());
            }
            if !running(ctx, &sock, &prep).await {
                let logs = docker(ctx, &sock, &strs(&["logs", "--tail", "15", &prep]), Duration::from_secs(30)).await.unwrap_or_default();
                return Err(format!("the Windows VM stopped during install: {}", logs.trim()));
            }
            if share.join("setup.log").is_file() {
                set_phase(Some("installing Node, Git and the runner in Windows".into()));
            }
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
        set_phase(Some("saving the image".into()));
        // The setup shuts Windows down itself, so every write is on disk when the container exits.
        let end = std::time::Instant::now() + Duration::from_secs(600);
        while running(ctx, &sock, &prep).await && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        let _ = docker(ctx, &sock, &strs(&["stop", "-t", "120", &prep]), Duration::from_secs(200)).await;
        docker(ctx, &sock, &strs(&["rm", "-f", &prep]), Duration::from_secs(60)).await?;
        // The installed disk and firmware state, without installer media or dockur's scratch.
        set_phase(Some("copying the installed disk".into()));
        let copy = "cd /src && for f in * .[!.]*; do case \"$f\" in '*'|'.[!.]*'|tmp|*.iso|*.ISO) ;; *) cp -a --sparse=always \"$f\" /dst/ || exit 1 ;; esac; done";
        docker(ctx, &sock, &["run".into(), "--rm".into(), "--label".into(), "app.philium.vm=1".into(), "-v".into(), format!("{prep}:/src:ro"), "-v".into(), format!("{}:/dst", storage.display()),
            "--entrypoint".into(), "sh".into(), reference.clone(), "-c".into(), copy.into()], Duration::from_secs(3600)).await?;
        docker(ctx, &sock, &strs(&["volume", "rm", "-f", &prep]), Duration::from_secs(300)).await?;
        if !std::fs::read_dir(&storage).map_err(|e| e.to_string())?.flatten().any(|e| e.file_name().to_string_lossy() == "windows.boot") {
            return Err("the installed Windows disk is missing its boot marker after copying".into());
        }
        let _ = remove_tree(&oem);
        for e in std::fs::read_dir(&share).map_err(|e| e.to_string())?.flatten() {
            let _ = remove_tree(&e.path());
        }
        std::fs::write(dir.join("golden.json"), json!({"image": reference, "made": now()}).to_string()).map_err(|e| e.to_string())?;
        std::fs::rename(&dir, root(ctx).join(want)).map_err(|e| format!("saving the golden: {e}"))?;
        Ok::<(), String>(())
    }
    .await;
    if let Err(e) = r {
        let _ = destroy(ctx, &prep).await;
        return Err(e);
    }
    ctx.db.exec("UPDATE native_vms SET name=?2, kind='golden', state='ready', mem_mb=NULL WHERE name=?1", params![prep, want])?;
    // Older goldens: leases are independent clones, so they can go now.
    let old: Vec<String> = ctx
        .db
        .query("SELECT name FROM native_vms WHERE os='windows' AND kind='golden' AND state='ready' AND name!=?1", [want])?
        .into_iter()
        .filter_map(|o| o["name"].as_str().map(str::to_string))
        .collect();
    for n in old {
        let _ = destroy(ctx, &n).await;
    }
    Ok(())
}

async fn running(ctx: &Ctx, sock: &str, name: &str) -> bool {
    docker(ctx, sock, &strs(&["inspect", "-f", "{{.State.Running}}", name]), Duration::from_secs(30)).await.map(|s| s.trim() == "true").unwrap_or(false)
}

/// A copy-on-write clone (APFS), so a lease costs no time and only the space it changes.
async fn clone_dir(src: &Path, dst: &Path) -> Result<(), String> {
    let out = tokio::process::Command::new("cp")
        .arg("-c")
        .arg("-R")
        .arg(src)
        .arg(dst)
        .output()
        .await
        .map_err(|e| format!("cp: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("cloning the Windows disk failed: {}", String::from_utf8_lossy(&out.stderr).trim())) }
}

// ---------------------------------------------------------------- per-lease VMs

/// A fresh Windows VM with a runner, registered for `agent` only. Returns the runner id.
pub async fn provision(ctx: &Arc<Ctx>, agent: &str, minutes: i64) -> Result<String, String> {
    availability(ctx)?;
    let (golden, image) = golden(ctx).await?;
    let (cpus, mem, foot, cap) = size(ctx);
    let busy = ctx.db.query("SELECT name,kind,agent FROM native_vms WHERE os='windows' AND state IN ('starting','running') AND kind IN ('lease','prep')", [])?;
    if busy.len() >= cap {
        if busy.iter().any(|r| r["kind"] == "prep") {
            return Err("Blocked for now: Philium is updating the Windows test VM image, which uses this Mac's Windows slot. Call native_lease acquire again in a few minutes.".into());
        }
        let who: Vec<String> = busy.iter().filter_map(|r| r["agent"].as_str()).filter_map(|a| crate::agents::get_row(ctx, a)).filter_map(|r| r["name"].as_str().map(str::to_string)).collect();
        return Err(format!("Busy: all {cap} Windows test VM slot(s) on this Mac are in use{}. Try again when one is released.",
            if who.is_empty() { String::new() } else { format!(" (by {})", who.join(", ")) }));
    }
    crate::native_vm::budget_check(ctx, foot)?;
    let name = format!("{VM_PREFIX}{}", &new_id()[..10]);
    record(ctx, &name, "lease", Some(agent), Some(&golden), Some(&image), foot)?;
    let res = crate::reaper::register(ctx, Some(agent), "native_vm", &name, json!({"golden": golden, "os": "windows"}));
    ctx.db.exec("UPDATE native_vms SET resource=?2 WHERE name=?1", params![name, res])?;
    match start_lease_vm(ctx, &name, &golden, &image, cpus, mem, minutes).await {
        Ok(rid) => {
            ctx.db.exec("UPDATE native_vms SET runner=?2, state='running' WHERE name=?1", params![name, rid])?;
            ctx.log_event("native:vm_started", Some(agent), &json!({"vm": name, "golden": golden, "os": "windows"}));
            Ok(rid)
        }
        Err(e) => {
            let _ = destroy(ctx, &name).await;
            Err(format!("Could not start a Windows test VM: {e}"))
        }
    }
}

async fn start_lease_vm(ctx: &Arc<Ctx>, name: &str, golden: &str, image: &str, cpus: usize, mem: u64, minutes: i64) -> Result<String, String> {
    let dir = root(ctx).join(name);
    let share = dir.join("share");
    std::fs::create_dir_all(&share).map_err(|e| e.to_string())?;
    clone_dir(&root(ctx).join(golden).join("storage"), &dir.join("storage")).await?;
    // This build's runner and the hash of a token only Philium knows; Windows copies both at logon.
    let token = crate::hal::random_token() + &crate::hal::random_token();
    let token_sha: String = Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let cfg = json!({"listen": format!("0.0.0.0:{RUNNER_PORT}"), "token_sha256": token_sha, "reset_paths": crate::native_fixture::signin_reset_paths(),
        "installers": {}, "max_timeout_s": (minutes.max(5) * 60) + 600});
    std::fs::write(share.join("runner.mjs"), RUNNER_JS).map_err(|e| e.to_string())?;
    std::fs::write(share.join("runner.json"), cfg.to_string()).map_err(|e| e.to_string())?;
    let sock = colima_up(ctx).await?;
    docker(ctx, &sock, &run_args(name, &dir.join("storage").to_string_lossy(), &share, None, cpus, mem, image), Duration::from_secs(300)).await?;
    let port = docker(ctx, &sock, &strs(&["port", name, &format!("{RUNNER_PORT}/tcp")]), Duration::from_secs(30)).await?;
    let port: u16 = port.lines().next().and_then(|l| l.rsplit(':').next()).and_then(|p| p.trim().parse().ok()).ok_or_else(|| format!("no published runner port: {port}"))?;
    let base_url = format!("http://127.0.0.1:{port}");
    let end = std::time::Instant::now() + Duration::from_secs(900);
    let mut last = String::new();
    while std::time::Instant::now() < end {
        if !running(ctx, &sock, name).await {
            let logs = docker(ctx, &sock, &strs(&["logs", "--tail", "15", name]), Duration::from_secs(30)).await.unwrap_or_default();
            return Err(format!("the Windows VM stopped while booting: {}", logs.trim()));
        }
        match crate::native::call(ctx, "runner_register", json!({"name": name, "base_url": base_url, "token": token})).await {
            Ok(r) if r["info"]["gui"]["session"] == true => return r["id"].as_str().map(str::to_string).ok_or_else(|| "runner registration returned no id".into()),
            Ok(r) => last = format!("no GUI session yet: {}", r["info"]["gui"]),
            Err(e) => last = e,
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    Err(format!("the runner in Windows did not become ready: {last}"))
}

/// Delete a file or folder tree, including read-only folders the guest tooling left behind.
fn remove_tree(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return std::fs::remove_file(p);
    }
    if meta.permissions().mode() & 0o700 != 0o700 {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    }
    for e in std::fs::read_dir(p)?.flatten() {
        remove_tree(&e.path())?;
    }
    std::fs::remove_dir(p)
}

/// Remove a Windows VM (or golden) Philium recorded, and forget its runner. Called through
/// `native_vm::destroy`, which only passes recorded Windows rows.
pub async fn destroy(ctx: &Arc<Ctx>, name: &str) -> Result<Value, String> {
    let Some(row) = ctx.db.query("SELECT * FROM native_vms WHERE name=?1 AND os='windows'", [name])?.pop() else {
        return Err(format!("{name} is not a VM Philium created"));
    };
    if row["state"].as_str() == Some("destroyed") {
        return Ok(json!({"vm": name, "note": "already deleted"}));
    }
    if row["kind"] != "golden" {
        // The container exists only while colima runs; a stopped colima means it is already gone.
        if let Some(sock) = colima_socket(ctx).await {
            let r = docker(ctx, &sock, &strs(&["rm", "-f", name]), Duration::from_secs(180)).await;
            if row["kind"] == "prep" {
                let _ = docker(ctx, &sock, &strs(&["volume", "rm", "-f", name]), Duration::from_secs(300)).await;
            }
            if let Err(e) = r {
                if !e.contains("No such container") {
                    ctx.db.exec("UPDATE native_vms SET detail=?2 WHERE name=?1", params![name, e])?;
                    return Err(e);
                }
            }
        }
    }
    let dir = root(ctx).join(name);
    if dir.exists() {
        if let Err(e) = remove_tree(&dir) {
            let e = format!("removing {}: {e}", dir.display());
            ctx.db.exec("UPDATE native_vms SET detail=?2 WHERE name=?1", params![name, e])?;
            return Err(e);
        }
    }
    if let Some(rid) = row["runner"].as_str() {
        crate::native::forget_runner(ctx, rid);
    }
    ctx.db.exec("UPDATE native_vms SET state='destroyed', destroyed=?2 WHERE name=?1", params![name, now()])?;
    if let Some(res) = row["resource"].as_str() {
        crate::reaper::release(ctx, res);
    }
    if row["kind"] != "golden" {
        colima_down_if_idle(ctx).await;
    }
    ctx.emit("native:changed", json!({"vm": name}));
    Ok(json!({"vm": name, "deleted": true}))
}

async fn sweep(ctx: &Arc<Ctx>, started: i64) {
    let Ok(rows) = ctx.db.query(
        "SELECT v.name FROM native_vms v WHERE v.os='windows' AND v.state!='destroyed' AND v.kind IN ('lease','prep') AND v.created < ?1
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
    // A colima VM left running with nothing in it (Philium quit mid-lease) goes too.
    colima_down_if_idle(ctx).await;
}

pub fn status(ctx: &Ctx) -> Value {
    let avail = availability(ctx);
    let (cpus, mem, _, cap) = size(ctx);
    let vms = ctx.db.query("SELECT name,kind,agent,state,created FROM native_vms WHERE os='windows' AND state!='destroyed' ORDER BY created", []).unwrap_or_default();
    json!({
        "available": avail.is_ok(), "detail": avail.err(),
        "preparing": PREPARING.lock().ok().and_then(|g| g.clone()),
        "last_error": PREP_ERROR.lock().ok().and_then(|g| g.clone()),
        "base": ctx.db.kv_get("native.win.base").and_then(|s| serde_json::from_str::<Value>(&s).ok()),
        "size": {"cpus": cpus, "memory_mb": mem, "max_running": cap},
        "vms": vms,
    })
}

/// Operator: make the golden install now instead of on the first lease.
pub async fn prepare_now(ctx: &Arc<Ctx>) -> Result<Value, String> {
    availability(ctx)?;
    match golden(ctx).await {
        Ok((g, _)) => Ok(json!({"golden": g, "ready": true})),
        Err(e) => Ok(json!({"ready": false, "detail": e})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_windows_vms_from_the_host() {
        assert_eq!(win_size(16384, 10), (3, 4096, 4096 + GUEST_OVERHEAD_MB));
    }

    #[test]
    fn golden_names_change_with_the_image_and_setup() {
        let a = golden_name(&json!({"digest": "sha256:1"}));
        let b = golden_name(&json!({"digest": "sha256:2"}));
        assert!(a.starts_with(GOLDEN_PREFIX) && a != b);
    }

    #[test]
    fn containers_get_kvm_a_private_port_and_only_their_own_folders() {
        let a = run_args("phl-wvm-x", "/r/phl-wvm-x/storage", Path::new("/r/phl-wvm-x/share"), None, 3, 4096, "img@sha256:1");
        let s = a.join(" ");
        assert!(s.contains("--device /dev/kvm") && s.contains("--cap-add NET_ADMIN"), "{s}");
        assert!(s.contains(&format!("127.0.0.1::{RUNNER_PORT}")), "the runner is published on loopback only: {s}");
        assert!(s.contains("/r/phl-wvm-x/storage:/storage") && !s.contains("/oem"), "{s}");
        assert!(s.contains("RAM_SIZE=4096M") && s.ends_with("img@sha256:1"), "{s}");
    }

    #[test]
    fn the_setup_never_carries_a_token() {
        // Tokens come per lease over the share, never in the image.
        for secret in ["token_sha256", "Bearer", "runner.json\" -Value"] {
            assert!(!SETUP_PS1.contains(secret), "{secret}");
        }
        assert!(SETUP_PS1.contains("\\\\host.lan\\Data\\runner.json"), "the runner config is read from the share at logon");
        assert!(INSTALL_BAT.contains("setup.ps1"));
    }

    #[test]
    fn removes_read_only_trees_the_guest_tooling_leaves() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::ctx::test_dir("win-rm").join("vm");
        let inner = d.join("storage/tmp/drivers/arm64");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("x.inf"), "x").unwrap();
        std::fs::set_permissions(inner.join("x.inf"), std::fs::Permissions::from_mode(0o555)).unwrap();
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(std::fs::remove_dir_all(&d).is_err(), "the plain delete fails, which is the bug");
        remove_tree(&d).unwrap();
        assert!(!d.exists());
        remove_tree(&d).unwrap();
    }

    #[test]
    fn the_vm_folder_is_never_one_colima_cannot_mount() {
        assert!(check_root(std::path::Path::new("/Users/x/Library/Application Support/app.philium/win")).is_err());
        assert!(check_root(std::path::Path::new("relative/win")).is_err());
        assert!(check_root(std::path::Path::new("/Users/x/Philium/.native-win")).is_ok());
        let ctx = Ctx::test();
        assert!(!root(&ctx).to_string_lossy().contains("Application Support"));
        assert!(root(&ctx).starts_with(&ctx.root));
    }

    #[tokio::test]
    async fn never_deletes_a_vm_it_did_not_record() {
        let ctx = Ctx::test();
        crate::native_vm::init_schema(&ctx).unwrap();
        let e = destroy(&ctx, "someone-elses-vm").await.unwrap_err();
        assert!(e.contains("not a VM Philium created"), "{e}");
        // A macOS row is never handled here.
        ctx.db.exec("INSERT INTO native_vms(name,kind,state,created) VALUES('phl-vm-m','lease','running',1)", []).unwrap();
        assert!(destroy(&ctx, "phl-vm-m").await.is_err());
    }
}
