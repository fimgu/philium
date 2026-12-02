# Philium native runner

A single-file HTTP agent for native desktop end-to-end tests. The protocol is in
`docs/NATIVE-E2E.md`. Node 20 or newer, no dependencies.

## Install

1. Use a dedicated test user that stays logged in, with the desktop unlocked and the screen kept awake.
2. Install Node (20+) and git, then copy `runner.mjs` to a folder the user owns.

## Init

```sh
node runner.mjs init --reset-path=DIR [--reset-path=DIR ...]
```

Each `--reset-path` is a folder where the app under test keeps its settings or sign-in. The
runner moves these aside when a lease starts and puts them back when it ends, so every test
starts clean and nothing leaks between agents. The runner itself knows no app; pick the folders
for what you test. For Adaptive Desktop that is its settings folder and `~/.adaptive`, e.g.
macOS `--reset-path="~/Library/Application Support/AdaptiveDesktop" --reset-path=~/.adaptive`,
Windows `--reset-path=%APPDATA%/AdaptiveDesktop --reset-path=~/.adaptive`.

This writes `runner.json` next to the script and prints a token once. Only its SHA-256 is
stored. Add the runner in Philium under Settings, Native testing. Running `init` again rotates
the token and keeps the other settings. Optional: add pinned installers:

```json
"installers": { "adaptive": { "url": "https://.../Adaptive.dmg", "sha256": "<hex>", "argv": ["open", "{file}"] } }
```

## Serve

```sh
node runner.mjs serve
```

It listens on `127.0.0.1:7381`. Reach it through an SSH tunnel or a private network, never
the open internet. `node runner.mjs selftest` checks auth, leases, confinement, signing
refusal, env scrubbing, uploads, timeouts and cleanup. It never touches the GUI.

## Permissions

- **macOS:** in System Settings > Privacy & Security, give **Accessibility** and **Screen
  Recording** to the program that runs `node` (Terminal, or the `node` binary itself for a
  LaunchAgent). Allow **Automation > System Events** when prompted. `POST /v1/ready` names
  any missing permission and the binary path.
- **Windows:** run it in the user's interactive session, never as a service (session 0 cannot
  see the desktop). Use a logon task:

```bat
schtasks /Create /TN "PhiliumRunner" /SC ONLOGON /RL HIGHEST /IT ^
  /TR "\"C:\Program Files\nodejs\node.exe\" C:\philium-runner\runner.mjs serve"
```
