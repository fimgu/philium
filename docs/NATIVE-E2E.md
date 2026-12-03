# Native desktop end-to-end testing

Philium agents can test a desktop app the way a person uses it: on a real macOS or
Windows machine with a logged-in desktop, a real window, real clicks and real keys.
A container, a mock or a bare database connection is never reported as native acceptance.

There are three parts:

- **Runner**: `scripts/native-runner/runner.mjs`, a dependency-free Node program that an
  operator starts once on each dedicated test machine, inside its interactive GUI session.
- **Philium** (`src-tauri/src/native.rs`): the runner registry, exclusive leases, test
  fixtures, evidence, reaper cleanup and the agent tools.
- **Fixtures**: a reusable interface (`create`, `describe`, `destroy`) plus the Adaptive
  recipe that builds disposable database endpoints in an approved test workspace.

## macOS test VMs (no setup)

On an Apple silicon Mac with [tart](https://tart.run) installed, macOS needs no runner setup.
When an agent asks for a macOS lease and no registered Mac is free, Philium
(`src-tauri/src/native_vm.rs`):

1. Finds the newest macOS release this Mac can run as a guest, using Cirrus Labs' image
   templates and the registry digest. It checks again daily and works offline from the last answer.
2. The first time, and after each new base image, it builds a local golden image in the
   background. It clones the base, then runs `native_vm_setup.sh` inside it, which installs Node,
   grants the test permissions (Accessibility, Screen Recording, Automation) and turns off sleep
   and autocorrect. Meanwhile the agent gets a "Blocked for now, try again in a few minutes" answer.
3. Clones the golden image into a VM for that one agent. It boots the VM without a window,
   installs this build's runner with a fresh token, and registers it. Other agents never see it.
4. Deletes the whole VM when the lease ends (release, timeout, agent stop, or reaper after a crash).
   VMs left over from a crash are deleted on the next start.

VM size comes from this Mac (a third of the CPUs, a quarter of the memory). The number running at
once is capped by memory and by Apple's limit of two macOS guests. Settings: `native.vm.enabled`,
`native.vm.max`, `native.vm.macos_image` (your own image instead of the discovered one).
Settings → Native testing shows the image, the slots in use and a "Prepare image now" button.

## Windows test VMs (no setup)

On an Apple silicon Mac with `qemu` installed (`brew install qemu`), plus `colima` and `docker`
for the one-time install media (`brew install colima docker`), Windows needs no runner setup
either. Windows runs under QEMU with Apple's hypervisor, directly on this Mac. When an agent asks
for a Windows lease and no registered Windows machine is free, Philium
(`src-tauri/src/native_win.rs`):

1. Finds the current [dockur](https://github.com/dockur/windows) image (`windows-arm` on Apple
   silicon) by its Docker Hub digest. It checks daily and works offline from the last answer.
2. The first time, and after each new image or setup script, it builds the install media with
   that image in its own small colima profile, `philium-win` (private `DOCKER_CONFIG`, no folders
   shared in, stopped right after). The image downloads Windows from Microsoft and adds the ARM
   drivers and an unattended answer file. The download is kept in the docker volume `phl-wmedia`.
3. It installs Windows from that media under QEMU in the background (about an hour). At first
   logon `native_win_setup.ps1` installs the current Node LTS and Git, a logon task that starts
   the runner in the user's desktop session, and turns off sleep, lock screen, updates and
   notifications. It reports to Philium over QEMU's network and shuts down; the disk and firmware
   state become the golden image. Agents get "Blocked for now, try again" meanwhile.
4. Clones the golden for one agent (APFS copies, instant and space-free), attaches a small disc
   with this build's runner and the hash of a fresh token, forwards the runner port to a random
   `127.0.0.1` port and registers it once the desktop session is up. Other agents never see it.
5. Stops QEMU and deletes the disk when the lease ends, like the macOS VMs.

Network: QEMU user networking. The guest has internet access and, like the macOS VMs, can reach
services listening on this Mac's loopback through `10.0.2.2`. Nothing else on your network can
reach the guest; only the runner port is forwarded, to `127.0.0.1`.

macOS and Windows VMs share one memory budget, `native.vm.memory_mb` (default half of this Mac's
memory); a lease that does not fit gets a "Busy" answer naming what is running. Settings:
`native.vm.windows` (off switch), `native.vm.windows_max`, `native.vm.windows_image` (your own
image reference), `native.vm.windows_dir` (where the disks live, default `~/Philium/.native-win`;
the golden is tens of GB and must be on an APFS volume for instant clones). If an install fails,
the last screen is saved there as `last-failed-install.png`.

## Registered machines

Registered runners still work, and are used first when free. Use them for a real Windows PC or
an x64 build.

## One-time operator setup

An agent cannot do these steps: each one hands over a machine or a credential.

1. **Each runner** (a dedicated macOS ARM64 machine and a dedicated Windows machine, each
   logged in as a dedicated test user with the desktop unlocked and the screen kept awake):
   - Install Node and git.
   - Copy `scripts/native-runner/runner.mjs` and run `node runner.mjs init --reset-path=DIR ...`,
     one flag per folder where the app under test keeps settings or sign-in (for Adaptive
     Desktop: its settings folder and `~/.adaptive`; see the runner README). It writes
     `runner.json` next to itself and prints a token once. Only the token's SHA-256 is stored.
   - macOS: give the program that runs `node` Accessibility and Screen Recording permission
     (System Settings, Privacy & Security). Windows: start it from a logon task in the
     user's session, never as a service, because services cannot see the desktop.
   - Optional: add approved, version-pinned installers to `runner.json` under `installers`.
   - Start `node runner.mjs serve`. It listens on `127.0.0.1:7381` by default. Reach it
     from Philium through an SSH tunnel or a private network, never the open internet.
2. **Add each runner in Philium** (Settings, Native testing, or `native.runner_register {name,
   base_url, token, allowed_repos}`). The token goes to Philium's secret vault and is never shown again.
3. **Add the test workspace** (same page, or `native.workspace_register {name, url, service_token,
   desktop_contexts, test_user_email, backends, allowed_repos}`), then approve it.
   - `service_token`: an Adaptive service token created by a workspace admin of a
     *test-only* workspace.
   - `desktop_contexts`: the content of `~/.adaptive/token` for the test user.
   - `backends.postgres` and `backends.mysql`: `{host, port, admin_user, admin_password,
     database, ssl_mode}` for test database servers that the workspace can reach. Philium
     creates and drops its own databases on them, never anything else.

Only a person can register or approve, in Settings or through RPC. Agents have no tool for it.
`native_status` shows exactly which of these steps are still missing.

## Leases

- **Exclusive:** a lease gives one agent sole use of one runner. A second acquire gets
  `busy`, not a shared session.
- **Isolated:** each lease gets its own work, profile and artifact folders. The runner moves
  its configured `reset_paths` aside when the lease starts
  and puts them back when it ends, so every lease starts from clean app state.
- **Timed out:** each lease has a timeout (default 60 minutes, at most 4 hours). Two
  watchdogs end expired leases, one in Philium and one in the runner, so a lease ends even
  if Philium stops.
- **Released:** release kills every process the lease started, including launched apps and
  their children, restores the moved paths and deletes the lease folder. It happens on
  `native_lease release`, on timeout, and when the owning agent stops, fails or is
  removed. Philium registers each lease with the reaper.
- **Ready:** readiness is proven, not assumed. `ready` opens a native probe window with a
  text field, types a random code into it through the OS input system, and reads the code
  back. A live shell is not enough.

## Runner protocol (HTTP, JSON)

Every request carries `Authorization: Bearer <token>`. Every call except `info` and `lease`
must name the current lease (`lease_id` in the body, or the `X-Lease` header on uploads).
Otherwise the runner answers 409.

| Method | Body | Answer |
|---|---|---|
| `GET /v1/info` | | `{runner_version, os, arch, hostname, gui:{session,detail}, lease:{id,expires_at}\|null, tools:{node,git,npm}, installers:[names]}` |
| `POST /v1/lease` | `{lease_id, timeout_s}` | `{lease_id, root, work, profile, expires_at}`, or 409 if busy |
| `POST /v1/ready` | `{lease_id}` | `{ok, window_opened, input_received, detail, png_b64?}` |
| `POST /v1/upload` | raw bytes, headers `X-Lease`, `X-Name`, `X-Sha256` | `{path, sha256, bytes}`, or 400 on a digest mismatch |
| `POST /v1/exec` | `{lease_id, argv[], cwd?, env?, timeout_s?, background?, installer?}` | `{exit_code, stdout, stderr, timed_out, duration_ms}`, or `{proc_id, pid}` |
| `POST /v1/proc` | `{lease_id, proc_id, action: status\|output\|kill}` | `{running, exit_code, stdout, stderr}` |
| `POST /v1/file` | `{lease_id, path, content_b64, mode?}` | `{path, bytes}`; the content is never echoed |
| `POST /v1/hash` | `{lease_id, path}` | `{path, sha256, bytes}` |
| `POST /v1/gui` | `{lease_id, action, ...}` | Depends on the action (see below) |
| `POST /v1/release` | `{lease_id}` | `{ok, killed[], restored[], removed, errors[]}` |

- `cwd` and `path` are relative to the lease's work folder. A path starting with `~/` may
  only point inside a configured `reset_paths` entry, because only those are restored.
- Lease processes never inherit signing or publishing credentials. The runner removes
  `CSC_*`, `WIN_CSC_*`, `APPLE_*`, `ESIGNER_*`, `GH_TOKEN`, `GITHUB_TOKEN` and `NODE_AUTH_TOKEN`
  from their environment and sets `CSC_IDENTITY_AUTO_DISCOVERY=false`.

The GUI actions are:

| Action | Fields | Result |
|---|---|---|
| `windows` | `{pid?, title?}` | Windows across all apps, including child clients: `{id, pid, app, title, x, y, w, h, focused}` |
| `tree` | `{window, depth?, max_nodes?}` | Accessibility tree of `{path, role, name, value, enabled, x, y, w, h, children}` |
| `click` | `{window, path?, x?, y?, count?}` | `path` presses the element; `x` and `y` are screen points |
| `type` | `{window?, text}` | Types into the focused element |
| `key` | `{window?, combo}` | A shortcut such as `cmd+q`, `ctrl+shift+t` or `enter` |
| `focus` | `{window}` | Brings the window to the front |
| `screenshot` | `{window?}` | `{png_b64, w, h}` |
| `launch` | `{path, args?, env?}` | `{proc_id, pid}`; the app is tracked by the lease |
| `quit` | `{proc_id}` | Ends the app gracefully, then kills it |

A window `id` is `<pid>:<index>`. An element `path` is a list of child indexes, such as
`0/3/1`, from the latest `tree` of that window.

The backends:

- **macOS**: `osascript -l JavaScript` with System Events, and `screencapture`.
- **Windows**: PowerShell with `UIAutomationClient`, `SendKeys` and `CopyFromScreen`.

## Agent tools

- **`native_status`:** lists runners, the test workspace, and exactly what is missing.
- **`native_lease`:** `acquire {os, timeout_min}`, `ready`, `info`, `release`.
- **`native_exec`:** runs a command on the lease. Commands that sign or publish are refused.
- **`native_checkout`:** sends the exact commit of the agent's checkout to the lease as a git
  bundle. GitHub is never contacted and no credential leaves Philium.
- **`native_gui`:** the GUI actions above. Screenshots are saved to the run's evidence.
- **`native_fixture`:** `create`, `describe` or `destroy` a fixture in the approved test
  workspace. Credentials go from Philium's vault straight to the runner or the Adaptive
  API and never appear in tool output.
- **`native_case`:** records one acceptance case with its status, assertions and evidence,
  and links it to the run's runner, lease, fixture and artifact provenance.

## Adaptive fixture recipe

`create` does the following, all under one run prefix `phx<random>`:

1. On each registered backend it creates a database `phx<id>_<engine>`, two roles, and a
   table `philium_marker` holding a distinct marker value per engine and mode. It uses the
   local `psql` or `mysql` client, or the official client image through Docker when neither
   is installed. Passwords travel in environment variables, never in arguments.
2. Through the Adaptive Terraform API (`/api/v1/terraform`) it creates:
   - one resource per engine;
   - one authorization per engine, allowing `SELECT` on the marker table and denying
     `DELETE` and `DROP`;
   - two endpoints per engine: `proxy` (tag `use_adaptive_proxy=true`) and `legacy`.

   Those are four endpoints in total, each listing only the test user.
3. It writes the desktop's context file to the lease, so the desktop signs in as the test
   user, and returns only names, markers and the expected allowed and denied operations.

Every object is registered with the reaper as it is created. `destroy` deletes exactly the
recorded IDs, in reverse order, and drops the databases and roles. If a step fails partway,
it destroys what was already created and returns the error with the cleanup result.

## Evidence and review

- **Runs:** each run records the head SHA, the uploaded bundle digest, the artifact digest,
  the runner OS and architecture, the runner and client versions, the lease and fixture
  IDs, and the cleanup result.
- **Steps:** each step records the command or GUI action, its redacted output and its
  screenshot, under `<data>/native/<run>/`.
- **Redaction:** every fixture secret and runner token is replaced by `[redacted]` before
  anything is stored or returned.
- **Review:** in a PR review, `native_case` adds the case as a `native` checklist item.
  It only counts as passed when its run had a proven-ready lease on the reviewed head SHA.
  A blocked case states exactly what was missing. GitHub stays read-only for the run.
