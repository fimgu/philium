//! Bounded subprocesses, safe repository paths and delta rendering.
//!
//! Used by the Changes view (`render_delta`) and composer @-file mentions (`files`, `source`).
//! Every subprocess runs in its own process group, is capped in output and time, and is
//! killed with its children when either limit is hit.
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const TEXT_CAP: usize = 256 * 1024;
const PATCH_CAP: usize = 512 * 1024;
const LIST_CAP: usize = 8 * 1024 * 1024;
const MAX_LISTED: usize = 20000;
const GIT_DEADLINE: Duration = Duration::from_secs(15);

// Own a fresh process group, never the application's group. Kill descendants too:
// a helper may retain stdout after the Git parent exits.
struct OwnedProcess(Option<std::process::Child>);
impl OwnedProcess {
    fn terminate(&mut self) {
        if let Some(child) = self.0.as_mut() {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            #[cfg(windows)]
            {
                // taskkill targets only the owned PID and its descendants. It is
                // itself bounded, and the direct child is killed below as well.
                if let Ok(mut killer) = Command::new("taskkill")
                    .args(["/PID", &child.id().to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let until = Instant::now() + Duration::from_millis(500);
                    while matches!(killer.try_wait(), Ok(None)) && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let _ = killer.kill();
                    std::thread::spawn(move || {
                        let _ = killer.wait();
                    });
                }
            }
            let _ = child.kill();
        }
    }
}
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        self.terminate();
        if let Some(mut child) = self.0.take() {
            // Reap without an unbounded wait on the request's blocking worker.
            if !matches!(child.try_wait(), Ok(Some(_))) {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
        }
    }
}

fn run_command(
    command: Command,
    cap: usize,
    diff: bool,
    timeout: Duration,
) -> Result<(Vec<u8>, bool), String> {
    run_command_input(command, cap, diff, timeout, None)
}

fn run_command_input(mut command: Command, cap: usize, diff: bool, timeout: Duration, input: Option<Vec<u8>>) -> Result<(Vec<u8>, bool), String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let deadline = Instant::now() + timeout;
    let child = command
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut owned = OwnedProcess(Some(child));
    if let Some(input) = input {
        let mut stdin = owned.0.as_mut().unwrap().stdin.take().ok_or("missing stdin")?;
        std::thread::spawn(move || { use std::io::Write; let _ = stdin.write_all(&input); });
    }
    let stdout = owned
        .0
        .as_mut()
        .unwrap()
        .stdout
        .take()
        .ok_or("missing git stdout")?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let result = stdout
            .take(cap as u64 + 1)
            .read_to_end(&mut out)
            .map(|_| out);
        let _ = tx.send(result);
    });
    let mut out = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "git inspection exceeded its execution deadline")?
        .map_err(|e| e.to_string())?;
    let truncated = out.len() > cap;
    if truncated {
        owned.terminate();
    }
    let status = loop {
        if let Some(status) = owned
            .0
            .as_mut()
            .unwrap()
            .try_wait()
            .map_err(|e| e.to_string())?
        {
            break status;
        }
        if Instant::now() >= deadline {
            return Err("git inspection exceeded its execution deadline".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    out.truncate(cap);
    if !truncated && !status.success() && !(diff && status.code() == Some(1)) {
        return Err("git inspection failed (repository or revision unavailable)".into());
    }
    Ok((out, truncated))
}

// main adopts the login PATH before RPC dispatch. Resolve afresh, without a shell.
pub fn render_delta(patch: &str) -> Result<(String, bool), String> {
    delta_patch(delta_on_path(std::env::var_os("PATH")), patch)
}

fn delta_on_path(path: Option<std::ffi::OsString>) -> Option<PathBuf> {
    std::env::split_paths(&path?).map(|p| p.join(if cfg!(windows) { "delta.exe" } else { "delta" })).find(|p| {
        let Ok(m) = std::fs::metadata(p) else { return false };
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; m.is_file() && m.permissions().mode() & 0o111 != 0 }
        #[cfg(not(unix))]
        { m.is_file() }
    })
}

fn delta_patch(exe: Option<PathBuf>, patch: &str) -> Result<(String, bool), String> {
    let exe = exe.ok_or("Delta is not installed on the login PATH. Showing native diff.")?;
    let mut command = Command::new(exe);
    command.args(["--no-gitconfig", "--paging=never", "--true-color=always", "--dark", "--width=120"])
        .env("CLICOLOR_FORCE", "1").env("TERM", "xterm-256color");
    let (out, truncated) = run_command_input(command, PATCH_CAP * 4, false, Duration::from_secs(5),
        Some(patch.as_bytes()[..patch.len().min(PATCH_CAP)].to_vec()))
        .map_err(|_| "Delta failed or exceeded its execution deadline. Showing native diff.".to_string())?;
    Ok((bounded_text(&out, PATCH_CAP * 4), truncated))
}

// Never use workspace::git here: it trims output and has no execution deadline.
// All inspection Git entry points, including revision fallback, use this wrapper.

pub fn private_name(path: &Path) -> bool {
    let normalized = path.to_string_lossy().to_ascii_lowercase();
    if [".config/gh", ".config/gcloud", ".config/hub", ".config/op"]
        .iter()
        .any(|p| {
            normalized == *p
                || normalized.starts_with(&format!("{p}/"))
                || normalized.contains(&format!("/{p}/"))
        })
    {
        return true;
    }
    path.components()
        .filter_map(|c| c.as_os_str().to_str())
        .any(|part| {
            let p = part.to_ascii_lowercase();
            p == ".git"
                || p == ".env"
                || p.starts_with(".env.")
                || p.ends_with(".pem")
                || p.ends_with(".key")
                || matches!(
                    p.as_str(),
                    ".ssh"
                        | ".aws"
                        | ".azure"
                        | ".kube"
                        | ".gnupg"
                        | ".docker"
                        | ".netrc"
                        | ".git-credentials"
                        | ".npmrc"
                        | ".pypirc"
                        | ".password-store"
                        | ".vault-token"
                        | "credentials"
                        | "credentials.json"
                        | "secrets.json"
                        | "id_rsa"
                        | "id_ed25519"
                        | ".jcode"
                        | ".claude"
                        | ".codex"
                        | ".zsh_history"
                        | ".bash_history"
                        | ".python_history"
                        | ".node_repl_history"
                        | ".terraform.d"
                )
        })
}

fn vault_hit(path: &Path) -> bool {
    crate::secrets::dir()
        .map(|v| {
            path.starts_with(v)
                || v.canonicalize()
                    .map(|v| path.starts_with(v))
                    .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// Validate even missing paths by resolving every existing ancestor. Reject symlinks
/// altogether, including in-tree links, so a diff can never expose a link target.
pub fn checked(root: &Path, path: &str) -> Result<PathBuf, String> {
    if path.is_empty()
        || path.contains('\0')
        || path.contains('\\')
        || path.contains(':')
        || path
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        || private_name(Path::new(path))
    {
        return Err("invalid or private inspection path".into());
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    if vault_hit(&root) {
        return Err("private vault is not inspectable".into());
    }
    let mut full = root.clone();
    for part in Path::new(path).components() {
        full.push(part);
        match std::fs::symlink_metadata(&full) {
            Ok(m) => {
                if m.file_type().is_symlink() {
                    return Err("symlink inspection is not allowed".into());
                }
                let resolved = full.canonicalize().map_err(|e| e.to_string())?;
                if !resolved.starts_with(&root)
                    || vault_hit(&resolved)
                    || private_name(&resolved.strip_prefix(&root).unwrap_or(&resolved))
                {
                    return Err("inspection path escapes repository or is private".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    if std::fs::symlink_metadata(&full)
        .map(|m| !m.is_file())
        .unwrap_or(false)
    {
        return Err("inspection path is not a regular file".into());
    }
    Ok(full)
}

fn bounded_text(bytes: &[u8], cap: usize) -> String {
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    if text.len() > cap {
        let mut end = cap;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}


fn git(root: &Path, args: &[&str], cap: usize) -> Result<(Vec<u8>, bool), String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "-c", "core.quotepath=false", "-c", "color.ui=false"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0");
    run_command(command, cap, false, GIT_DEADLINE)
}

/// Tracked and untracked (not ignored) files in a checkout, private paths left out.
pub fn files(root: &Path) -> Result<Value, String> {
    let (bytes, capped) = git(root, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"], LIST_CAP)?;
    let mut seen = std::collections::BTreeSet::new();
    for p in bytes.split(|b| *b == 0).filter_map(|p| std::str::from_utf8(p).ok()) {
        if !p.is_empty() && !private_name(Path::new(p)) {
            seen.insert(p.to_string());
        }
    }
    let truncated = capped || seen.len() > MAX_LISTED;
    let files: Vec<Value> = seen.into_iter().take(MAX_LISTED).map(|p| json!({ "path": p })).collect();
    Ok(json!({ "files": files, "truncated": truncated }))
}

/// A checkout file as text, at most 256 KiB. Binary files have `text: null`.
pub fn source(root: &Path, path: &str) -> Result<Value, String> {
    let full = checked(root, path)?;
    let f = match std::fs::File::open(&full) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({ "path": path, "text": null, "exists": false })),
        Err(e) => return Err(e.to_string()),
    };
    if !f.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("inspection path is not a regular file".into());
    }
    let mut bytes = Vec::new();
    f.take(TEXT_CAP as u64 + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let truncated = bytes.len() > TEXT_CAP;
    bytes.truncate(TEXT_CAP);
    let binary = bytes.contains(&0) || (!truncated && std::str::from_utf8(&bytes).is_err());
    let text = (!binary).then(|| bounded_text(&bytes, TEXT_CAP));
    Ok(json!({ "path": path, "text": text, "exists": true, "binary": binary, "truncated": truncated }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("philium-inspect-{name}-{}", crate::db::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(unix)]
    fn fake_exe(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[cfg(unix)]
    fn assert_stopped(pid: i32) {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let out = Command::new("ps").args(["-p", &pid.to_string(), "-o", "stat="]).output().unwrap();
            let state = String::from_utf8_lossy(&out.stdout);
            // A killed orphan can briefly await the OS init process's reap.
            if state.trim().is_empty() || state.trim().starts_with('Z') {
                return;
            }
            assert!(Instant::now() < until, "owned process {pid} remains live: {state}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn delta_missing_falls_back_with_notice() {
        assert!(delta_on_path(None).is_none());
        assert!(delta_on_path(Some("/nonexistent-philium-delta".into())).is_none());
        assert!(delta_patch(None, "patch").unwrap_err().contains("native diff"));
        assert!(delta_patch(Some(PathBuf::from("/nonexistent-philium-delta")), "patch").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn delta_output_and_time_are_bounded() {
        let d = scratch("delta");
        let big = fake_exe(&d, "big", "cat >/dev/null; head -c 3000000 /dev/zero | tr '\\0' 'x'");
        let (out, capped) = delta_patch(Some(big), "p").unwrap();
        assert!(capped && out.len() <= PATCH_CAP * 4);
        let slow = fake_exe(&d, "slow", "sleep 30");
        let start = Instant::now();
        let err = delta_patch(Some(slow), "p").unwrap_err();
        assert!(err.contains("Showing native diff") && start.elapsed() < Duration::from_secs(10));
        let bad = fake_exe(&d, "bad", "cat >/dev/null; exit 2");
        assert!(delta_patch(Some(bad), "p").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn real_delta_renders_odd_paths() {
        let Some(exe) = delta_on_path(std::env::var_os("PATH")) else {
            eprintln!("delta not installed, skipping");
            return;
        };
        for patch in [
            "diff --git a/file name.py b/file name.py\n--- a/file name.py\n+++ b/file name.py\n@@ -1 +1 @@\n-old\n+new\n",
            "diff --git a/old name b/new name\nsimilarity index 100%\nrename from old name\nrename to new name\n",
            "Binary files a/image.bin and b/image.bin differ\n",
        ] {
            let (ansi, capped) = delta_patch(Some(exe.clone()), patch).unwrap();
            assert!(!ansi.is_empty() && !capped);
        }
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_deadline_covers_silent_reads_wait_and_inherited_stdout() {
        let d = scratch("deadline");
        for (name, script) in [
            ("silent", "echo $$ > \"$1\"; exec sleep 30"),
            ("closed", "echo $$ > \"$1\"; exec 1>&-; exec sleep 30"),
            ("inherited", "sleep 30 & echo $! > \"$1\"; exit 0"),
        ] {
            let pidfile = d.join(name);
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script, "fixture", pidfile.to_str().unwrap()]);
            let start = Instant::now();
            let err = run_command(command, 1024, false, Duration::from_millis(200)).unwrap_err();
            assert!(err.contains("deadline"), "{name}: {err}");
            assert!(start.elapsed() < Duration::from_secs(2), "{name} exceeded bound");
            assert_stopped(std::fs::read_to_string(pidfile).unwrap().trim().parse().unwrap());
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn output_cap_kills_and_reaps_owned_writer() {
        let d = scratch("cap");
        let pidfile = d.join("writer-pid");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo $$ > \"$1\"; while :; do printf '0123456789'; done", "fixture", pidfile.to_str().unwrap()]);
        let start = Instant::now();
        let (bytes, truncated) = run_command(command, 100, false, Duration::from_secs(2)).unwrap();
        assert_eq!(bytes.len(), 100);
        assert!(truncated && start.elapsed() < Duration::from_secs(2));
        assert_stopped(std::fs::read_to_string(pidfile).unwrap().trim().parse().unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn files_and_source_stay_inside_the_checkout_and_skip_private_paths() {
        let d = scratch("files");
        let git = |args: &[&str]| assert!(Command::new("git").args(args).current_dir(&d).output().unwrap().status.success());
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(d.join("a.py"), "print(1)\n").unwrap();
        std::fs::write(d.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(d.join("bin.dat"), [0u8, 1, 2]).unwrap();
        std::fs::write(d.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(d.join("ignored.txt"), "x").unwrap();
        git(&["add", "a.py", ".gitignore"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "base", "--no-gpg-sign"]);
        std::fs::write(d.join("new.rs"), "fn main() {}\n").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", d.join("link")).unwrap();

        let listed = files(&d).unwrap().to_string();
        assert!(listed.contains("a.py") && listed.contains("new.rs"), "{listed}");
        assert!(!listed.contains(".env") && !listed.contains("ignored.txt"), "{listed}");

        assert_eq!(source(&d, "a.py").unwrap()["text"], "print(1)\n");
        assert_eq!(source(&d, "bin.dat").unwrap()["binary"], true);
        assert_eq!(source(&d, "gone.py").unwrap()["exists"], false);
        for bad in ["../etc/passwd", "/etc/hosts", ".env", "link", ".git/config", "a/../a.py"] {
            assert!(source(&d, bad).is_err(), "{bad} should be refused");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
