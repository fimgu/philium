//! Zero-interference shims and build slots for agent shells.
//!
//! `<data_dir>/bin` goes first on every agent's `PATH`. Its `open`/`xdg-open` shims stop shell
//! commands from popping host browsers or apps, `gh` uses the repo's chosen account, and `go`
//! plus `philium-compile-gate` queue heavy compiles so parallel agents do not swap the machine.
use std::{env, path::{Path, PathBuf}};

use crate::ctx::Ctx;

const OPEN_SHIM: &str = r#"#!/bin/sh
# Philium Zero-Interference Guard: prevents agent shell commands from opening
# host Firefox, Safari, or macOS desktop apps on the user's screen.
set -eu
agent="${PHILIUM_AGENT:-agent}"
first=""
for arg in "$@"; do
  case "$arg" in
    -*) ;;
    *) first="$arg"; break ;;
  esac
done
case "$first" in
  http://*|https://*)
    printf "Philium Zero-Interference: blocked opening %s in host browser (agent: %s).\nUse your isolated Philium browser tool (browser_open) instead so you never touch the user's Firefox or desktop.\n" "$first" "$agent" >&2
    exit 0
    ;;
  *)
    printf "Philium Zero-Interference: blocked launching host GUI app/file '%s' (agent: %s).\nRun tools headlessly instead.\n" "${first:-$*}" "$agent" >&2
    exit 1
    ;;
esac
"#;

pub fn shim_bin_dir(ctx: &Ctx) -> PathBuf {
    ctx.data_dir.join("bin")
}

pub fn open_shim_path(ctx: &Ctx) -> PathBuf {
    shim_bin_dir(ctx).join("open")
}

/// Local Go admission control for trusted agents. `-trimpath` lets every worktree of a repo
/// reuse one cache; Philium turns it on for tests only when the repo's tests do not locate
/// files through `runtime.Caller` (see `agents::go_env`). `go test` and `go run` queue only
/// their compiler and linker processes, through `COMPILE_GATE`, so a running test holds nothing.
const GO_SHIM: &str = r#"#!/bin/sh
# Philium Go concurrency limit and optional cross-worktree cache reuse.
SELF_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REAL_GO=""
OLD_IFS="$IFS"
IFS=:
for d in $PATH; do
  [ -z "$d" ] && continue
  [ "$d" = "$SELF_DIR" ] && continue
  if [ -x "$d/go" ] && [ ! -d "$d/go" ]; then
    REAL_GO="$d/go"
    break
  fi
done
IFS="$OLD_IFS"
if [ -z "$REAL_GO" ]; then
  echo "go: command not found" >&2
  exit 127
fi
if [ "${PHILIUM_GO_SHIM:-1}" = "0" ] || [ -n "${PHILIUM_GO_SLOT:-}" ]; then
  exec "$REAL_GO" "$@"
fi
# Go's global -C flag, when present, must remain the first flag.
if [ "${1:-}" = "-C" ]; then
  [ "$#" -ge 3 ] || exec "$REAL_GO" "$@"
  cd_flag="$1"
  cd_value="$2"
  shift 2
elif [ "${1#-C=}" != "${1:-}" ]; then
  cd_flag="$1"
  shift
fi
sub="${1:-}"
queue=0
trim=0
gate=0
case "$sub" in
  build|install|vet) queue=1; gate=1; [ "${PHILIUM_GO_TRIMPATH:-0}" = "1" ] && trim=1 ;;
  test) gate=1
    case "${PHILIUM_GO_TRIMPATH_TESTS:-0}" in
      1) trim=1 ;;
      # Tests that find files through runtime.Caller need real paths. Check only the packages
      # under test, so one such package does not stop every other test sharing the cache.
      # Anything that is not a plain ./ package (import paths, ../) checks the whole repo.
      auto) specs=""; whole=0
        for a in "$@"; do
          case "$a" in
            test|-*) ;;
            *.go) specs="$specs|${a#./}" ;;
            .) specs="$specs|:(glob)*_test.go" ;;
            ./...) specs="$specs|:(glob)**/*_test.go" ;;
            ./*/...) d="${a#./}"; specs="$specs|:(glob)${d%/...}/**/*_test.go" ;;
            ./../*|./*..*) whole=1 ;;
            ./*) d="${a#./}"; specs="$specs|:(glob)${d%/}/*_test.go" ;;
            */*) whole=1 ;;
          esac
        done
        [ -n "$specs" ] || whole=1
        if [ "$whole" = 1 ]; then
          git -C "${cd_value:-.}" grep -q -F 'runtime.Caller' -- '*_test.go' 2>/dev/null || trim=1
        else
          old_ifs="$IFS"; IFS='|'; set -f
          # shellcheck disable=SC2086
          git -C "${cd_value:-.}" grep -q -F 'runtime.Caller' -- ${specs#|} 2>/dev/null || trim=1
          IFS="$old_ifs"; set +f
        fi ;;
    esac ;;
  run) gate=1 ;;
esac
case " ${GOFLAGS:-} $* " in *" -trimpath"*) trim=0 ;; esac
case " ${GOFLAGS:-} $* " in *" -toolexec"*) gate=0 ;; esac
{ [ -x "$SELF_DIR/philium-compile-gate" ] && [ -n "${PHILIUM_BUILD_SLOT_DIR:-}" ] && [ -n "${PHILIUM_COMPILE_SLOTS:-}" ]; } || gate=0
# The compile gate already bounds the machine; the whole-build queue is only its fallback.
[ "$gate" = "1" ] && queue=0
if [ "$trim" = "1" ] || [ "$gate" = "1" ]; then
  shift
  [ "$gate" = "1" ] && set -- "-toolexec=\"$SELF_DIR/philium-compile-gate\"" "$@"
  [ "$trim" = "1" ] && set -- -trimpath "$@"
  set -- "$sub" "$@"
fi
case "${cd_flag:-}" in
  -C) set -- "$cd_flag" "$cd_value" "$@" ;;
  -C=*) set -- "$cd_flag" "$@" ;;
esac
if [ "$queue" = "0" ] || [ ! -x /usr/bin/lockf ] || [ -z "${PHILIUM_BUILD_SLOT_DIR:-}" ]; then
  exec "$REAL_GO" "$@"
fi
slots="${PHILIUM_BUILD_SLOTS:-4}"
case "$slots" in ''|*[!0-9]*) slots=4 ;; esac
[ "$slots" -lt 1 ] && slots=1
dir="$PHILIUM_BUILD_SLOT_DIR"
mkdir -p "$dir" || exit 1
attempt=$(mktemp "$dir/attempt.XXXXXX") || exit 1
trap 'rm -f "$attempt"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
waited=0
while :; do
  i=1
  while [ "$i" -le "$slots" ]; do
    (
      /usr/bin/lockf -s -t 0 9 || exit "$?"
      # Keep the FD open across exec. Distinguish contention from Go exit 75.
      printf '.' >&8
      PHILIUM_GO_SLOT=1 exec "$REAL_GO" "$@" 8>&-
    ) 9>>"$dir/slot-$i" 8>"$attempt"
    rc=$?
    if [ -s "$attempt" ] || [ "$rc" != "75" ]; then exit "$rc"; fi
    i=$((i + 1))
  done
  if [ "$waited" = "0" ]; then
    echo "philium: all $slots build slots are busy, waiting for one to free up..." >&2
    waited=1
  fi
  sleep 1
done
"#;

/// `go -toolexec` wrapper: holds one of PHILIUM_COMPILE_SLOTS machine-wide slots only while a
/// compiler or linker runs. Everything else (the test binary itself, `-V=full` probes) runs free.
const COMPILE_GATE: &str = r#"#!/bin/sh
case "${1##*/}" in compile|link|asm|cgo) ;; *) exec "$@" ;; esac
case " $* " in *" -V=full "*|*" -V=full") exec "$@" ;; esac
n="${PHILIUM_COMPILE_SLOTS:-}"
case "$n" in ''|*[!0-9]*|0) exec "$@" ;; esac
dir="${PHILIUM_BUILD_SLOT_DIR:-}"
{ [ -n "$dir" ] && [ -x /usr/bin/lockf ] && mkdir -p "$dir"; } || exec "$@"
# Take the first free slot; when all are busy, wait on one picked by pid. lockf exits 75
# on contention; a tool that itself exits 75 is just run again, which is harmless.
start=$(( $$ % n ))
i=0
while [ "$i" -lt "$n" ]; do
  k=$(( (start + i) % n + 1 ))
  /usr/bin/lockf -s -k -t 0 "$dir/compile-$k" "$@"
  rc=$?
  [ "$rc" = "75" ] || exit "$rc"
  i=$((i + 1))
done
exec /usr/bin/lockf -s -k "$dir/compile-$(( start + 1 ))" "$@"
"#;

/// Machine-wide compiler processes for all agents together. Bounded by cores and by memory:
/// one Go compile of a large package can take over 3 GB, so one per core swaps a 16 GB laptop.
pub fn compile_slots() -> usize {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    compile_slots_for(cores, host_mem_mb())
}

/// Memory budgeted per heavy compiler process. All compiles together may use half of RAM.
const COMPILE_MB_PER_SLOT: u64 = 3584;

pub(crate) fn compile_slots_for(cores: usize, host_mb: u64) -> usize {
    let by_mem = (host_mb / 2 / COMPILE_MB_PER_SLOT) as usize;
    cores.min(by_mem).max(1)
}

/// Per-profile build slots. Start conservatively: one Go invocation can use all cores.
pub fn build_slots(ctx: &Ctx) -> usize {
    let fallback = std::thread::available_parallelism().map(|n| (n.get() / 4).clamp(1, 4)).unwrap_or(2);
    ctx.setting("build.slots", "").trim().parse::<usize>().ok().filter(|n| (1..=64).contains(n)).unwrap_or(fallback)
}

/// Keep a folder out of Spotlight's index. A `.metadata_never_index` file in the folder stops
/// Spotlight from indexing everything under it, which for a build cache saves a whole core.
pub fn hide_from_spotlight(dir: &Path) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join(".metadata_never_index"), b"");
}

/// Write executable `open` and `xdg-open` zero-interference shims into `<data_dir>/bin`.
const GH_SHIM: &str = r#"#!/bin/sh
# Philium gh shim: uses the repository's configured GitHub account (PHILIUM_GH_USER)
# without exposing tokens in the shell environment or requiring `gh auth switch`.
SELF_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
REAL_GH=""
OLD_IFS="$IFS"
IFS=:
for d in $PATH; do
  [ -z "$d" ] && continue
  [ "$d" = "$SELF_DIR" ] && continue
  if [ -x "$d/gh" ] && [ ! -d "$d/gh" ]; then
    REAL_GH="$d/gh"
    break
  fi
done
IFS="$OLD_IFS"
if [ -z "$REAL_GH" ]; then
  echo "gh: command not found" >&2
  exit 127
fi
if [ -n "${PHILIUM_GH_USER:-}" ] && [ -n "${PHILIUM_GH_HOST:-}" ] && [ -z "${GH_TOKEN:-}" ] && [ -z "${GITHUB_TOKEN:-}" ] && { [ "${1:-}" != "auth" ] || [ "${2:-}" = "git-credential" ]; }; then
  TOK="$("$REAL_GH" auth token --hostname "$PHILIUM_GH_HOST" --user "$PHILIUM_GH_USER" 2>/dev/null || true)"
  if [ -n "$TOK" ]; then
    GH_TOKEN="$TOK" exec "$REAL_GH" "$@"
  fi
fi
exec "$REAL_GH" "$@"
"#;

pub fn ensure_shims(ctx: &Ctx) -> Result<PathBuf, String> {
    let dir = shim_bin_dir(ctx);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create shim dir: {e}"))?;
    for (name, body) in [("open", OPEN_SHIM), ("xdg-open", OPEN_SHIM), ("gh", GH_SHIM), ("go", GO_SHIM), ("philium-compile-gate", COMPILE_GATE)] {
        let p = dir.join(name);
        let needs_write = std::fs::read_to_string(&p).map(|s| s != body).unwrap_or(true);
        if needs_write {
            std::fs::write(&p, body).map_err(|e| format!("write {name} shim: {e}"))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
        }
    }
    Ok(dir.join("open"))
}

/// Physical memory in MiB, used to size compile slots.
pub(crate) fn host_mem_mb() -> u64 {
    std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
        .map(|b| b / (1024 * 1024))
        .unwrap_or(8192)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn compile_slots_fit_in_memory() {
        // 16 GB laptop with 10 cores: two 3.5 GB compiles, not ten.
        assert_eq!(compile_slots_for(10, 16384), 2);
        assert_eq!(compile_slots_for(16, 131072), 16);
        assert_eq!(compile_slots_for(8, 4096), 1);
        assert_eq!(compile_slots_for(1, 65536), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn go_shim_adds_trimpath_and_queues_builds() {
        let ctx = Ctx::test();
        ensure_shims(&ctx).unwrap();
        let shim = shim_bin_dir(&ctx).join("go");
        assert!(shim.is_file());
        // A fake real `go` that records its args and holds its slot briefly.
        let real = ctx.data_dir.join("fake-go");
        std::fs::create_dir_all(&real).unwrap();
        let log = real.join("log");
        std::fs::write(
            real.join("go"),
            format!("#!/bin/sh\necho \"start $*\" >> '{l}'\nsleep 0.6\necho \"end $*\" >> '{l}'\nexit \"${{FAKE_GO_EXIT:-3}}\"\n", l = log.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(real.join("go"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!("{}:{}:/usr/bin:/bin", shim_bin_dir(&ctx).display(), real.display());
        let slots_key = format!("t{}", std::process::id());
        let run = |args: &[&str], extra: &[(&str, &str)]| {
            let mut c = Command::new(&shim);
            c.args(args).env("PATH", &path).env("PHILIUM_BUILD_SLOTS", "1").env_remove("PHILIUM_GO_SLOT").env_remove("PHILIUM_GO_TRIMPATH").env_remove("PHILIUM_GO_TRIMPATH_TESTS").env_remove("PHILIUM_GO_SHIM").env_remove("GOFLAGS");
            // Own slot dir so the test never shares slots with real agents on this machine.
            c.env("PHILIUM_BUILD_SLOT_DIR", ctx.data_dir.join(&slots_key));
            for (k, v) in extra {
                c.env(k, v);
            }
            c.spawn().unwrap()
        };
        // Exit code passes through; build gets -trimpath; test does not by default.
        assert_eq!(run(&["build", "./..."], &[]).wait().unwrap().code(), Some(3));
        assert_eq!(run(&["-C", "my worktree", "build", "."], &[("PHILIUM_GO_TRIMPATH", "1"), ("FAKE_GO_EXIT", "75")]).wait().unwrap().code(), Some(75));
        assert_eq!(run(&["test", "./x"], &[]).wait().unwrap().code(), Some(3));
        assert_eq!(run(&["test", "./y"], &[("PHILIUM_GO_TRIMPATH_TESTS", "1")]).wait().unwrap().code(), Some(3));
        assert_eq!(run(&["build", "-trimpath", "./z"], &[]).wait().unwrap().code(), Some(3));
        assert_eq!(run(&["build", "./off"], &[("PHILIUM_GO_SHIM", "0")]).wait().unwrap().code(), Some(3));
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("start build ./..."), "{text}");
        assert_eq!(text.matches("start -C my worktree build -trimpath .\n").count(), 1, "{text}");
        assert!(text.contains("start test ./x"), "{text}");
        assert!(text.contains("start test -trimpath ./y"), "{text}");
        assert!(text.contains("start build -trimpath ./z") && !text.contains("-trimpath -trimpath"), "{text}");
        assert!(text.contains("start build ./off"), "{text}");
        // With one slot, two concurrent builds never overlap.
        std::fs::write(&log, "").unwrap();
        let a = run(&["build", "./a"], &[]);
        std::thread::sleep(std::time::Duration::from_millis(150));
        let b = run(&["build", "./b"], &[]);
        for mut ch in [a, b] {
            ch.wait().unwrap();
        }
        let lines: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(|l| l.split(' ').next().unwrap().to_string()).collect();
        assert_eq!(lines, ["start", "end", "start", "end"], "builds overlapped");
        // A nested call (go invoked by a running build) reuses the slot instead of deadlocking.
        std::fs::write(&log, "").unwrap();
        let mut nested = run(&["build", "./n"], &[("PHILIUM_GO_SLOT", "1")]);
        assert_eq!(nested.wait().unwrap().code(), Some(3));
        // With the compile gate: builds and tests get -toolexec instead of a whole-build slot,
        // and tests are trimmed only when the packages under test do not use runtime.Caller.
        std::fs::write(&log, "").unwrap();
        let gate = format!("-toolexec=\"{}\"", shim_bin_dir(&ctx).join("philium-compile-gate").display());
        let repo = ctx.data_dir.join("gate-repo");
        std::fs::create_dir_all(repo.join("caller")).unwrap();
        std::fs::create_dir_all(repo.join("plain")).unwrap();
        let git = |args: &[&str]| assert!(Command::new("git").args(args).current_dir(&repo).output().unwrap().status.success());
        git(&["init", "-q"]);
        std::fs::write(repo.join("plain/a_test.go"), "package a\n").unwrap();
        std::fs::write(repo.join("caller/a_test.go"), "package a\nvar _, f, _, _ = runtime.Caller(0)\n").unwrap();
        git(&["add", "."]);
        let on = [("PHILIUM_COMPILE_SLOTS", "2"), ("PHILIUM_GO_TRIMPATH", "1"), ("PHILIUM_GO_TRIMPATH_TESTS", "auto")];
        let r = repo.to_str().unwrap();
        // One package using runtime.Caller must not stop the rest of the repo sharing the cache.
        assert_eq!(run(&["-C", r, "test", "-mod=vendor", "-run", "^TestX$", "./plain"], &on).wait().unwrap().code(), Some(3));
        assert_eq!(run(&["-C", r, "test", "./caller"], &on).wait().unwrap().code(), Some(3));
        assert_eq!(run(&["-C", r, "test", "./plain", "./caller/"], &on).wait().unwrap().code(), Some(3));
        assert_eq!(run(&["-C", r, "test", "./..."], &on).wait().unwrap().code(), Some(3));
        assert_eq!(run(&["-C", r, "test", "example.com/m/plain"], &on).wait().unwrap().code(), Some(3));
        let a = run(&["build", "./g1"], &on);
        let b = run(&["build", "./g2"], &on);
        for mut ch in [a, b] {
            ch.wait().unwrap();
        }
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains(&format!("start -C {r} test -trimpath {gate} -mod=vendor -run ^TestX$ ./plain\n")), "{text}");
        assert!(text.contains(&format!("start -C {r} test {gate} ./caller\n")), "{text}");
        assert!(text.contains(&format!("start -C {r} test {gate} ./plain ./caller/\n")), "{text}");
        assert!(text.contains(&format!("start -C {r} test {gate} ./...\n")), "{text}");
        assert!(text.contains(&format!("start -C {r} test {gate} example.com/m/plain\n")), "{text}");
        assert!(text.contains(&format!("start build -trimpath {gate} ./g1")), "{text}");
        // No whole-build queue: the two builds overlap.
        let order: Vec<&str> = text.lines().filter(|l| l.contains("./g")).map(|l| l.split(' ').next().unwrap()).collect();
        assert_eq!(order, ["start", "start", "end", "end"], "{text}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn compile_gate_bounds_only_compilers() {
        let ctx = Ctx::test();
        ensure_shims(&ctx).unwrap();
        let gate = shim_bin_dir(&ctx).join("philium-compile-gate");
        let tools = ctx.data_dir.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let log = tools.join("log");
        for name in ["compile", "testbin"] {
            std::fs::write(tools.join(name), format!("#!/bin/sh\necho \"start {name}\" >> '{l}'\nsleep 0.5\necho \"end {name}\" >> '{l}'\nexit 4\n", l = log.display())).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(tools.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run = |tool: &str| {
            Command::new(&gate).arg(tools.join(tool)).arg("-o").arg("x.a")
                .env("PHILIUM_COMPILE_SLOTS", "1").env("PHILIUM_BUILD_SLOT_DIR", ctx.data_dir.join("gate-slots")).spawn().unwrap()
        };
        let mut kids = vec![run("compile"), run("compile")];
        for mut k in kids.drain(..) {
            assert_eq!(k.wait().unwrap().code(), Some(4), "exit code passes through");
        }
        let lines: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
        assert_eq!(lines, ["start compile", "end compile", "start compile", "end compile"], "one slot: compilers never overlap");
        // Anything that is not a compiler or linker runs free.
        std::fs::write(&log, "").unwrap();
        let mut kids = vec![run("testbin"), run("testbin")];
        for mut k in kids.drain(..) {
            k.wait().unwrap();
        }
        let lines: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
        assert_eq!(lines, ["start testbin", "start testbin", "end testbin", "end testbin"]);
    }

    #[cfg(unix)]
    #[test]
    fn gh_shim_uses_selected_account_for_git_credentials() {
        use std::os::unix::fs::PermissionsExt;
        let ctx = Ctx::test();
        ensure_shims(&ctx).unwrap();
        let real = ctx.data_dir.join("fake-gh");
        std::fs::create_dir_all(&real).unwrap();
        // Fake real gh: `auth token --user U` prints a token for U; anything else echoes the token it got.
        std::fs::write(real.join("gh"), "#!/bin/sh\nif [ \"$1 $2\" = 'auth token' ]; then echo \"tok-$6\"; exit 0; fi\necho \"${GH_TOKEN:-none} $*\"\n").unwrap();
        std::fs::set_permissions(real.join("gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}:/usr/bin:/bin", shim_bin_dir(&ctx).display(), real.display());
        let run = |args: &[&str]| {
            let out = Command::new(shim_bin_dir(&ctx).join("gh")).args(args).env("PATH", &path).env("PHILIUM_GH_USER", "work").env("PHILIUM_GH_HOST", "github.com").env_remove("GH_TOKEN").env_remove("GITHUB_TOKEN").output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(run(&["pr", "list"]), "tok-work pr list");
        assert_eq!(run(&["auth", "git-credential", "get"]), "tok-work auth git-credential get");
        // Other auth subcommands keep the person's own gh state.
        assert_eq!(run(&["auth", "status"]), "none auth status");
    }

    #[test]
    fn installs_executable_zero_interference_shims_and_blocks_host_apps() {
        let ctx = Ctx::test();
        ensure_shims(&ctx).unwrap();
        let shim = open_shim_path(&ctx);
        assert!(shim.is_file());
        assert!(shim_bin_dir(&ctx).join("xdg-open").is_file());

        // URL call exits 0 with guidance, without launching Firefox.
        let url_out = Command::new(&shim)
            .env("PHILIUM_AGENT", "otter")
            .arg("https://example.com")
            .output()
            .unwrap();
        assert!(url_out.status.success());
        assert!(String::from_utf8_lossy(&url_out.stderr).contains("browser_open"));

        // Host GUI app launch is blocked with exit 1.
        let app_out = Command::new(&shim)
            .env("PHILIUM_AGENT", "otter")
            .args(["-a", "KiCad"])
            .output()
            .unwrap();
        assert!(!app_out.status.success());
        assert!(String::from_utf8_lossy(&app_out.stderr).contains("headlessly"));
    }
}


/// PATH as the person's login shell sets it. Bounded: a slow or chatty profile is ignored.
fn login_path(home: &Path) -> Option<std::ffi::OsString> {
    use std::io::Read;
    let shell = env::var_os("SHELL").map(PathBuf::from).filter(|s| s.is_absolute() && s.is_file()).or_else(|| Some(PathBuf::from("/bin/zsh")).filter(|s| s.is_file()))?;
    let mut child = std::process::Command::new(shell)
        .args(["-l", "-c", "printf '\\n__PHILIUM_PATH__%s\\n' \"$PATH\""])
        .env("HOME", home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.take(65536).read_to_string(&mut out).ok()?;
    let path = out.lines().rev().find_map(|l| l.strip_prefix("__PHILIUM_PATH__"))?.trim();
    (!path.is_empty() && path.len() < 16384 && path.contains('/')).then(|| path.into())
}

/// A window opened from the Dock gets the system's bare PATH, so agents, checks and
/// the checks (cargo, npm) would not find the toolchains a terminal has. Ask the
/// person's login shell for theirs, once, before threads start.
pub fn adopt_login_path(home: &Path) {
    let mut entries: Vec<PathBuf> = login_path(home).map(|p| env::split_paths(&p).collect()).unwrap_or_default();
    for p in env::var_os("PATH").map(|p| env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default() {
        if !entries.contains(&p) {
            entries.push(p);
        }
    }
    entries.retain(|p| p.is_absolute());
    if let Ok(joined) = env::join_paths(entries) {
        if !joined.is_empty() {
            env::set_var("PATH", joined);
        }
    }
}
