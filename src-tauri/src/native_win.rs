//! Throwaway Windows test machines for native E2E, the Windows half of `native_vm`. When an agent
//! asks for a Windows lease and no registered runner is free, Philium starts a fresh Windows VM on
//! this Mac, runs `runner.mjs` in its desktop session, registers it for that agent only, and
//! deletes the whole VM when the lease ends.
//!
//! Windows runs under QEMU on this Mac with Apple's hypervisor (HVF). The install media comes from
//! the dockur Windows image (which downloads Windows from Microsoft and adds the drivers and an
//! unattended answer file); only that step runs in docker, inside a Philium-owned colima profile
//! that is stopped again right after. The person's own colima profiles and docker context are never
//! touched: Philium uses its own profile and its own docker config folder.
//!
//! A golden install is made once (the image digest is discovered at runtime and pinned to the
//! golden; Node and Git are the newest releases at install time) and kept as a disk plus firmware
//! state. Each lease gets copy-on-write clones of both, so a lease starts from the same clean
//! Windows every time. A small disc made per lease carries this build's runner and its token hash.
//!
//! Network: plain QEMU user networking. The runner port is forwarded to a random 127.0.0.1 port;
//! the guest reaches the internet and this Mac's loopback through 10.0.2.2, like the macOS VMs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::ctx::Ctx;
use crate::db::{new_id, now};

const RUNNER_JS: &str = include_str!("../../scripts/native-runner/runner.mjs");
const SETUP_PS1: &str = include_str!("native_win_setup.ps1");
/// The answer file runs `C:\OEM\install.bat` once, at the first logon after the unattended install.
const INSTALL_BAT: &str = "@echo off\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File \"C:\\OEM\\setup.ps1\"\r\n";
/// What the golden depends on besides the image and the setup script: the VM hardware below.
const LAYOUT: &str = "qemu-hvf virt ramfb virtio-scsi virtio-net usb-media";
const RUNNER_PORT: u16 = 7381;
const LOOPBACK: &str = "127.0.0.1";
/// The setup reports to this guest address; QEMU writes what it sends to a file on the Mac.
const REPORT_ADDR: &str = "10.0.2.100:9";
/// The file a lease disc is found by inside Windows (see start.cmd in the setup).
const LEASE_MARKER: &str = "philium.lease";
/// The Philium-owned colima profile, used only to build the install media.
const PROFILE: &str = "philium-win";
/// Keeps the downloaded Windows media between golden builds.
const MEDIA_VOLUME: &str = "phl-wmedia";
const HUB_AUTH: &str = "https://auth.docker.io/token";
const HUB_REGISTRY: &str = "https://registry-1.docker.io";
const VM_PREFIX: &str = "phl-wvm-";
const GOLDEN_PREFIX: &str = "phl-wgolden-";
const PREP_PREFIX: &str = "phl-wprep-";
const DISK: &str = "data.img";
const VARS: &str = "vars.fd";
const DISK_GB: u64 = 64;
/// QEMU itself next to the guest's own memory.
const GUEST_OVERHEAD_MB: u64 = 512;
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

fn qemu_bin() -> Result<PathBuf, String> {
    let name = if cfg!(target_arch = "aarch64") { "qemu-system-aarch64" } else { "qemu-system-x86_64" };
    which(name).ok_or_else(|| "QEMU is not installed (it runs the Windows test VMs): brew install qemu".to_string())
}

/// The UEFI firmware QEMU ships, found through its own firmware descriptors.
#[derive(Debug, Clone, PartialEq)]
struct Firmware {
    code: PathBuf,
    vars: PathBuf,
}

fn parse_firmware(v: &Value, arch: &str) -> Option<Firmware> {
    let uefi = v["interface-types"].as_array()?.iter().any(|t| t == "uefi");
    let target = v["targets"].as_array()?.iter().any(|t| t["architecture"] == arch);
    let secure = v["features"].as_array().is_some_and(|f| f.iter().any(|x| x == "secure-boot" || x == "enrolled-keys"));
    let m = &v["mapping"];
    if !uefi || !target || secure || m["device"] != "flash" || m["executable"]["format"] != "raw" || m["nvram-template"]["format"] != "raw" {
        return None;
    }
    Some(Firmware { code: m["executable"]["filename"].as_str()?.into(), vars: m["nvram-template"]["filename"].as_str()?.into() })
}

fn firmware(qemu: &Path) -> Result<Firmware, String> {
    let arch = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x86_64" };
    let mut dirs = Vec::new();
    for bin in [std::fs::canonicalize(qemu).unwrap_or_else(|_| qemu.to_path_buf()), qemu.to_path_buf()] {
        if let Some(prefix) = bin.parent().and_then(Path::parent) {
            dirs.push(prefix.join("share/qemu/firmware"));
        }
    }
    for d in dirs {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&d).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
        files.sort();
        for f in files {
            let Some(fw) = std::fs::read_to_string(&f).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| parse_firmware(&v, arch)) else { continue };
            if fw.code.is_file() && fw.vars.is_file() {
                return Ok(fw);
            }
        }
    }
    Err(format!("no UEFI firmware for {arch} found next to {}", qemu.display()))
}

fn hvf_supported() -> bool {
    std::process::Command::new("sysctl").args(["-n", "kern.hv_support"]).output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
}

/// Where the Windows disks live (big: the installed image is tens of GB). Setting
/// `native.vm.windows_dir` moves it, e.g. to an external disk.
fn root(ctx: &Ctx) -> PathBuf {
    let custom = ctx.setting("native.vm.windows_dir", "");
    if !custom.trim().is_empty() {
        return PathBuf::from(custom.trim());
    }
    ctx.root.join(".native-win")
}

fn check_root(dir: &Path) -> Result<(), String> {
    if !dir.is_absolute() {
        return Err(format!("The Windows VM folder must be an absolute path: {}. Change the setting native.vm.windows_dir.", dir.display()));
    }
    Ok(())
}

/// Docker and colima read this instead of ~/.docker, so the person's contexts stay as they are.
fn docker_config(ctx: &Ctx) -> PathBuf {
    root(ctx).join("docker-config")
}

fn niced(bin: &Path) -> tokio::process::Command {
    match which("nice") {
        Some(n) => {
            let mut c = tokio::process::Command::new(n);
            c.arg("-n").arg("10").arg(bin);
            c
        }
        None => tokio::process::Command::new(bin),
    }
}

fn tail(s: &str, n: usize) -> String {
    s.trim().chars().rev().take(n).collect::<Vec<_>>().into_iter().rev().collect()
}

async fn run(ctx: &Ctx, prog: &str, args: &[String], timeout: Duration) -> Result<String, String> {
    let bin = which(prog).ok_or_else(|| format!("{prog} is not installed (it makes the Windows install media): brew install colima docker"))?;
    let cfg = docker_config(ctx);
    std::fs::create_dir_all(&cfg).map_err(|e| e.to_string())?;
    let mut cmd = niced(&bin);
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
        Err(format!("{what} failed: {}", tail(&format!("{}\n{}", stdout.trim(), err.trim()), 600)))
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

fn ready_golden(ctx: &Ctx) -> bool {
    ctx.db
        .query("SELECT name FROM native_vms WHERE os='windows' AND kind='golden' AND state='ready'", [])
        .unwrap_or_default()
        .iter()
        .any(|r| r["name"].as_str().is_some_and(|n| golden_ready(ctx, n)))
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
    if !hvf_supported() {
        return Err("This Mac does not offer the hypervisor to apps (sysctl kern.hv_support is not 1)".into());
    }
    firmware(&qemu_bin()?)?;
    check_root(&root(ctx))?;
    // Docker is only needed to make the install media, so not once a golden exists.
    if !ready_golden(ctx) {
        for p in ["colima", "docker"] {
            if which(p).is_none() {
                return Err(format!("{p} is not installed (it makes the Windows install media once): brew install colima docker"));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- colima (install media only)

async fn colima_socket(ctx: &Ctx) -> Option<String> {
    let out = run(ctx, "colima", &strs(&["status", "-p", PROFILE, "--json"]), Duration::from_secs(30)).await.ok()?;
    let v: Value = serde_json::from_str(out.trim()).ok()?;
    v["docker_socket"].as_str().map(str::to_string)
}

async fn colima_up(ctx: &Ctx) -> Result<String, String> {
    let _g = COLIMA.lock().await;
    if let Some(s) = colima_socket(ctx).await {
        return Ok(s);
    }
    // Small: it only unpacks and repacks the installer. No folders from this Mac are shared in.
    let args = strs(&["start", "-p", PROFILE, "--vm-type", "vz", "--runtime", "docker", "--cpu", "2", "--memory", "2", "--mount", "none", "--activate=false", "--ssh-config=false"]);
    run(ctx, "colima", &args, Duration::from_secs(900)).await?;
    colima_socket(ctx).await.ok_or_else(|| "colima started but reports no docker socket".into())
}

async fn colima_stop(ctx: &Ctx) {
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

/// The dockur Windows image for this CPU (the ARM build makes Windows 11 on ARM media).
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

/// The image to make the media from: the person's own if set, else the newest published one,
/// pinned by digest (rechecked daily, the last known one when offline).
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
    let d = Sha256::digest(format!("{}\n{SETUP_PS1}\n{INSTALL_BAT}\n{LAYOUT}", base["digest"].as_str().unwrap_or("")).as_bytes());
    let h: String = d.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{GOLDEN_PREFIX}{h}")
}

// ---------------------------------------------------------------- QEMU

/// A QEMU option value: commas are doubled so a path cannot add options.
fn q(p: &Path) -> String {
    p.to_string_lossy().replace(',', ",,")
}

/// The monitor socket: in the VM folder unless that path is too long for a unix socket.
fn mon_path(dir: &Path) -> PathBuf {
    let p = dir.join("mon.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    std::env::temp_dir().join(format!("philium-{name}.mon"))
}

enum Media<'a> {
    /// Windows installer and dockur's driver/answer-file disk, plus the setup report channel.
    Install { iso: &'a Path, setup: &'a Path },
    /// The per-lease disc with the runner and its token hash.
    Lease { disc: &'a Path },
}

fn qemu_args(name: &str, dir: &Path, fw: &Firmware, cpus: usize, mem: u64, media: &Media) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut add = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
    add(&["-name", name, "-machine", "virt,accel=hvf,highmem=on", "-cpu", "host", "-smp", &cpus.to_string(), "-m", &mem.to_string(), "-rtc", "base=localtime"]);
    add(&["-drive", &format!("if=pflash,format=raw,readonly=on,file={}", q(&fw.code))]);
    add(&["-drive", &format!("if=pflash,format=raw,file={}", q(&dir.join(VARS)))]);
    add(&["-device", "ramfb", "-device", "qemu-xhci", "-device", "usb-kbd", "-device", "usb-tablet"]);
    let mut net = format!("user,id=n0,hostfwd=tcp:{LOOPBACK}:0-:{RUNNER_PORT}");
    if matches!(media, Media::Install { .. }) {
        net.push_str(&format!(",guestfwd=tcp:{REPORT_ADDR}-file:{}", q(&dir.join("report.txt"))));
    }
    add(&["-netdev", &net, "-device", "virtio-net-pci,netdev=n0"]);
    add(&["-device", "virtio-scsi-pci,id=s0"]);
    add(&["-drive", &format!("file={},id=d0,format=raw,if=none,cache=none,discard=unmap", q(&dir.join(DISK)))]);
    add(&["-device", "scsi-hd,drive=d0,bus=s0.0,scsi-id=0,bootindex=1"]);
    match media {
        Media::Install { iso, setup } => {
            add(&["-drive", &format!("file={},id=cd,format=raw,readonly=on,media=cdrom,if=none", q(iso))]);
            add(&["-device", "usb-storage,drive=cd,bootindex=2,removable=on"]);
            add(&["-drive", &format!("file={},id=setup,format=raw,if=none", q(setup))]);
            add(&["-device", "usb-storage,drive=setup,removable=on"]);
        }
        Media::Lease { disc } => {
            add(&["-drive", &format!("file={},id=cfg,format=raw,readonly=on,media=cdrom,if=none", q(disc))]);
            add(&["-device", "scsi-cd,drive=cfg,bus=s0.0,scsi-id=1"]);
        }
    }
    add(&["-display", "none", "-monitor", &format!("unix:{},server=on,wait=off", q(&mon_path(dir)))]);
    add(&["-serial", &format!("file:{}", q(&dir.join("serial.log"))), "-daemonize", "-pidfile", &dir.join("qemu.pid").to_string_lossy()]);
    a
}

async fn launch(args: &[String]) -> Result<(), String> {
    let mut cmd = niced(&qemu_bin()?);
    cmd.args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(120), cmd.output()).await.map_err(|_| "QEMU did not start within 2 minutes".to_string())?.map_err(|e| format!("QEMU: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("QEMU failed to start: {}", tail(&String::from_utf8_lossy(&out.stderr), 600)))
    }
}

/// The QEMU process of the VM in `dir`, if it still runs. The command line must name the folder,
/// so a reused process id is never mistaken for it.
fn qemu_pid(dir: &Path) -> Option<i32> {
    let pid: i32 = std::fs::read_to_string(dir.join("qemu.pid")).ok()?.trim().parse().ok()?;
    if pid <= 1 || unsafe { libc::kill(pid, 0) } != 0 {
        return None;
    }
    let out = std::process::Command::new("ps").args(["-ww", "-p", &pid.to_string(), "-o", "command="]).output().ok()?;
    let cmd = String::from_utf8_lossy(&out.stdout);
    (cmd.contains("qemu-system") && cmd.contains(&*dir.to_string_lossy())).then_some(pid)
}

async fn kill_vm(dir: &Path) {
    let Some(pid) = qemu_pid(dir) else { return };
    unsafe { libc::kill(pid, libc::SIGTERM) };
    for _ in 0..40 {
        if qemu_pid(dir).is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    unsafe { libc::kill(pid, libc::SIGKILL) };
    tokio::time::sleep(Duration::from_millis(500)).await;
}

fn strip_ansi(s: &str) -> String {
    let re = regex::Regex::new(r"\x1b\[[0-9;?=]*[A-Za-z]").expect("static regex");
    re.replace_all(s, "").replace('\r', "")
}

/// One human-monitor command; returns its output without terminal escapes.
async fn monitor(dir: &Path, cmd: &str) -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn prompt(s: &mut tokio::net::UnixStream, buf: &mut Vec<u8>) -> Result<(), String> {
        let mut chunk = [0u8; 4096];
        while !buf.ends_with(b"(qemu) ") {
            let n = s.read(&mut chunk).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("the QEMU monitor closed".into());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }
    let sock = mon_path(dir);
    let run = async {
        let mut s = tokio::net::UnixStream::connect(&sock).await.map_err(|e| format!("QEMU monitor {}: {e}", sock.display()))?;
        let mut buf = Vec::new();
        prompt(&mut s, &mut buf).await?;
        buf.clear();
        s.write_all(format!("{cmd}\n").as_bytes()).await.map_err(|e| e.to_string())?;
        prompt(&mut s, &mut buf).await?;
        Ok::<String, String>(strip_ansi(&String::from_utf8_lossy(&buf)))
    };
    tokio::time::timeout(Duration::from_secs(20), run).await.map_err(|_| "the QEMU monitor did not answer".to_string())?
}

/// The host port QEMU picked for the runner (`info usernet`, the HOST_FORWARD row).
fn parse_hostfwd_port(usernet: &str) -> Option<u16> {
    usernet.lines().find_map(|l| {
        let t: Vec<&str> = l.split_whitespace().collect();
        let i = t.iter().position(|x| x.contains("[HOST_FORWARD]"))?;
        // Protocol[State] FD SrcAddr SrcPort DstAddr DstPort ...
        (t.get(i + 5)?.parse::<u16>().ok()? == RUNNER_PORT).then_some(())?;
        t.get(i + 3)?.parse().ok()
    })
}

async fn screenshot(dir: &Path, to: &Path) {
    let _ = monitor(dir, &format!("screendump {} -f png", to.display())).await;
}

#[derive(Debug, PartialEq)]
enum Boot {
    Firmware,
    /// The firmware started the installer; it waits a few seconds for a key.
    Installer,
    /// Windows boots from its own disk now.
    Disk,
    /// Nothing bootable: the firmware fell back to its shell.
    Shell,
}

fn boot_state(serial: &str) -> Boot {
    let s = strip_ansi(serial);
    if s.contains("Windows Boot Manager") {
        return Boot::Disk;
    }
    if s.contains("UEFI Interactive Shell") || s.contains("Shell>") {
        return Boot::Shell;
    }
    match s.lines().filter(|l| l.contains("BdsDxe: starting Boot")).last() {
        Some(l) if l.contains("USB(") || l.contains("CDROM(") || l.contains("DVD-ROM") => Boot::Installer,
        _ => Boot::Firmware,
    }
}

fn report(dir: &Path) -> (bool, Option<String>, Option<String>) {
    let r = std::fs::read_to_string(dir.join("report.txt")).unwrap_or_default();
    let started = r.lines().any(|l| l.starts_with("PHILIUM_SETUP_STARTED"));
    let ok = r.lines().find_map(|l| l.strip_prefix("PHILIUM_SETUP_OK").map(|s| s.trim().to_string()));
    let failed = r.lines().find_map(|l| l.strip_prefix("PHILIUM_SETUP_FAILED").map(|s| s.trim().to_string()));
    (started, ok, failed)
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
    if PREP_FAILED_AT.lock().ok().and_then(|g| *g).is_some_and(|t| now() - t < PREP_RETRY_S * 1000) {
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

/// Runs dockur's own preparation up to where it would start QEMU: it downloads Windows from
/// Microsoft (kept in the media volume for the next golden), then builds the disk with drivers,
/// the answer file and the OEM folder. Prints the installer file name.
const MEDIA_SCRIPT: &str = r#"cd /run && grep -q '^\. disk\.sh' entry.sh || { echo "this dockur image changed its entry script"; exit 97; }
find /storage -mindepth 1 -maxdepth 1 ! -name '*.iso' -exec rm -rf {} +
awk '/^\. disk\.sh/{exit} {print}' entry.sh > /tmp/media.sh && bash /tmp/media.sh && echo "PHL_BASE=$(cat /storage/windows.base)""#;

async fn make_media(ctx: &Ctx, reference: &str, prep: &str, dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let oem = dir.join("oem");
    std::fs::create_dir_all(&oem).map_err(|e| e.to_string())?;
    std::fs::write(oem.join("install.bat"), INSTALL_BAT).map_err(|e| e.to_string())?;
    std::fs::write(oem.join("setup.ps1"), SETUP_PS1).map_err(|e| e.to_string())?;
    set_phase(Some("starting the helper that builds the install media".into()));
    let sock = colima_up(ctx).await?;
    set_phase(Some("getting the Windows media image".into()));
    docker(ctx, &sock, &strs(&["pull", reference]), Duration::from_secs(3600)).await?;
    docker(ctx, &sock, &strs(&["volume", "create", "--label", "app.philium.vm=1", MEDIA_VOLUME]), Duration::from_secs(60)).await?;
    let _ = docker(ctx, &sock, &strs(&["rm", "-f", prep]), Duration::from_secs(60)).await;
    docker(ctx, &sock, &["create".into(), "--name".into(), prep.into(), "--label".into(), "app.philium.vm=1".into(), "-e".into(), "KVM=N".into(), "-e".into(), "RAM_CHECK=N".into(),
        "-v".into(), format!("{MEDIA_VOLUME}:/storage"), "--entrypoint".into(), "bash".into(), reference.into(), "-c".into(), MEDIA_SCRIPT.into()], Duration::from_secs(120)).await?;
    let r = async {
        docker(ctx, &sock, &["cp".into(), format!("{}/.", oem.display()), format!("{prep}:/oem")], Duration::from_secs(120)).await?;
        set_phase(Some("downloading Windows from Microsoft and building the install media".into()));
        let out = docker(ctx, &sock, &strs(&["start", "-a", prep]), Duration::from_secs(3 * 3600)).await?;
        let name = out.lines().find_map(|l| l.trim().strip_prefix("PHL_BASE=")).map(str::trim).unwrap_or("").to_string();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
            return Err(format!("the media helper did not name the installer: {}", tail(&out, 400)));
        }
        set_phase(Some("copying the install media".into()));
        let (iso, setup) = (dir.join("install.iso"), dir.join("setup.img"));
        docker(ctx, &sock, &["cp".into(), format!("{prep}:/storage/{name}"), iso.to_string_lossy().into()], Duration::from_secs(1800)).await?;
        docker(ctx, &sock, &["cp".into(), format!("{prep}:/storage/setup.img"), setup.to_string_lossy().into()], Duration::from_secs(300)).await?;
        Ok((iso, setup))
    }
    .await;
    let _ = docker(ctx, &sock, &strs(&["rm", "-f", prep]), Duration::from_secs(60)).await;
    let _ = remove_tree(&oem);
    r
}

async fn prepare(ctx: &Arc<Ctx>, base: &Value, want: &str) -> Result<(), String> {
    let reference = base["reference"].as_str().ok_or("no Windows image")?.to_string();
    let prep = format!("{PREP_PREFIX}{}", &new_id()[..8]);
    let (cpus, mem, foot, _) = size(ctx);
    let qemu = qemu_bin()?;
    let fw = firmware(&qemu)?;
    if let Err(e) = crate::native_vm::budget_check(ctx, foot) {
        return Err(format!("waiting for memory: {e}"));
    }
    record(ctx, &prep, "prep", None, Some(want), Some(&reference), foot)?;
    let dir = root(ctx).join(&prep);
    let r = async {
        check_root(&root(ctx))?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let media = make_media(ctx, &reference, &prep, &dir).await;
        colima_stop(ctx).await;
        let (iso, setup) = media?;
        set_phase(Some("installing Windows".into()));
        std::fs::copy(&fw.vars, dir.join(VARS)).map_err(|e| format!("firmware variables: {e}"))?;
        std::fs::File::create(dir.join(DISK)).and_then(|f| f.set_len(DISK_GB << 30)).map_err(|e| format!("creating the disk: {e}"))?;
        std::fs::write(dir.join("report.txt"), b"").map_err(|e| e.to_string())?;
        launch(&qemu_args(&prep, &dir, &fw, cpus, mem, &Media::Install { iso: &iso, setup: &setup })).await?;
        install_wait(&dir).await?;
        set_phase(Some("saving the image".into()));
        for f in ["install.iso", "setup.img", "serial.log", "report.txt", "screen.png", "qemu.pid"] {
            let _ = std::fs::remove_file(dir.join(f));
        }
        let _ = std::fs::remove_file(mon_path(&dir));
        std::fs::write(dir.join("golden.json"), json!({"image": reference, "made": now(), "layout": LAYOUT}).to_string()).map_err(|e| e.to_string())?;
        std::fs::rename(&dir, root(ctx).join(want)).map_err(|e| format!("saving the golden: {e}"))?;
        Ok::<(), String>(())
    }
    .await;
    if let Err(e) = r {
        // The last screen, for whoever looks into it.
        if dir.join("screen.png").is_file() {
            let _ = std::fs::rename(dir.join("screen.png"), root(ctx).join("last-failed-install.png"));
        }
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

/// Presses a key when the installer asks for one, follows the setup's report and waits for it to
/// shut Windows down, so every write is on the disk.
async fn install_wait(dir: &Path) -> Result<(), String> {
    let end = Instant::now() + Duration::from_secs(4 * 3600);
    let mut key_sent = false;
    let mut last_shot = Instant::now();
    let mut ok_at: Option<Instant> = None;
    loop {
        let alive = qemu_pid(dir).is_some();
        let (started, ok, failed) = report(dir);
        if let Some(m) = failed {
            screenshot(dir, &dir.join("screen.png")).await;
            return Err(format!("Windows setup failed: {m}"));
        }
        if ok.is_some() {
            if !alive {
                return Ok(());
            }
            set_phase(Some("shutting Windows down".into()));
            let t = *ok_at.get_or_insert_with(Instant::now);
            if t.elapsed() > Duration::from_secs(600) {
                let _ = monitor(dir, "system_powerdown").await;
                if t.elapsed() > Duration::from_secs(900) {
                    return Err("Windows did not shut down after its setup finished".into());
                }
            }
        } else if !alive {
            return Err(format!("the Windows VM stopped during install{}", if started { " (after the setup started)" } else { "" }));
        } else if started {
            set_phase(Some("installing Node, Git and the runner in Windows".into()));
        }
        if Instant::now() > end {
            screenshot(dir, &dir.join("screen.png")).await;
            return Err("the Windows install did not finish within 4 hours".into());
        }
        if !key_sent {
            match boot_state(&std::fs::read_to_string(dir.join("serial.log")).unwrap_or_default()) {
                Boot::Installer => {
                    // Several presses over a few seconds: the prompt shows briefly, a little after
                    // the firmware hands over, and extra presses land before Setup reads input.
                    for _ in 0..12 {
                        let _ = monitor(dir, "sendkey ret").await;
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    }
                    key_sent = true;
                }
                Boot::Disk => key_sent = true,
                Boot::Shell => {
                    screenshot(dir, &dir.join("screen.png")).await;
                    return Err("the VM found nothing to boot (UEFI shell); the install media looks broken".into());
                }
                Boot::Firmware => {}
            }
        }
        if last_shot.elapsed() > Duration::from_secs(120) {
            screenshot(dir, &dir.join("screen.png")).await;
            last_shot = Instant::now();
        }
        tokio::time::sleep(Duration::from_secs(if key_sent { 15 } else { 1 })).await;
    }
}

/// A copy-on-write clone (APFS), so a lease costs no time and only the space it changes.
async fn clone_file(src: &Path, dst: &Path) -> Result<(), String> {
    let out = tokio::process::Command::new("cp").arg("-c").arg(src).arg(dst).output().await.map_err(|e| format!("cp: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("cloning {} failed: {}", src.display(), String::from_utf8_lossy(&out.stderr).trim())) }
}

// ---------------------------------------------------------------- per-lease VMs

/// What the runner in the VM reads: the hash of a token only Philium knows, never the token.
fn lease_config(token: &str, minutes: i64) -> Value {
    let token_sha: String = Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    json!({"listen": format!("0.0.0.0:{RUNNER_PORT}"), "token_sha256": token_sha, "reset_paths": crate::native_fixture::signin_reset_paths(),
        "installers": {}, "max_timeout_s": (minutes.max(5) * 60) + 600})
}

/// The lease disc: this build's runner and its config, found in Windows by `LEASE_MARKER`.
async fn make_disc(dir: &Path, cfg: &Value) -> Result<PathBuf, String> {
    let src = dir.join("disc");
    std::fs::create_dir_all(&src).map_err(|e| e.to_string())?;
    std::fs::write(src.join(LEASE_MARKER), dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()).map_err(|e| e.to_string())?;
    std::fs::write(src.join("runner.mjs"), RUNNER_JS).map_err(|e| e.to_string())?;
    std::fs::write(src.join("runner.json"), cfg.to_string()).map_err(|e| e.to_string())?;
    let disc = dir.join("lease.iso");
    let out = tokio::process::Command::new("hdiutil")
        .args(["makehybrid", "-quiet", "-iso", "-joliet", "-default-volume-name", "PHILIUM", "-o"])
        .arg(&disc)
        .arg(&src)
        .output()
        .await
        .map_err(|e| format!("hdiutil: {e}"))?;
    let _ = remove_tree(&src);
    if !out.status.success() {
        return Err(format!("making the lease disc failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(disc)
}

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
    match start_lease_vm(ctx, &name, &golden, cpus, mem, minutes).await {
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

async fn start_lease_vm(ctx: &Arc<Ctx>, name: &str, golden: &str, cpus: usize, mem: u64, minutes: i64) -> Result<String, String> {
    let qemu = qemu_bin()?;
    let fw = firmware(&qemu)?;
    let dir = root(ctx).join(name);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let g = root(ctx).join(golden);
    clone_file(&g.join(DISK), &dir.join(DISK)).await?;
    clone_file(&g.join(VARS), &dir.join(VARS)).await?;
    let token = crate::hal::random_token() + &crate::hal::random_token();
    let disc = make_disc(&dir, &lease_config(&token, minutes)).await?;
    launch(&qemu_args(name, &dir, &fw, cpus, mem, &Media::Lease { disc: &disc })).await?;
    let usernet = monitor(&dir, "info usernet").await?;
    let port = parse_hostfwd_port(&usernet).ok_or_else(|| format!("QEMU reports no runner port: {}", tail(&usernet, 300)))?;
    let base_url = format!("http://{LOOPBACK}:{port}");
    let end = Instant::now() + Duration::from_secs(900);
    let mut last = String::new();
    while Instant::now() < end {
        if qemu_pid(&dir).is_none() {
            return Err("the Windows VM stopped while booting".into());
        }
        match crate::native::call(ctx, "runner_register", json!({"name": name, "base_url": base_url, "token": token})).await {
            Ok(r) if r["info"]["gui"]["session"] == true => return r["id"].as_str().map(str::to_string).ok_or_else(|| "runner registration returned no id".into()),
            Ok(r) => last = format!("no GUI session yet: {}", r["info"]["gui"]),
            Err(e) => last = e,
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    screenshot(&dir, &root(ctx).join("last-failed-lease.png")).await;
    Err(format!("the runner in Windows did not become ready: {last}"))
}

/// Delete a file or folder tree, including read-only folders.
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
    let dir = root(ctx).join(name);
    if row["kind"] != "golden" {
        kill_vm(&dir).await;
        if qemu_pid(&dir).is_some() {
            let e = format!("the QEMU process of {name} did not stop");
            ctx.db.exec("UPDATE native_vms SET detail=?2 WHERE name=?1", params![name, e])?;
            return Err(e);
        }
        let _ = std::fs::remove_file(mon_path(&dir));
        if row["kind"] == "prep" {
            // A media helper container may still run if Philium stopped mid-download.
            if let Some(sock) = colima_socket(ctx).await {
                let _ = docker(ctx, &sock, &strs(&["rm", "-f", name]), Duration::from_secs(120)).await;
            }
        }
    }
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
    // The media helper left running by a quit mid-install goes too.
    if !PREPARING.lock().map(|g| g.is_some()).unwrap_or(true) && which("colima").is_some() {
        colima_stop(ctx).await;
    }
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
        "dir": root(ctx),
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

    fn fw() -> Firmware {
        Firmware { code: "/q/code.fd".into(), vars: "/q/vars.fd".into() }
    }

    #[test]
    fn runner_never_pipes_powershell_scripts_through_command_dash() {
        // `powershell -Command -` runs stdin line by line: multi-line GUI scripts silently
        // printed nothing, so the Windows readiness probe never saw its window.
        assert!(!RUNNER_JS.contains("'-Command', '-'"), "runner.mjs must run stdin as one script block (PS_BOOT)");
        assert!(RUNNER_JS.contains("[ScriptBlock]::Create([Console]::In.ReadToEnd())"));
    }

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
    fn finds_plain_uefi_firmware_from_the_descriptor() {
        let d = json!({"interface-types": ["uefi"], "mapping": {"device": "flash", "executable": {"filename": "/c.fd", "format": "raw"}, "nvram-template": {"filename": "/v.fd", "format": "raw"}},
            "targets": [{"architecture": "aarch64", "machines": ["virt-*"]}], "features": ["verbose-static"]});
        assert_eq!(parse_firmware(&d, "aarch64"), Some(Firmware { code: "/c.fd".into(), vars: "/v.fd".into() }));
        assert_eq!(parse_firmware(&d, "x86_64"), None);
        let mut secure = d.clone();
        secure["features"] = json!(["secure-boot"]);
        assert_eq!(parse_firmware(&secure, "aarch64"), None);
    }

    #[test]
    fn lease_vms_get_hvf_a_loopback_port_and_their_disc_only() {
        let a = qemu_args("phl-wvm-x", Path::new("/r/phl-wvm-x"), &fw(), 3, 4096, &Media::Lease { disc: Path::new("/r/phl-wvm-x/lease.iso") }).join(" ");
        assert!(a.contains("accel=hvf") && a.contains("-smp 3 -m 4096"), "{a}");
        assert!(a.contains(&format!("hostfwd=tcp:127.0.0.1:0-:{RUNNER_PORT}")), "the runner is forwarded on loopback only: {a}");
        assert!(!a.contains("guestfwd") && !a.contains("usb-storage"), "{a}");
        assert!(a.contains("file=/r/phl-wvm-x/lease.iso") && a.contains("scsi-cd"), "{a}");
        assert!(a.contains("file=/r/phl-wvm-x/data.img") && a.contains("file=/r/phl-wvm-x/vars.fd") && a.contains("readonly=on,file=/q/code.fd"), "{a}");
        assert!(a.contains("-daemonize -pidfile /r/phl-wvm-x/qemu.pid"), "{a}");
    }

    #[test]
    fn the_install_reports_through_a_file_and_paths_cannot_add_options() {
        let dir = Path::new("/r/a,b");
        let a = qemu_args("p", dir, &fw(), 2, 4096, &Media::Install { iso: Path::new("/r/a,b/install.iso"), setup: Path::new("/r/a,b/setup.img") }).join(" ");
        assert!(a.contains(&format!("guestfwd=tcp:{REPORT_ADDR}-file:/r/a,,b/report.txt")), "{a}");
        assert!(a.contains("file=/r/a,,b/install.iso") && !a.contains("file=/r/a,b/") && !a.contains("unix:/r/a,b/"), "{a}");
        assert!(SETUP_PS1.contains(&REPORT_ADDR.replace(":9", "")) && SETUP_PS1.contains("PHILIUM_SETUP_OK"));
    }

    #[test]
    fn reads_the_runner_port_from_the_monitor() {
        let out = "\x1b[K\x1b[Dinfo usernet\x1b[K\r\nHub -1 (n0):\r\n  Protocol[State]    FD  Source Address  Port   Dest. Address  Port RecvQ SendQ\r\n  TCP[HOST_FORWARD]  16       127.0.0.1 64503       10.0.2.15  7381     0     0\r\n(qemu) ";
        assert_eq!(parse_hostfwd_port(&strip_ansi(out)), Some(64503));
        assert_eq!(parse_hostfwd_port("Hub -1 (n0):\n"), None);
    }

    #[test]
    fn presses_the_key_only_for_the_installer() {
        let fw = "UEFI firmware (version x)\nBdsDxe: failed to load Boot0002 \"UEFI QEMU QEMU HARDDISK \" from PciRoot(0x0)/Pci(0x3,0x0)/Scsi(0x0,0x0): Not Found\n";
        assert_eq!(boot_state(fw), Boot::Firmware);
        let usb = format!("{fw}BdsDxe: starting Boot0001 \"UEFI QEMU QEMU USB HARDDRIVE 1-0000:00:01.0-3\" from PciRoot(0x0)/Pci(0x1,0x0)/USB(0x2,0x0)\n");
        assert_eq!(boot_state(&usb), Boot::Installer);
        assert_eq!(boot_state(&format!("{usb}BdsDxe: starting Boot0004 \"Windows Boot Manager\" from HD(1,GPT,X)\n")), Boot::Disk);
        assert_eq!(boot_state("UEFI Interactive Shell v2.2\nShell> "), Boot::Shell);
    }

    #[test]
    fn follows_the_setup_report() {
        let d = crate::ctx::test_dir("win-report");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("report.txt"), "PHILIUM_SETUP_STARTED\nPHILIUM_SETUP_OK node v1; git v2\n").unwrap();
        assert_eq!(report(&d), (true, Some("node v1; git v2".into()), None));
        std::fs::write(d.join("report.txt"), "PHILIUM_SETUP_STARTED\nPHILIUM_SETUP_FAILED no network\n").unwrap();
        assert_eq!(report(&d), (true, None, Some("no network".into())));
    }

    #[test]
    fn the_setup_never_carries_a_token_and_finds_the_lease_disc() {
        for secret in ["token_sha256", "Bearer", "runner.json\" -Value"] {
            assert!(!SETUP_PS1.contains(secret), "{secret}");
        }
        assert!(SETUP_PS1.contains(LEASE_MARKER), "start.cmd finds the lease disc by its marker");
        assert!(INSTALL_BAT.contains("setup.ps1"));
        let cfg = lease_config("secret-token", 30);
        assert!(!cfg.to_string().contains("secret-token") && cfg["token_sha256"].as_str().unwrap().len() == 64);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_lease_disc_holds_the_runner_and_no_token() {
        let d = crate::ctx::test_dir("win-disc").join("phl-wvm-t");
        std::fs::create_dir_all(&d).unwrap();
        let disc = make_disc(&d, &lease_config("secret-token", 30)).await.unwrap();
        let bytes = std::fs::read(&disc).unwrap();
        let has = |s: &str| bytes.windows(s.len()).any(|w| w == s.as_bytes());
        assert!(has("token_sha256") && !has("secret-token"));
        assert!(!d.join("disc").exists(), "the staging folder is removed");
    }

    #[test]
    fn removes_read_only_trees() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::ctx::test_dir("win-rm").join("vm");
        let inner = d.join("a/b");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("x"), "x").unwrap();
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o555)).unwrap();
        remove_tree(&d).unwrap();
        assert!(!d.exists());
        remove_tree(&d).unwrap();
    }

    #[test]
    fn the_vm_folder_is_absolute_and_not_in_app_support_by_default() {
        assert!(check_root(Path::new("relative/win")).is_err());
        assert!(check_root(Path::new("/Users/x/Philium/.native-win")).is_ok());
        let ctx = Ctx::test();
        assert!(root(&ctx).starts_with(&ctx.root));
        assert!(mon_path(Path::new("/short/phl-wvm-x")).starts_with("/short"));
        assert!(mon_path(&Path::new("/").join("x".repeat(120)).join("phl-wvm-x")).starts_with(std::env::temp_dir()));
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
