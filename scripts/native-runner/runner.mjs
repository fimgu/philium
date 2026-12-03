#!/usr/bin/env node
// Philium native desktop runner. See docs/NATIVE-E2E.md ("Runner protocol", "Leases").
// Node >= 20, built-ins only. Subcommands: init | serve | selftest
import http from 'node:http';
import crypto from 'node:crypto';
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const RUNNER_VERSION = '1.0.0';
const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_CONFIG = path.join(SCRIPT_DIR, 'runner.json');
const IS_WIN = process.platform === 'win32';
const IS_MAC = process.platform === 'darwin';
const OUT_CAP = 256 * 1024;
const UPLOAD_MAX = 2 * 1024 * 1024 * 1024;
const JSON_MAX = 64 * 1024 * 1024;
const EXEC_DEFAULT_S = 600;
const EXEC_MAX_S = 3600;
const LEASE_DEFAULT_S = 3600;
const LEASE_ID_RE = /^[A-Za-z0-9_.-]{1,64}$/;

class HttpError extends Error {
  constructor(status, message, extra) { super(message); this.status = status; this.extra = extra; }
}
const bad = (m) => new HttpError(400, m);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sha256hex = (b) => crypto.createHash('sha256').update(b).digest('hex');

// ---------------------------------------------------------------- config

function expandPath(p) {
  let s = String(p);
  s = s.replace(/%([A-Za-z_][A-Za-z0-9_]*)%/g, (m, n) => process.env[n] ?? m);
  if (s === '~' || s.startsWith('~/') || s.startsWith('~\\')) s = path.join(os.homedir(), s.slice(1));
  return path.resolve(s);
}

// Folders reset on every lease come only from runner.json (`init --reset-path=...`). The runner knows
// nothing about any particular app; the person decides what each test machine isolates.
function cmdInit(configPath = DEFAULT_CONFIG, flags = {}) {
  const token = crypto.randomBytes(32).toString('hex');
  let prev = {};
  try { prev = JSON.parse(fs.readFileSync(configPath, 'utf8')); } catch {}
  const cfg = {
    listen: flags.listen || prev.listen || '127.0.0.1:7381',
    token_sha256: sha256hex(token),
    reset_paths: flags.resetPaths.length ? flags.resetPaths : prev.reset_paths || [],
    installers: prev.installers || {},
    max_timeout_s: prev.max_timeout_s || 14400,
  };
  fs.writeFileSync(configPath, JSON.stringify(cfg, null, 2) + '\n', { mode: 0o600 });
  const note = cfg.reset_paths.length ? `Reset on every lease: ${cfg.reset_paths.join(', ')}` : 'No reset paths yet: add the app\'s settings and sign-in folders with --reset-path=... (see README)';
  process.stdout.write(`Wrote ${configPath}\n${note}\nRunner token (shown once, store it in Philium now):\n${token}\n`);
}

function loadConfig(configPath = DEFAULT_CONFIG) {
  const cfg = JSON.parse(fs.readFileSync(configPath, 'utf8'));
  if (!/^[0-9a-f]{64}$/.test(cfg.token_sha256 || '')) throw new Error('runner.json: token_sha256 missing, run init');
  cfg.listen ||= '127.0.0.1:7381';
  cfg.reset_paths ||= [];
  cfg.installers ||= {};
  cfg.max_timeout_s = Math.max(1, Number(cfg.max_timeout_s) || 14400);
  return cfg;
}

// ---------------------------------------------------------------- fs helpers

function realpathOrNearest(p) {
  // realpath of p, or of its nearest existing ancestor joined with the remainder
  let cur = path.resolve(p);
  const rest = [];
  for (;;) {
    try { return path.join(fs.realpathSync.native(cur), ...rest.reverse()); } catch {}
    const parent = path.dirname(cur);
    if (parent === cur) return path.resolve(p);
    rest.push(path.basename(cur));
    cur = parent;
  }
}

function isInside(child, parent) {
  const rel = path.relative(parent, child);
  return rel === '' || (!rel.startsWith('..') && !path.isAbsolute(rel));
}

function confine(base, target) {
  const abs = path.resolve(base, target);
  if (!isInside(abs, base)) throw bad(`path escapes ${base}`);
  const realBase = fs.realpathSync.native(base);
  if (!isInside(realpathOrNearest(abs), realBase)) throw bad('path escapes via symlink');
  return abs;
}

function moveSync(from, to) {
  fs.mkdirSync(path.dirname(to), { recursive: true });
  try { fs.renameSync(from, to); }
  catch (e) {
    if (e.code !== 'EXDEV') throw e;
    fs.cpSync(from, to, { recursive: true, preserveTimestamps: true, verbatimSymlinks: true });
    fs.rmSync(from, { recursive: true, force: true });
  }
}

const exists = (p) => { try { fs.lstatSync(p); return true; } catch { return false; } };

// ---------------------------------------------------------------- process helpers

class Capped {
  constructor(cap = OUT_CAP) { this.cap = cap; this.head = []; this.headLen = 0; this.tail = []; this.tailLen = 0; this.total = 0; }
  push(buf) {
    this.total += buf.length;
    const half = this.cap / 2;
    if (this.headLen < half) {
      const take = buf.subarray(0, half - this.headLen);
      this.head.push(take); this.headLen += take.length; buf = buf.subarray(take.length);
    }
    if (!buf.length) return;
    this.tail.push(buf); this.tailLen += buf.length;
    while (this.tailLen - this.tail[0].length >= half) { this.tailLen -= this.tail[0].length; this.tail.shift(); }
  }
  toString() {
    const h = Buffer.concat(this.head).toString('utf8');
    let t = Buffer.concat(this.tail);
    if (t.length > this.cap / 2) t = t.subarray(t.length - this.cap / 2);
    const dropped = this.total - this.headLen - t.length;
    return dropped > 0 ? `${h}\n...[${dropped} bytes truncated]...\n${t.toString('utf8')}` : h + t.toString('utf8');
  }
}

function alive(pid) { try { process.kill(pid, 0); return true; } catch (e) { return e.code === 'EPERM'; } }

async function killTree(pid) {
  if (!pid) return false;
  if (IS_WIN) {
    const r = spawnSync('taskkill', ['/T', '/F', '/PID', String(pid)], { windowsHide: true });
    return r.status === 0;
  }
  let any = false;
  // tracked processes are spawned detached, so pid is also the process group id
  try { process.kill(-pid, 'SIGTERM'); any = true; } catch {}
  spawnSync('pkill', ['-TERM', '-g', String(pid)]);
  try { process.kill(pid, 'SIGTERM'); any = true; } catch {}
  for (let i = 0; i < 15 && (alive(pid) || groupAlive(pid)); i++) await sleep(100);
  try { process.kill(-pid, 'SIGKILL'); } catch {}
  try { process.kill(pid, 'SIGKILL'); } catch {}
  return any;
}

function groupAlive(pgid) { try { process.kill(-pgid, 0); return true; } catch { return false; } }

function pidsWithExeUnder(roots) {
  const out = [];
  if (IS_WIN) {
    const r = runPs(`Get-CimInstance Win32_Process | ForEach-Object { "$($_.ProcessId)\`t$($_.ExecutablePath)" }`, {}, 30000);
    for (const line of String(r.stdout || '').split(/\r?\n/)) {
      const [pid, exe] = line.split('\t');
      if (exe && roots.some((root) => exe.toLowerCase().startsWith(root.toLowerCase() + path.sep))) out.push(Number(pid));
    }
    return out;
  }
  const r = spawnSync('ps', ['-axo', 'pid=,comm='], { encoding: 'utf8' });
  for (const line of String(r.stdout || '').split('\n')) {
    const m = line.match(/^\s*(\d+)\s+(.*)$/);
    if (m && roots.some((root) => m[2].startsWith(root + '/'))) out.push(Number(m[1]));
  }
  return out.filter((p) => p !== process.pid);
}

function scrubbedEnv(extra) {
  const env = {};
  for (const [k, v] of Object.entries(process.env)) {
    if (/^(CSC_|WIN_CSC_|APPLE_|ESIGNER_)/i.test(k)) continue;
    if (/^(GH_TOKEN|GITHUB_TOKEN|NODE_AUTH_TOKEN)$/i.test(k)) continue;
    env[k] = v;
  }
  if (extra && typeof extra === 'object') {
    for (const [k, v] of Object.entries(extra)) {
      if (/^(CSC_|WIN_CSC_|APPLE_|ESIGNER_)/i.test(k) || /^(GH_TOKEN|GITHUB_TOKEN|NODE_AUTH_TOKEN)$/i.test(k)) continue;
      if (v === null) delete env[k]; else env[k] = String(v);
    }
  }
  env.CSC_IDENTITY_AUTO_DISCOVERY = 'false';
  return env;
}

const SIGNING_TOOLS = new Set(['codesign', 'notarytool', 'signtool', 'osslsigncode']);
function refuseSigning(argv) {
  const base = (a) => path.basename(String(a)).replace(/\.(exe|cmd|bat|ps1)$/i, '').toLowerCase();
  for (let i = 0; i < argv.length; i++) {
    const a = String(argv[i]);
    const m = a.match(/^--publish(?:=(.*))?$/);
    if (m) {
      const val = m[1] !== undefined ? m[1] : argv[i + 1];
      if (String(val ?? '').toLowerCase() !== 'never') throw new HttpError(403, `refused: publishing (${a})`);
    }
    if (SIGNING_TOOLS.has(base(a))) throw new HttpError(403, `refused: signing tool ${base(a)}`);
    if (a.toLowerCase() === 'publish' && i > 0) {
      const prev = argv.slice(0, i).map(base);
      if (prev.includes('electron-builder') || prev.includes('npm') || prev.includes('pnpm') || prev.includes('yarn'))
        throw new HttpError(403, 'refused: publish command');
    }
    if (/\b(npm|electron-builder)\s+publish\b/i.test(a) || /\b(codesign|notarytool|signtool|osslsigncode)\b/i.test(a) && /\s/.test(a))
      throw new HttpError(403, 'refused: signing/publishing in argument');
  }
}

function winQuote(a) {
  if (/[&|<>^%!"\r\n]/.test(a)) throw bad('argument contains cmd.exe metacharacters');
  return /[\s]/.test(a) ? `"${a}"` : a;
}

function spawnTracked(argv, { cwd, env, detached = true }) {
  let cmd = argv[0], args = argv.slice(1), opts = { cwd, env, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true };
  if (IS_WIN) {
    // .cmd/.bat cannot be spawned without cmd.exe; quote strictly and refuse metacharacters
    if (/\.(cmd|bat)$/i.test(cmd) || ['npm', 'npx', 'pnpm', 'yarn'].includes(cmd.toLowerCase())) {
      const line = [cmd, ...args].map(winQuote).join(' ');
      cmd = process.env.ComSpec || 'cmd.exe'; args = ['/d', '/s', '/c', `"${line}"`]; opts.windowsVerbatimArguments = true;
    }
  } else {
    opts.detached = detached;
  }
  return spawn(cmd, args, opts);
}

// ---------------------------------------------------------------- powershell / jxa

// `-Command -` feeds stdin line by line, so multi-line blocks silently produce nothing
// and exit 0. Read the whole script first and run it as one script block instead.
const PS_BOOT = '[Console]::InputEncoding=[Text.Encoding]::UTF8; [Console]::OutputEncoding=[Text.Encoding]::UTF8; '
  + '& ([ScriptBlock]::Create([Console]::In.ReadToEnd()))';

function runPs(script, params, timeoutMs = 60000) {
  const r = spawnSync('powershell', ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-Command', PS_BOOT], {
    input: script, env: { ...process.env, PHX_ARGS: JSON.stringify(params || {}) }, encoding: 'utf8', timeout: timeoutMs, windowsHide: true, maxBuffer: 256 * 1024 * 1024,
  });
  return r;
}

function runJxa(script, params, timeoutMs = 60000) {
  return spawnSync('osascript', ['-l', 'JavaScript', '-'], {
    input: script, env: { ...process.env, PHX_ARGS: JSON.stringify(params || {}) }, encoding: 'utf8', timeout: timeoutMs, maxBuffer: 64 * 1024 * 1024,
  });
}

function permissionHint(stderr) {
  const s = String(stderr || '');
  if (/-1719|-25211|assistive access|not allowed assistive|accessibility/i.test(s))
    return `macOS Accessibility permission is missing for ${process.execPath} (and the app that launched it). Grant it in System Settings > Privacy & Security > Accessibility.`;
  if (/-1743|not authorized to send apple events|Not authorised/i.test(s))
    return `macOS Automation permission (control "System Events") is missing for ${process.execPath}. Grant it in System Settings > Privacy & Security > Automation.`;
  return null;
}

function jxa(script, params, timeoutMs) {
  const r = runJxa(script, params, timeoutMs);
  if (r.error) throw new HttpError(500, `osascript failed: ${r.error.message}`);
  if (r.status !== 0) {
    const hint = permissionHint(r.stderr);
    throw new HttpError(hint ? 424 : 500, hint || `osascript: ${String(r.stderr).trim().slice(0, 2000)}`);
  }
  const out = String(r.stdout).trim();
  try { return JSON.parse(out); } catch { return out; }
}

function ps(script, params, timeoutMs) {
  const r = runPs(PS_PRELUDE + script, params, timeoutMs);
  if (r.error) throw new HttpError(500, `powershell failed: ${r.error.message}`);
  if (r.status !== 0) throw new HttpError(500, `powershell: ${String(r.stderr).trim().slice(0, 2000)}`);
  const out = String(r.stdout).trim();
  try { return JSON.parse(out); } catch { return out; }
}

// ---- macOS JXA scripts (user data only arrives via PHX_ARGS JSON) ----

const JXA_PRE = `
ObjC.import('Foundation');
var A = JSON.parse(ObjC.unwrap($.NSProcessInfo.processInfo.environment.objectForKey('PHX_ARGS')) || '{}');
var se = Application('System Events');
function winRef(id) {
  var p = String(id).split(':'); var pid = parseInt(p[0], 10), idx = parseInt(p[1] || '0', 10);
  var procs = se.processes.whose({ unixId: pid })();
  if (!procs.length) throw new Error('no process ' + pid);
  var ws = procs[0].windows();
  if (idx >= ws.length) throw new Error('no window ' + id);
  return { proc: procs[0], win: ws[idx], pid: pid, idx: idx };
}
function elAt(win, path) {
  var el = win; var parts = String(path || '').split('/').filter(function (s) { return s !== ''; });
  for (var i = 0; i < parts.length; i++) { var kids = el.uiElements(); var n = parseInt(parts[i], 10); if (n >= kids.length) throw new Error('no element at ' + path); el = kids[n]; }
  return el;
}
function focusWin(id) { var r = winRef(id); r.proc.frontmost = true; try { r.win.actions.byName('AXRaise').perform(); } catch (e) {} delay(0.15); return r; }
function mouseClick(x, y, count) {
  ObjC.import('CoreGraphics');
  var pt = $.CGPointMake(x, y); count = count || 1;
  var mv = $.CGEventCreateMouseEvent(null, $.kCGEventMouseMoved, pt, $.kCGMouseButtonLeft); $.CGEventPost($.kCGHIDEventTap, mv);
  for (var i = 1; i <= count; i++) {
    var d = $.CGEventCreateMouseEvent(null, $.kCGEventLeftMouseDown, pt, $.kCGMouseButtonLeft);
    var u = $.CGEventCreateMouseEvent(null, $.kCGEventLeftMouseUp, pt, $.kCGMouseButtonLeft);
    $.CGEventSetIntegerValueField(d, $.kCGMouseEventClickState, i); $.CGEventSetIntegerValueField(u, $.kCGMouseEventClickState, i);
    $.CGEventPost($.kCGHIDEventTap, d); $.CGEventPost($.kCGHIDEventTap, u); delay(0.05);
  }
}
`;

const JXA = {
  windows: `(function () {
  var out = []; var procs = A.pid ? se.processes.whose({ unixId: A.pid })() : se.processes.whose({ backgroundOnly: false })();
  procs.forEach(function (p) {
    var pid, name, front, ws;
    try { pid = p.unixId(); name = p.name(); front = p.frontmost(); ws = p.windows(); } catch (e) { return; }
    ws.forEach(function (w, i) {
      var t = ''; try { t = w.name() || ''; } catch (e) {}
      if (A.title && t.indexOf(A.title) < 0) return;
      var pos = [0, 0], sz = [0, 0]; try { pos = w.position(); sz = w.size(); } catch (e) {}
      var main = false; try { main = w.attributes.byName('AXMain').value(); } catch (e) {}
      out.push({ id: pid + ':' + i, pid: pid, app: name, title: t, x: pos[0], y: pos[1], w: sz[0], h: sz[1], focused: !!(front && main) });
    });
  });
  return JSON.stringify(out); })()`,
  tree: `(function () {
  var r = winRef(A.window); var depth = A.depth || 6, max = A.max_nodes || 400, count = 0;
  function node(el, path, d) {
    if (count >= max) return null; count++;
    var n = { path: path.join('/'), role: '', name: '', value: null, enabled: null, x: 0, y: 0, w: 0, h: 0, children: [] };
    try { n.role = el.role(); } catch (e) {}
    try { n.name = el.title() || el.description() || ''; } catch (e) {}
    try { var v = el.value(); if (v !== null && v !== undefined) { v = String(v); n.value = v.length > 200 ? v.slice(0, 200) : v; } } catch (e) {}
    try { n.enabled = el.enabled(); } catch (e) {}
    try { var p = el.position(), s = el.size(); n.x = p[0]; n.y = p[1]; n.w = s[0]; n.h = s[1]; } catch (e) {}
    if (d < depth) { var kids = []; try { kids = el.uiElements(); } catch (e) {}
      for (var i = 0; i < kids.length && count < max; i++) { var c = node(kids[i], path.concat([i]), d + 1); if (c) n.children.push(c); } }
    return n;
  }
  return JSON.stringify(node(r.win, [], 0)); })()`,
  click: `(function () {
  if (A.path !== undefined && A.path !== null) {
    var r = focusWin(A.window); var el = elAt(r.win, A.path);
    try { for (var i = 0; i < (A.count || 1); i++) el.actions.byName('AXPress').perform(); return JSON.stringify({ ok: true, method: 'AXPress' }); }
    catch (e) { var p = el.position(), s = el.size(); var cx = p[0] + s[0] / 2, cy = p[1] + s[1] / 2;
      try { se.click({ at: [cx, cy] }); return JSON.stringify({ ok: true, method: 'click at', x: cx, y: cy }); }
      catch (e2) { mouseClick(cx, cy, A.count); return JSON.stringify({ ok: true, method: 'cgevent', x: cx, y: cy }); } }
  }
  if (A.window) focusWin(A.window);
  mouseClick(A.x, A.y, A.count); return JSON.stringify({ ok: true, method: 'cgevent', x: A.x, y: A.y }); })()`,
  type: `(function () {
  if (A.window) focusWin(A.window);
  var t = String(A.text || '');
  for (var i = 0; i < t.length; i += 40) { se.keystroke(t.slice(i, i + 40)); delay(0.03); }
  return JSON.stringify({ ok: true, chars: t.length }); })()`,
  key: `(function () {
  if (A.window) focusWin(A.window);
  var named = { enter: 36, 'return': 36, tab: 48, escape: 53, esc: 53, 'delete': 51, backspace: 51, forwarddelete: 117, space: 49,
    up: 126, down: 125, left: 123, right: 124, home: 115, end: 119, pageup: 116, pagedown: 121,
    f1: 122, f2: 120, f3: 99, f4: 118, f5: 96, f6: 97, f7: 98, f8: 100, f9: 101, f10: 109, f11: 103, f12: 111 };
  var mods = { cmd: 'command down', command: 'command down', meta: 'command down', ctrl: 'control down', control: 'control down',
    alt: 'option down', option: 'option down', opt: 'option down', shift: 'shift down' };
  var parts = String(A.combo).toLowerCase().split('+').map(function (s) { return s.trim(); }).filter(Boolean);
  var key = parts.pop(); var using = [];
  parts.forEach(function (m) { if (!mods[m]) throw new Error('unknown modifier ' + m); using.push(mods[m]); });
  if (named[key] !== undefined) se.keyCode(named[key], { using: using });
  else if (key.length === 1) se.keystroke(key, { using: using });
  else throw new Error('unknown key ' + key);
  return JSON.stringify({ ok: true }); })()`,
  focus: `(function () { focusWin(A.window); return JSON.stringify({ ok: true }); })()`,
  cgWindowId: `(function () {
  ObjC.import('CoreGraphics');
  var list = ObjC.deepUnwrap(ObjC.castRefToObject($.CGWindowListCopyWindowInfo($.kCGWindowListOptionOnScreenOnly, 0))) || [];
  var mine = list.filter(function (w) { return w.kCGWindowOwnerPID === A.pid && w.kCGWindowLayer === 0; });
  var byTitle = A.title ? mine.filter(function (w) { return w.kCGWindowName === A.title; }) : [];
  var pick = byTitle[0] || mine[A.idx] || mine[0];
  return JSON.stringify(pick ? pick.kCGWindowNumber : 0); })()`,
  bundlePids: `(function () {
  var apps = ObjC.deepUnwrap($.NSWorkspace.sharedWorkspace.runningApplications.valueForKey('processIdentifier')) || [];
  return JSON.stringify(apps); })()`,
  session: `(function () {
  ObjC.import('CoreGraphics'); ObjC.import('ApplicationServices');
  var front = ''; try { front = se.processes.whose({ frontmost: true })()[0].name(); } catch (e) { front = 'unknown: ' + e.message; }
  var d = ObjC.deepUnwrap(ObjC.castRefToObject($.CGSessionCopyCurrentDictionary())) || {};
  var ax = false; try { ax = $.AXIsProcessTrusted(); } catch (e) {}
  var sr = null; try { sr = $.CGPreflightScreenCaptureAccess(); } catch (e) {}
  return JSON.stringify({ front: front, locked: !!d.CGSSessionScreenIsLocked, on_console: d.kCGSSessionOnConsoleKey !== false, ax: !!ax, screen_recording: sr }); })()`,
  probe: `
ObjC.import('Cocoa');
var A = JSON.parse(ObjC.unwrap($.NSProcessInfo.processInfo.environment.objectForKey('PHX_ARGS')));
var app = $.NSApplication.sharedApplication;
app.setActivationPolicy($.NSApplicationActivationPolicyRegular);
app.finishLaunching;
var win = $.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer($.NSMakeRect(240, 240, 440, 120), $.NSWindowStyleMaskTitled, $.NSBackingStoreBuffered, false);
win.title = $(A.title);
var tf = $.NSTextField.alloc.initWithFrame($.NSMakeRect(20, 40, 400, 30));
win.contentView.addSubview(tf);
win.makeKeyAndOrderFront(null); win.makeFirstResponder(tf);
app.activateIgnoringOtherApps(true);
// Newer macOS ignores activateIgnoringOtherApps for a background-launched process; ask the
// running-application object as well so the probe window really becomes key.
try { $.NSRunningApplication.currentApplication.activateWithOptions(1 << 1); } catch (e) {}
var mask = $.NSEventMaskAny || $.NSAnyEventMask;
var end = Date.now() + A.seconds * 1000, last = null;
while (Date.now() < end) {
  var ev = app.nextEventMatchingMaskUntilDateInModeDequeue(mask, $.NSDate.dateWithTimeIntervalSinceNow(0.1), $.NSDefaultRunLoopMode, true);
  if (ev && !ev.isNil()) app.sendEvent(ev);
  app.updateWindows;
  var v = ObjC.unwrap(tf.stringValue) || '';
  if (v !== last) { last = v; $(v).writeToFileAtomicallyEncodingError(A.out, true, $.NSUTF8StringEncoding, null); }
}
'done'`,
};

// ---- Windows PowerShell scripts ----

const PS_PRELUDE = `
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
if (-not ('PhxU' -as [type])) { Add-Type @"
using System; using System.Runtime.InteropServices;
public static class PhxU {
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
"@ }
[void][PhxU]::SetProcessDPIAware()
$A = $env:PHX_ARGS | ConvertFrom-Json
$AE = [System.Windows.Automation.AutomationElement]
function Get-Wins {
  $all = $AE::RootElement.FindAll([System.Windows.Automation.TreeScope]::Children, [System.Windows.Automation.Condition]::TrueCondition)
  $idx = @{}; $res = @()
  foreach ($w in $all) { $p = $w.Current.ProcessId; if (-not $idx.ContainsKey($p)) { $idx[$p] = 0 }; $i = $idx[$p]; $idx[$p]++
    $res += [pscustomobject]@{ el = $w; id = "$($p):$i"; pid = $p } }
  $res
}
function Win($id) { $w = Get-Wins | Where-Object { $_.id -eq $id } | Select-Object -First 1; if (-not $w) { throw "no window $id" }; $w.el }
$Walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
function Kids($el) { $r = @(); $c = $Walker.GetFirstChild($el); while ($c -ne $null) { $r += $c; $c = $Walker.GetNextSibling($c) }; ,$r }
function ElAt($win, $path) { $el = $win; foreach ($p in ("$path" -split '/' | Where-Object { $_ -ne '' })) { $k = Kids $el; $n = [int]$p; if ($n -ge $k.Count) { throw "no element at $path" }; $el = $k[$n] }; $el }
function Focus($el) { $h = [IntPtr]$el.Current.NativeWindowHandle; if ($h -ne [IntPtr]::Zero) { [void][PhxU]::ShowWindow($h, 9); [void][PhxU]::SetForegroundWindow($h) }; try { $el.SetFocus() } catch {}; Start-Sleep -Milliseconds 150 }
function MouseClick($x, $y, $n) { [void][PhxU]::SetCursorPos([int]$x, [int]$y); if (-not $n) { $n = 1 }; for ($i = 0; $i -lt $n; $i++) { [PhxU]::mouse_event(2,0,0,0,[UIntPtr]::Zero); [PhxU]::mouse_event(4,0,0,0,[UIntPtr]::Zero); Start-Sleep -Milliseconds 40 } }
function Esc($t) { $sb = New-Object System.Text.StringBuilder; foreach ($ch in $t.ToCharArray()) { if ('+^%~(){}[]'.Contains([string]$ch)) { [void]$sb.Append('{' + $ch + '}') } elseif ($ch -eq [char]10) { [void]$sb.Append('{ENTER}') } elseif ($ch -ne [char]13) { [void]$sb.Append($ch) } }; $sb.ToString() }
function Rect($el) { $r = $el.Current.BoundingRectangle; if ($r.IsEmpty) { return @{x=0;y=0;w=0;h=0} }; @{ x=[int]$r.X; y=[int]$r.Y; w=[int]$r.Width; h=[int]$r.Height } }
`;

const PS = {
  windows: `
$fg = $AE::FocusedElement
$fgPid = if ($fg) { $fg.Current.ProcessId } else { -1 }
$out = @()
foreach ($w in Get-Wins) {
  if ($A.pid -and $w.pid -ne [int]$A.pid) { continue }
  $t = $w.el.Current.Name; if ($A.title -and ($t -notlike "*$($A.title)*")) { continue }
  $app = ''; try { $app = (Get-Process -Id $w.pid).ProcessName } catch {}
  $r = Rect $w.el
  $out += [pscustomobject]@{ id=$w.id; pid=$w.pid; app=$app; title=$t; x=$r.x; y=$r.y; w=$r.w; h=$r.h; focused=($w.pid -eq $fgPid) }
}
ConvertTo-Json -InputObject @($out) -Compress -Depth 4`,
  tree: `
$win = Win $A.window; $depth = if ($A.depth) { [int]$A.depth } else { 6 }; $max = if ($A.max_nodes) { [int]$A.max_nodes } else { 400 }
$script:count = 0
function Node($el, $path, $d) {
  if ($script:count -ge $max) { return $null }; $script:count++
  $c = $el.Current; $r = Rect $el; $v = $null
  try { $vp = $el.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern); $v = [string]$vp.Current.Value; if ($v.Length -gt 200) { $v = $v.Substring(0,200) } } catch {}
  $n = [ordered]@{ path=($path -join '/'); role=$c.ControlType.ProgrammaticName -replace '^ControlType\\.',''; name=$c.Name; value=$v; enabled=$c.IsEnabled; x=$r.x; y=$r.y; w=$r.w; h=$r.h; children=@() }
  if ($d -lt $depth) { $k = Kids $el; for ($i = 0; $i -lt $k.Count -and $script:count -lt $max; $i++) { $ch = Node $k[$i] (@($path) + $i) ($d + 1); if ($ch) { $n.children += $ch } } }
  $n
}
ConvertTo-Json -InputObject (Node $win @() 0) -Compress -Depth 100`,
  click: `
if ($A.path -ne $null) {
  $win = Win $A.window; Focus $win; $el = ElAt $win $A.path; $n = if ($A.count) { [int]$A.count } else { 1 }
  foreach ($pat in @([System.Windows.Automation.InvokePattern]::Pattern, [System.Windows.Automation.SelectionItemPattern]::Pattern, [System.Windows.Automation.TogglePattern]::Pattern)) {
    $p = $null; if ($el.TryGetCurrentPattern($pat, [ref]$p)) {
      for ($i = 0; $i -lt $n; $i++) { if ($p -is [System.Windows.Automation.InvokePattern]) { $p.Invoke() } elseif ($p -is [System.Windows.Automation.SelectionItemPattern]) { $p.Select() } else { $p.Toggle() } }
      ConvertTo-Json -Compress @{ ok=$true; method=$pat.ProgrammaticName }; return } }
  $r = Rect $el; $cx = $r.x + $r.w / 2; $cy = $r.y + $r.h / 2; MouseClick $cx $cy $n
  ConvertTo-Json -Compress @{ ok=$true; method='mouse'; x=$cx; y=$cy }; return
}
if ($A.window) { Focus (Win $A.window) }
MouseClick $A.x $A.y $A.count; ConvertTo-Json -Compress @{ ok=$true; method='mouse'; x=$A.x; y=$A.y }`,
  type: `
if ($A.window) { Focus (Win $A.window) }
$t = [string]$A.text; for ($i = 0; $i -lt $t.Length; $i += 40) { [System.Windows.Forms.SendKeys]::SendWait((Esc $t.Substring($i, [Math]::Min(40, $t.Length - $i)))); Start-Sleep -Milliseconds 20 }
ConvertTo-Json -Compress @{ ok=$true; chars=$t.Length }`,
  key: `
if ($A.window) { Focus (Win $A.window) }
$named = @{ enter='{ENTER}'; return='{ENTER}'; tab='{TAB}'; escape='{ESC}'; esc='{ESC}'; delete='{BACKSPACE}'; backspace='{BACKSPACE}'; forwarddelete='{DEL}'; space=' ';
  up='{UP}'; down='{DOWN}'; left='{LEFT}'; right='{RIGHT}'; home='{HOME}'; end='{END}'; pageup='{PGUP}'; pagedown='{PGDN}' }
1..12 | ForEach-Object { $named["f$_"] = "{F$_}" }
$mods = @{ cmd='^'; command='^'; meta='^'; ctrl='^'; control='^'; alt='%'; option='%'; opt='%'; shift='+' }
$parts = @(([string]$A.combo).ToLower() -split '\\+' | ForEach-Object { $_.Trim() } | Where-Object { $_ })
$key = $parts[-1]; $prefix = ''
foreach ($m in $parts[0..($parts.Count - 2)]) { if ($parts.Count -lt 2) { break }; if (-not $mods.ContainsKey($m)) { throw "unknown modifier $m" }; $prefix += $mods[$m] }
if ($named.ContainsKey($key)) { $k = $named[$key] } elseif ($key.Length -eq 1) { $k = Esc $key } else { throw "unknown key $key" }
[System.Windows.Forms.SendKeys]::SendWait($prefix + $k)
ConvertTo-Json -Compress @{ ok=$true }`,
  focus: `Focus (Win $A.window); ConvertTo-Json -Compress @{ ok=$true }`,
  screenshot: `
if ($A.window) { $win = Win $A.window; $r = Rect $win } else { $b = [System.Windows.Forms.SystemInformation]::VirtualScreen; $r = @{ x=$b.X; y=$b.Y; w=$b.Width; h=$b.Height } }
$bmp = New-Object System.Drawing.Bitmap([int]$r.w, [int]$r.h)
$g = [System.Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen([int]$r.x, [int]$r.y, 0, 0, $bmp.Size); $g.Dispose()
$ms = New-Object System.IO.MemoryStream; $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); $bmp.Dispose()
ConvertTo-Json -Compress @{ png_b64=[Convert]::ToBase64String($ms.ToArray()); w=$r.w; h=$r.h }`,
  quit: `
try { $p = Get-Process -Id ([int]$A.pid); [void]$p.CloseMainWindow(); if ($p.WaitForExit(5000)) { 'closed' } else { 'timeout' } } catch { 'gone' }`,
  session: `
$sid = (Get-Process -Id ([int]$A.pid)).SessionId
$q = ''; try { $q = (query session 2>&1 | Out-String).Trim() } catch { $q = "query session failed: $_" }
$locked = [bool](Get-Process -Name LogonUI -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq $sid })
ConvertTo-Json -Compress @{ session_id=$sid; query=$q; locked=$locked; interactive=[Environment]::UserInteractive }`,
  probe: `
$f = New-Object System.Windows.Forms.Form; $f.Text = $A.title; $f.Width = 460; $f.Height = 140; $f.StartPosition = 'CenterScreen'; $f.TopMost = $true
$tb = New-Object System.Windows.Forms.TextBox; $tb.Left = 20; $tb.Top = 30; $tb.Width = 400; $f.Controls.Add($tb)
$script:last = $null
$tm = New-Object System.Windows.Forms.Timer; $tm.Interval = 100
$end = (Get-Date).AddSeconds([int]$A.seconds)
$tm.Add_Tick({ if ($tb.Text -ne $script:last) { $script:last = $tb.Text; [IO.File]::WriteAllText($A.out, $tb.Text) }; if ((Get-Date) -gt $end) { $f.Close() } })
$f.Add_Shown({ $f.Activate(); $tb.Focus(); $tm.Start() })
[System.Windows.Forms.Application]::Run($f)`,
};

// ---------------------------------------------------------------- runner state

class Runner {
  constructor(cfg, { configPath } = {}) {
    this.cfg = cfg;
    this.configPath = configPath;
    this.lease = null;
    this.released = new Set();
    this.watchdog = setInterval(() => this.checkExpiry().catch(() => {}), 5000);
    this.watchdog.unref?.();
  }

  async checkExpiry() {
    if (this.lease && Date.now() >= this.lease.expiresAt) {
      log(`lease ${this.lease.id} expired, releasing`);
      await this.release(this.lease.id);
    }
  }

  resetPaths() { return (this.cfg.reset_paths || []).map(expandPath); }

  requireLease(id) {
    if (!this.lease || !id || id !== this.lease.id) throw new HttpError(409, 'no such active lease');
    return this.lease;
  }

  acquire(body) {
    if (this.lease) throw new HttpError(409, 'busy', { busy: true });
    const id = body.lease_id ? String(body.lease_id) : crypto.randomUUID();
    if (!LEASE_ID_RE.test(id)) throw bad('invalid lease_id');
    let t = body.timeout_s === undefined ? LEASE_DEFAULT_S : Number(body.timeout_s);
    if (!Number.isFinite(t) || t <= 0) throw bad('invalid timeout_s');
    t = Math.min(t, this.cfg.max_timeout_s);
    const base = path.join(os.tmpdir(), 'philium-native');
    fs.mkdirSync(base, { recursive: true });
    const root = path.join(fs.realpathSync.native(base), id);
    if (exists(root)) fs.rmSync(root, { recursive: true, force: true });
    const L = {
      id, root, work: path.join(root, 'work'), profile: path.join(root, 'profile'), artifacts: path.join(root, 'artifacts'),
      expiresAt: Date.now() + t * 1000, saved: [], procs: new Map(), nextProc: 1,
    };
    for (const d of [L.work, L.profile, L.artifacts, path.join(root, 'saved')]) fs.mkdirSync(d, { recursive: true });
    this.lease = L;
    try {
      this.resetPaths().forEach((p, n) => {
        if (exists(p)) { const to = path.join(root, 'saved', String(n)); moveSync(p, to); L.saved.push({ orig: p, saved: to }); }
      });
    } catch (e) {
      // undo partial moves and drop the lease
      for (const s of L.saved) try { moveSync(s.saved, s.orig); } catch {}
      fs.rmSync(root, { recursive: true, force: true });
      this.lease = null;
      throw new HttpError(500, `could not move reset_paths aside: ${e.message}`);
    }
    log(`lease ${id} acquired (${t}s)`);
    return { lease_id: id, root, work: L.work, profile: L.profile, expires_at: new Date(L.expiresAt).toISOString() };
  }

  async release(id) {
    const res = { ok: true, killed: [], restored: [], removed: false, errors: [] };
    if (!this.lease || this.lease.id !== id) {
      if (this.released.has(id)) return res;
      throw new HttpError(409, 'no such active lease');
    }
    const L = this.lease;
    if (L.releasing) return L.releasing;
    L.releasing = (async () => {
      for (const p of L.procs.values()) {
        for (const pid of [p.pid, ...(p.extraPids || [])]) {
          if (!pid) continue;
          try { if (alive(pid) || (!IS_WIN && groupAlive(pid))) { await killTree(pid); res.killed.push(pid); } }
          catch (e) { res.errors.push(`kill ${pid}: ${e.message}`); }
        }
      }
      try {
        const roots = [L.root];
        try { roots.push(fs.realpathSync.native(L.root)); } catch {}
        for (const pid of pidsWithExeUnder([...new Set(roots)])) { await killTree(pid); res.killed.push(pid); }
      } catch (e) { res.errors.push(`scan: ${e.message}`); }
      for (const p of this.resetPaths()) {
        if (exists(p)) {
          try { fs.rmSync(p, { recursive: true, force: true }); } catch (e) { res.errors.push(`remove ${p}: ${e.message}`); }
        }
      }
      for (const s of L.saved) {
        try { moveSync(s.saved, s.orig); res.restored.push(s.orig); } catch (e) { res.errors.push(`restore ${s.orig}: ${e.message} (copy kept at ${s.saved})`); }
      }
      const keepRoot = res.errors.some((e) => e.startsWith('restore'));
      if (!keepRoot) {
        try { fs.rmSync(L.root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); res.removed = true; }
        catch (e) { res.errors.push(`rm root: ${e.message}`); }
      }
      res.killed = [...new Set(res.killed)];
      res.ok = res.errors.length === 0;
      this.lease = null;
      this.released.add(id);
      log(`lease ${id} released ok=${res.ok}`);
      return res;
    })();
    return L.releasing;
  }

  resolveLeasePath(L, p) {
    if (typeof p !== 'string' || !p) throw bad('path required');
    if (p.startsWith('~/') || p.startsWith('~\\')) {
      const abs = expandPath(p);
      const rp = this.resetPaths().find((r) => isInside(abs, r));
      if (!rp) throw bad('~/ paths must be inside a configured reset_path');
      const realAbs = realpathOrNearest(abs);
      if (!this.resetPaths().some((r) => isInside(realAbs, realpathOrNearest(r)))) throw bad('path escapes reset_path via symlink');
      return abs;
    }
    if (path.isAbsolute(p)) {
      const abs = path.resolve(p);
      if (!isInside(abs, L.root)) throw bad('absolute paths must be inside the lease root');
      return confine(L.root, abs);
    }
    return confine(L.work, p);
  }

  // ---- exec / proc

  async exec(body) {
    const L = this.requireLease(body.lease_id);
    let argv = body.argv;
    let installerFile = null;
    if (body.installer !== undefined) {
      const inst = this.cfg.installers?.[body.installer];
      if (!inst || !Array.isArray(inst.argv)) throw bad(`unknown installer ${body.installer}`);
      if (inst.url) {
        if (!/^[0-9a-f]{64}$/i.test(inst.sha256 || '')) throw new HttpError(403, 'installer url without sha256 is refused');
        installerFile = path.join(L.artifacts, path.basename(new URL(inst.url).pathname) || 'installer.bin');
        await download(inst.url, installerFile, inst.sha256.toLowerCase());
      } else if (inst.sha256 && inst.argv[0] && exists(inst.argv[0])) {
        const got = sha256hex(fs.readFileSync(inst.argv[0]));
        if (got !== inst.sha256.toLowerCase()) throw new HttpError(403, 'installer digest mismatch');
      }
      argv = inst.argv.map((a) => (installerFile ? String(a).replaceAll('{file}', installerFile) : String(a)));
      if (installerFile && !inst.argv.some((a) => String(a).includes('{file}'))) argv = argv.length ? argv : [installerFile];
    }
    if (!Array.isArray(argv) || !argv.length || !argv.every((a) => typeof a === 'string')) throw bad('argv must be a non-empty string array');
    refuseSigning(argv);
    const cwd = confine(L.work, body.cwd || '.');
    if (!exists(cwd) || !fs.statSync(cwd).isDirectory()) throw bad('cwd does not exist');
    let t = body.timeout_s === undefined ? EXEC_DEFAULT_S : Number(body.timeout_s);
    if (!Number.isFinite(t) || t <= 0) throw bad('invalid timeout_s');
    t = Math.min(t, EXEC_MAX_S);
    const env = scrubbedEnv(body.env);
    const proc = this.startProc(L, argv, { cwd, env, timeoutS: body.background ? null : t });
    if (body.background) {
      await new Promise((r) => setImmediate(r));
      if (proc.spawnError) throw bad(`spawn failed: ${proc.spawnError}`);
      return { proc_id: proc.id, pid: proc.pid };
    }
    await proc.done;
    if (proc.spawnError) throw bad(`spawn failed: ${proc.spawnError}`);
    return { exit_code: proc.exitCode, stdout: proc.out.toString(), stderr: proc.err.toString(), timed_out: proc.timedOut, duration_ms: proc.endedAt - proc.startedAt };
  }

  startProc(L, argv, { cwd, env, timeoutS }) {
    const id = `p${L.nextProc++}`;
    const p = { id, argv, out: new Capped(), err: new Capped(), running: true, exitCode: null, timedOut: false, startedAt: Date.now(), extraPids: [] };
    let child;
    try { child = spawnTracked(argv, { cwd, env }); }
    catch (e) { p.spawnError = e.message; p.running = false; p.done = Promise.resolve(); p.endedAt = Date.now(); return p; }
    p.child = child; p.pid = child.pid;
    L.procs.set(id, p);
    child.stdout?.on('data', (b) => p.out.push(b));
    child.stderr?.on('data', (b) => p.err.push(b));
    let timer;
    p.done = new Promise((resolve) => {
      child.on('error', (e) => { p.spawnError = e.message; p.running = false; p.endedAt = Date.now(); clearTimeout(timer); resolve(); });
      child.on('close', (code, sig) => { p.running = false; p.exitCode = code ?? (sig ? 128 + (os.constants.signals[sig] || 0) : null); p.endedAt = Date.now(); clearTimeout(timer); resolve(); });
    });
    if (timeoutS) timer = setTimeout(() => { p.timedOut = true; killTree(p.pid); }, timeoutS * 1000);
    return p;
  }

  async proc(body) {
    const L = this.requireLease(body.lease_id);
    const p = L.procs.get(body.proc_id);
    if (!p) throw bad('unknown proc_id');
    const action = body.action || 'status';
    if (action === 'kill') { for (const pid of [p.pid, ...p.extraPids]) await killTree(pid); await Promise.race([p.done, sleep(3000)]); }
    else if (!['status', 'output'].includes(action)) throw bad('action must be status|output|kill');
    const running = p.running || p.extraPids.some(alive);
    const r = { running, exit_code: p.exitCode };
    if (action !== 'status') { r.stdout = p.out.toString(); r.stderr = p.err.toString(); }
    return r;
  }

  // ---- files

  async upload(req) {
    const L = this.requireLease(req.headers['x-lease']);
    const name = path.basename(String(req.headers['x-name'] || '')).replace(/[\\/:*?"<>|\x00-\x1f]/g, '_');
    if (!name || name === '.' || name === '..') throw bad('X-Name required');
    const want = String(req.headers['x-sha256'] || '').toLowerCase();
    if (!/^[0-9a-f]{64}$/.test(want)) throw bad('X-Sha256 required');
    const len = Number(req.headers['content-length'] || 0);
    if (len > UPLOAD_MAX) throw new HttpError(413, 'upload larger than 2 GiB');
    const dest = path.join(L.artifacts, name);
    const tmp = dest + `.part-${crypto.randomBytes(4).toString('hex')}`;
    const hash = crypto.createHash('sha256');
    let bytes = 0;
    await new Promise((resolve, reject) => {
      const ws = fs.createWriteStream(tmp, { mode: 0o644 });
      req.on('data', (chunk) => {
        bytes += chunk.length;
        if (bytes > UPLOAD_MAX) { req.destroy(); ws.destroy(); reject(new HttpError(413, 'upload larger than 2 GiB')); return; }
        hash.update(chunk);
        if (!ws.write(chunk)) { req.pause(); ws.once('drain', () => req.resume()); }
      });
      req.on('end', () => ws.end(() => resolve()));
      req.on('error', reject);
      ws.on('error', reject);
    }).catch((e) => { try { fs.rmSync(tmp, { force: true }); } catch {} throw e; });
    const got = hash.digest('hex');
    if (got !== want) { fs.rmSync(tmp, { force: true }); throw new HttpError(400, 'digest mismatch', { expected: want, sha256: got }); }
    fs.renameSync(tmp, dest);
    return { path: dest, sha256: got, bytes };
  }

  file(body) {
    const L = this.requireLease(body.lease_id);
    const p = this.resolveLeasePath(L, body.path);
    if (typeof body.content_b64 !== 'string') throw bad('content_b64 required');
    const buf = Buffer.from(body.content_b64, 'base64');
    fs.mkdirSync(path.dirname(p), { recursive: true });
    fs.writeFileSync(p, buf);
    if (body.mode !== undefined && !IS_WIN) fs.chmodSync(p, typeof body.mode === 'string' ? parseInt(body.mode, 8) : Number(body.mode));
    return { path: p, bytes: buf.length };
  }

  async hash(body) {
    const L = this.requireLease(body.lease_id);
    const p = this.resolveLeasePath(L, body.path);
    if (!exists(p) || !fs.statSync(p).isFile()) throw new HttpError(404, 'no such file');
    const h = crypto.createHash('sha256'); let bytes = 0;
    await new Promise((res, rej) => fs.createReadStream(p).on('data', (c) => { h.update(c); bytes += c.length; }).on('end', res).on('error', rej));
    return { path: p, sha256: h.digest('hex'), bytes };
  }

  // ---- info / gui

  info() {
    const tool = (cmd, args) => {
      const r = IS_WIN ? spawnSync(process.env.ComSpec || 'cmd.exe', ['/d', '/c', cmd, ...args], { encoding: 'utf8', timeout: 15000, windowsHide: true })
        : spawnSync(cmd, args, { encoding: 'utf8', timeout: 15000 });
      return r.status === 0 ? String(r.stdout).trim().split('\n')[0] : null;
    };
    return {
      runner_version: RUNNER_VERSION, os: process.platform, arch: process.arch, hostname: os.hostname(),
      gui: this.cfg._no_gui ? { session: false, detail: 'gui probe disabled (selftest)' } : guiSession(),
      lease: this.lease ? { id: this.lease.id, expires_at: new Date(this.lease.expiresAt).toISOString() } : null,
      tools: { node: process.version, git: tool('git', ['--version']), npm: tool('npm', ['--version']) },
      installers: Object.keys(this.cfg.installers || {}),
      reset_paths: this.cfg.reset_paths || [],
    };
  }

  async gui(body) {
    const L = this.requireLease(body.lease_id);
    if (this.cfg._no_gui) throw new HttpError(403, 'gui disabled');
    const { action } = body;
    const params = { ...body }; delete params.lease_id; delete params.action;
    if (!IS_MAC && !IS_WIN) throw new HttpError(501, 'gui backend only on macOS and Windows');
    switch (action) {
      case 'windows': case 'tree': case 'click': case 'type': case 'key': case 'focus':
        if (['tree', 'focus'].includes(action) && !params.window) throw bad('window required');
        if (action === 'click' && params.path == null && (typeof params.x !== 'number' || typeof params.y !== 'number')) throw bad('path or x,y required');
        if (action === 'click' && params.path != null && !params.window) throw bad('window required with path');
        if (action === 'type' && typeof params.text !== 'string') throw bad('text required');
        if (action === 'key' && typeof params.combo !== 'string') throw bad('combo required');
        if (params.pid !== undefined) params.pid = Number(params.pid);
        return IS_MAC ? jxa(JXA_PRE + JXA[action], params) : ps(PS[action], params);
      case 'screenshot': return this.screenshot(L, params.window);
      case 'launch': return this.launch(L, params);
      case 'quit': return this.quit(L, params);
      default: throw bad(`unknown gui action ${action}`);
    }
  }

  screenshot(L, windowId) {
    if (IS_WIN) return ps(PS.screenshot, { window: windowId });
    const file = path.join(L.artifacts, `shot-${Date.now()}-${crypto.randomBytes(3).toString('hex')}.png`);
    const args = ['-x', '-o'];
    if (windowId) {
      const [pid, idx] = String(windowId).split(':').map(Number);
      const wins = jxa(JXA_PRE + JXA.windows, { pid });
      const w = Array.isArray(wins) ? wins.find((x) => x.id === windowId) : null;
      const cg = jxa(JXA_PRE + JXA.cgWindowId, { pid, idx: idx || 0, title: w?.title || '' });
      if (cg) args.push(`-l${cg}`);
    }
    args.push(file);
    const r = spawnSync('screencapture', args, { encoding: 'utf8', timeout: 30000 });
    if (r.status !== 0 || !exists(file)) throw new HttpError(424, `screencapture failed (${String(r.stderr).trim()}). Screen Recording permission may be missing for ${process.execPath}.`);
    const buf = fs.readFileSync(file); fs.rmSync(file, { force: true });
    return { png_b64: buf.toString('base64'), ...pngSize(buf) };
  }

  async launch(L, params) {
    if (typeof params.path !== 'string' || !params.path) throw bad('path required');
    const args = (params.args || []).map(String);
    refuseSigning([params.path, ...args]);
    const env = scrubbedEnv(params.env);
    if (IS_MAC && /\.app\/?$/.test(params.path)) {
      const appPath = path.resolve(params.path.replace(/\/$/, ''));
      const exeRoot = path.join(appPath, 'Contents') + '/';
      const before = new Set(pidsWithExeUnder([path.join(appPath, 'Contents')]));
      const p = this.startProc(L, ['open', '-n', '-W', '-a', appPath, '--args', ...args], { cwd: L.work, env });
      for (let i = 0; i < 50 && !p.extraPids.length; i++) {
        await sleep(200);
        p.extraPids = pidsWithExeUnder([exeRoot.slice(0, -1)]).filter((x) => !before.has(x));
      }
      return { proc_id: p.id, pid: p.extraPids[0] || p.pid, open_pid: p.pid };
    }
    const p = this.startProc(L, [params.path, ...args], { cwd: L.work, env });
    await sleep(50);
    if (p.spawnError) throw bad(`launch failed: ${p.spawnError}`);
    return { proc_id: p.id, pid: p.pid };
  }

  async quit(L, params) {
    const p = L.procs.get(params.proc_id);
    if (!p) throw bad('unknown proc_id');
    const pids = [...p.extraPids, p.pid].filter(Boolean);
    for (const pid of pids) {
      if (IS_WIN) ps(PS.quit, { pid }, 15000);
      else try { process.kill(pid, 'SIGTERM'); } catch {}
    }
    for (let i = 0; i < 50 && pids.some(alive); i++) await sleep(100);
    let forced = false;
    for (const pid of pids) if (alive(pid)) { forced = true; await killTree(pid); }
    await Promise.race([p.done, sleep(2000)]);
    return { ok: true, forced };
  }

  async ready(body) {
    const L = this.requireLease(body.lease_id);
    if (this.cfg._no_gui) throw new HttpError(403, 'gui disabled');
    const res = { ok: false, window_opened: false, input_received: false, detail: '' };
    if (!IS_MAC && !IS_WIN) { res.detail = 'gui backend only on macOS and Windows'; return res; }
    const sess = guiSession();
    if (!sess.session) { res.detail = `no usable GUI session: ${sess.detail}`; return res; }
    const code = crypto.randomBytes(6).toString('base64').replace(/[^A-Za-z0-9]/g, '').slice(0, 8).padEnd(8, 'x');
    const title = `philium-probe-${crypto.randomBytes(3).toString('hex')}`;
    const out = path.join(L.root, 'probe.txt');
    fs.rmSync(out, { force: true });
    const params = JSON.stringify({ title, out, seconds: 20 });
    const env = { ...process.env, PHX_ARGS: params };
    // macOS only lets a real app bundle take keyboard focus, so the probe is compiled into a
    // tiny applet in the lease folder (a plain `osascript` window never becomes key).
    let macApplet = null;
    if (IS_MAC) {
      const src = path.join(L.root, 'probe.js');
      const appDir = path.join(L.root, 'philium-probe.app');
      fs.writeFileSync(src, JXA.probe);
      fs.rmSync(appDir, { recursive: true, force: true });
      const c = spawnSync('osacompile', ['-l', 'JavaScript', '-o', appDir, src], { encoding: 'utf8', timeout: 60000 });
      if (c.status !== 0) { res.detail = `could not build the probe app: ${String(c.stderr).trim().slice(0, 300)}`; return res; }
      macApplet = path.join(appDir, 'Contents', 'MacOS', 'applet');
    }
    const child = IS_MAC
      ? spawn(macApplet, [], { env, stdio: ['ignore', 'ignore', 'pipe'], detached: true })
      : spawn('powershell', ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-STA', '-Command', PS_BOOT], { env, stdio: ['pipe', 'ignore', 'pipe'], windowsHide: false });
    let stderr = '';
    child.stderr.on('data', (b) => { stderr += b; });
    if (!IS_MAC) child.stdin.end(PS_PRELUDE + PS.probe);
    const probeProc = { id: `probe-${Date.now()}`, pid: child.pid, extraPids: [], running: true, out: new Capped(), err: new Capped(), done: new Promise((r) => child.on('close', r)) };
    L.procs.set(probeProc.id, probeProc);
    try {
      let win = null;
      for (let i = 0; i < 40 && !win; i++) {
        await sleep(250);
        try {
          const ws = IS_MAC ? jxa(JXA_PRE + JXA.windows, { pid: child.pid }) : ps(PS.windows, { title });
          win = Array.isArray(ws) ? ws.find((w) => String(w.title).includes(title)) : null;
        } catch (e) { if (e.status === 424) { res.detail = e.message; return res; } }
        if (child.exitCode !== null) break;
      }
      if (!win) { res.detail = `probe window did not appear${stderr ? `: ${stderr.trim().slice(0, 500)}` : ''}`; return res; }
      res.window_opened = true;
      try {
        if (IS_MAC) { jxa(JXA_PRE + JXA.focus, { window: win.id }); jxa(JXA_PRE + JXA.type, { window: win.id, text: code }); }
        else { ps(PS.focus, { window: win.id }); ps(PS.type, { window: win.id, text: code }); }
      } catch (e) { res.detail = e.status === 424 ? e.message : `typing failed: ${e.message}`; return res; }
      let got = '';
      for (let i = 0; i < 20; i++) { await sleep(150); try { got = fs.readFileSync(out, 'utf8'); } catch {} if (got.includes(code)) break; }
      res.input_received = got.includes(code);
      try { const s = this.screenshot(L, win.id); res.png_b64 = s.png_b64; }
      catch (e) { res.detail += `screenshot failed: ${e.message} `; }
      if (IS_MAC && res.png_b64 && sess.screen_recording === false)
        res.detail += `Screen Recording permission is missing for ${process.execPath}; screenshots show only the desktop. `;
      if (!res.input_received) res.detail += `typed code did not reach the probe text field (got ${JSON.stringify(got.slice(0, 40))}). ` +
        (IS_MAC ? `Check Accessibility permission for ${process.execPath}.` : 'Check that the runner runs in the interactive user session and the desktop is unlocked.');
      res.ok = res.window_opened && res.input_received && !!res.png_b64;
      if (res.ok) res.detail = res.detail || 'probe window opened, typed code read back';
      return res;
    } finally {
      await killTree(child.pid);
      L.procs.delete(probeProc.id);
      fs.rmSync(out, { force: true });
    }
  }
}

function guiSession() {
  try {
    if (IS_MAC) {
      const uid = process.getuid();
      const lc = spawnSync('launchctl', ['print', `gui/${uid}`], { encoding: 'utf8', timeout: 10000 });
      if (lc.status !== 0) return { session: false, detail: `launchctl print gui/${uid} failed: no Aqua GUI session for this user` };
      const r = runJxa(JXA_PRE + JXA.session, {}, 15000);
      if (r.status !== 0) {
        const hint = permissionHint(r.stderr);
        return { session: false, detail: hint || `JXA session probe failed: ${String(r.stderr).trim().slice(0, 300)}` };
      }
      const s = JSON.parse(String(r.stdout).trim());
      const notes = [];
      if (!s.ax) notes.push(`Accessibility permission missing for ${process.execPath}`);
      if (s.screen_recording === false) notes.push(`Screen Recording permission missing for ${process.execPath}`);
      if (s.locked || /loginwindow/i.test(s.front)) return { session: false, detail: `screen is locked (frontmost: ${s.front})`, screen_recording: s.screen_recording };
      return { session: true, detail: `gui/${uid} active, frontmost ${s.front}${notes.length ? '; ' + notes.join('; ') : ''}`, screen_recording: s.screen_recording, accessibility: s.ax };
    }
    if (IS_WIN) {
      const r = runPs(PS_PRELUDE + PS.session, { pid: process.pid }, 20000);
      if (r.status !== 0) return { session: false, detail: `session probe failed: ${String(r.stderr).trim().slice(0, 300)}` };
      const s = JSON.parse(String(r.stdout).trim());
      if (s.session_id === 0) return { session: false, detail: 'runner is in session 0 (service); start it from a logon task in the user session' };
      if (s.locked) return { session: false, detail: `session ${s.session_id} is locked (LogonUI running)` };
      return { session: true, detail: `session ${s.session_id}, interactive=${s.interactive}\n${s.query}` };
    }
    return { session: false, detail: `no gui backend for ${process.platform}` };
  } catch (e) {
    return { session: false, detail: `session check failed: ${e.message}` };
  }
}

function pngSize(buf) {
  if (buf.length > 24 && buf.readUInt32BE(12) === 0x49484452) return { w: buf.readUInt32BE(16), h: buf.readUInt32BE(20) };
  return { w: 0, h: 0 };
}

async function download(url, dest, sha) {
  const u = new URL(url);
  if (u.protocol !== 'https:') throw new HttpError(403, 'installer url must be https');
  const r = await fetch(url, { redirect: 'follow' });
  if (!r.ok) throw new HttpError(502, `installer download failed: HTTP ${r.status}`);
  const buf = Buffer.from(await r.arrayBuffer());
  const got = sha256hex(buf);
  if (got !== sha) throw new HttpError(403, `installer digest mismatch (got ${got})`);
  fs.writeFileSync(dest, buf, { mode: 0o755 });
}

// ---------------------------------------------------------------- http server

function log(msg) { if (!process.env.PHX_QUIET) process.stderr.write(`[runner ${new Date().toISOString()}] ${msg}\n`); }

function authOk(req, tokenSha) {
  const m = /^Bearer (.+)$/.exec(req.headers.authorization || '');
  const got = crypto.createHash('sha256').update(m ? m[1].trim() : crypto.randomBytes(16)).digest();
  const want = Buffer.from(tokenSha, 'hex');
  return crypto.timingSafeEqual(got, want) && !!m;
}

async function readJson(req) {
  const chunks = []; let n = 0;
  for await (const c of req) { n += c.length; if (n > JSON_MAX) throw new HttpError(413, 'body too large'); chunks.push(c); }
  if (!n) return {};
  try { const v = JSON.parse(Buffer.concat(chunks).toString('utf8')); if (!v || typeof v !== 'object' || Array.isArray(v)) throw 0; return v; }
  catch { throw bad('body must be a JSON object'); }
}

function startServer(cfg, { host, port, configPath } = {}) {
  const runner = new Runner(cfg, { configPath });
  const server = http.createServer(async (req, res) => {
    const send = (status, obj) => {
      const s = JSON.stringify(obj);
      res.writeHead(status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(s), 'cache-control': 'no-store' });
      res.end(s);
    };
    try {
      if (!authOk(req, cfg.token_sha256)) { req.resume(); return send(401, { error: 'unauthorized' }); }
      const url = new URL(req.url, 'http://x');
      const route = `${req.method} ${url.pathname}`;
      let out;
      switch (route) {
        case 'GET /v1/info': out = runner.info(); break;
        case 'POST /v1/lease': out = runner.acquire(await readJson(req)); break;
        case 'POST /v1/upload': out = await runner.upload(req); break;
        case 'POST /v1/ready': out = await runner.ready(await readJson(req)); break;
        case 'POST /v1/exec': out = await runner.exec(await readJson(req)); break;
        case 'POST /v1/proc': out = await runner.proc(await readJson(req)); break;
        case 'POST /v1/file': out = runner.file(await readJson(req)); break;
        case 'POST /v1/hash': out = await runner.hash(await readJson(req)); break;
        case 'POST /v1/gui': out = await runner.gui(await readJson(req)); break;
        case 'POST /v1/release': { const b = await readJson(req); out = await runner.release(String(b.lease_id || '')); break; }
        default: req.resume(); return send(404, { error: 'not found' });
      }
      send(200, out);
    } catch (e) {
      if (e instanceof HttpError) return send(e.status, { error: e.message, ...(e.extra || {}) });
      log(`error: ${e.stack || e}`);
      send(500, { error: String(e.message || e) });
    }
  });
  server.requestTimeout = 0;
  server.headersTimeout = 60000;
  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, host, () => resolve({ server, runner, port: server.address().port }));
  });
}

async function cmdServe(configPath = DEFAULT_CONFIG) {
  const cfg = loadConfig(configPath);
  const [host, portS] = cfg.listen.split(/:(?=\d+$)/);
  const { server, runner, port } = await startServer(cfg, { host, port: Number(portS), configPath });
  log(`listening on ${host}:${port}`);
  const stop = async () => {
    if (runner.lease) await runner.release(runner.lease.id).catch(() => {});
    server.close(); process.exit(0);
  };
  process.on('SIGINT', stop); process.on('SIGTERM', stop);
}

// ---------------------------------------------------------------- selftest (no gui actions)

async function cmdSelftest() {
  process.env.PHX_QUIET = '1';
  const tmp = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), 'phx-selftest-')));
  const token = crypto.randomBytes(32).toString('hex');
  const rpExisting = path.join(tmp, 'reset-existing');
  const rpNew = path.join(tmp, 'reset-new');
  fs.mkdirSync(rpExisting); fs.writeFileSync(path.join(rpExisting, 'state.txt'), 'original');
  const cfg = { listen: '127.0.0.1:0', token_sha256: sha256hex(token), reset_paths: [rpExisting, rpNew], installers: {}, max_timeout_s: 14400, _no_gui: true };
  const { server, runner, port } = await startServer(cfg, { host: '127.0.0.1', port: 0 });
  const base = `http://127.0.0.1:${port}`;
  const call = async (method, p, body, headers = {}, tok = token) => {
    const r = await fetch(base + p, {
      method, headers: { authorization: `Bearer ${tok}`, ...(body && !Buffer.isBuffer(body) ? { 'content-type': 'application/json' } : {}), ...headers },
      body: body === undefined ? undefined : Buffer.isBuffer(body) ? body : JSON.stringify(body),
    });
    let j = null; try { j = await r.json(); } catch {}
    return { status: r.status, body: j };
  };
  let failures = 0;
  const check = async (name, fn) => {
    try { await fn(); console.log(`PASS ${name}`); }
    catch (e) { failures++; console.log(`FAIL ${name}: ${e.message}`); }
  };
  const assert = (c, m) => { if (!c) throw new Error(m); };
  const NODE = process.execPath;
  const savedEnv = { GH_TOKEN: process.env.GH_TOKEN, CSC_LINK: process.env.CSC_LINK, APPLE_ID: process.env.APPLE_ID };
  let lease;

  try {
    await check('auth deny', async () => {
      const a = await call('GET', '/v1/info', undefined, {}, 'wrong');
      const b = await fetch(base + '/v1/info');
      assert(a.status === 401 && b.status === 401, `got ${a.status}/${b.status}`);
    });
    await check('lease + reset_path moved aside', async () => {
      const r = await call('POST', '/v1/lease', { lease_id: 'selftest-1', timeout_s: 600 });
      assert(r.status === 200, `lease ${r.status} ${JSON.stringify(r.body)}`);
      lease = r.body;
      assert(!exists(rpExisting), 'reset path still present');
      assert(fs.existsSync(lease.work) && fs.existsSync(lease.profile), 'lease dirs missing');
    });
    await check('lease busy', async () => {
      const r = await call('POST', '/v1/lease', { lease_id: 'selftest-2' });
      assert(r.status === 409, `got ${r.status}`);
      const w = await call('POST', '/v1/exec', { lease_id: 'wrong', argv: [NODE, '-v'] });
      assert(w.status === 409, `wrong lease got ${w.status}`);
    });
    await check('exec runs', async () => {
      const r = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv: [NODE, '-e', 'console.log(process.cwd())'] });
      assert(r.status === 200 && r.body.exit_code === 0, JSON.stringify(r.body));
      assert(fs.realpathSync(r.body.stdout.trim()) === fs.realpathSync(lease.work), `cwd ${r.body.stdout}`);
    });
    await check('exec confinement', async () => {
      const a = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv: [NODE, '-v'], cwd: '../..' });
      assert(a.status === 400, `dotdot got ${a.status}`);
      const b = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv: [NODE, '-v'], cwd: tmp });
      assert(b.status === 400, `absolute got ${b.status}`);
      fs.symlinkSync(tmp, path.join(lease.work, 'escape'), 'dir');
      const c = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv: [NODE, '-v'], cwd: 'escape' });
      assert(c.status === 400, `symlink got ${c.status}`);
      const d = await call('POST', '/v1/file', { lease_id: lease.lease_id, path: 'escape/x.txt', content_b64: 'eA==' });
      assert(d.status === 400, `file symlink got ${d.status}`);
      const e = await call('POST', '/v1/file', { lease_id: lease.lease_id, path: '~/.ssh/x', content_b64: 'eA==' });
      assert(e.status === 400, `~ outside reset got ${e.status}`);
    });
    await check('signing/publishing refusal', async () => {
      const bads = [
        ['npx', 'electron-builder', '--publish', 'always'], ['npx', 'electron-builder', '--publish=onTag'],
        ['npx', 'electron-builder', 'publish'], ['npm', 'publish'], ['/usr/bin/codesign', '-s', 'x', 'a.app'],
        ['xcrun', 'notarytool', 'submit'], ['signtool.exe', 'sign'], ['osslsigncode', 'sign'], ['sh', '-c', 'npm publish'],
      ];
      for (const argv of bads) {
        const r = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv });
        assert(r.status === 403, `${argv.join(' ')} got ${r.status}`);
      }
      const ok = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv: [NODE, '-e', '0', '--publish', 'never'] });
      assert(ok.status === 200, `--publish never got ${ok.status}`);
    });
    await check('env scrub', async () => {
      process.env.GH_TOKEN = 'leak'; process.env.CSC_LINK = 'leak'; process.env.APPLE_ID = 'leak';
      const r = await call('POST', '/v1/exec', {
        lease_id: lease.lease_id, env: { FOO: 'bar', WIN_CSC_LINK: 'leak', NODE_AUTH_TOKEN: 'leak' },
        argv: [NODE, '-e', 'const e=process.env;console.log(JSON.stringify({g:e.GH_TOKEN,c:e.CSC_LINK,a:e.APPLE_ID,w:e.WIN_CSC_LINK,n:e.NODE_AUTH_TOKEN,f:e.FOO,d:e.CSC_IDENTITY_AUTO_DISCOVERY,h:!!(e.HOME||e.USERPROFILE)}))'],
      });
      const o = JSON.parse(r.body.stdout);
      assert(!o.g && !o.c && !o.a && !o.w && !o.n, `leaked ${r.body.stdout}`);
      assert(o.f === 'bar' && o.d === 'false' && o.h, `env ${r.body.stdout}`);
    });
    await check('output cap', async () => {
      const r = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv: [NODE, '-e', 'process.stdout.write("a".repeat(600000)+"END")'] });
      assert(r.body.stdout.length < OUT_CAP + 200 && r.body.stdout.endsWith('END') && r.body.stdout.includes('truncated'), `len ${r.body.stdout.length}`);
    });
    await check('exec timeout', async () => {
      const r = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv: [NODE, '-e', 'setInterval(()=>{},1000)'], timeout_s: 1 });
      assert(r.body.timed_out === true, JSON.stringify(r.body));
    });
    await check('upload digest', async () => {
      const data = Buffer.from('hello artifact');
      const bad1 = await call('POST', '/v1/upload', data, { 'x-lease': lease.lease_id, 'x-name': '../evil.bin', 'x-sha256': 'a'.repeat(64) });
      assert(bad1.status === 400, `mismatch got ${bad1.status}`);
      assert(!fs.readdirSync(path.join(lease.root, 'artifacts')).length, 'partial file left');
      const good = await call('POST', '/v1/upload', data, { 'x-lease': lease.lease_id, 'x-name': '../evil.bin', 'x-sha256': sha256hex(data) });
      assert(good.status === 200 && good.body.path === path.join(lease.root, 'artifacts', 'evil.bin'), JSON.stringify(good.body));
      const h = await call('POST', '/v1/hash', { lease_id: lease.lease_id, path: good.body.path });
      assert(h.body.sha256 === sha256hex(data), 'hash mismatch');
    });
    let bgPid;
    await check('file write + reset_path created during lease', async () => {
      const r = await call('POST', '/v1/file', { lease_id: lease.lease_id, path: 'sub/a.txt', content_b64: Buffer.from('hi').toString('base64') });
      assert(r.status === 200 && r.body.bytes === 2 && !('content_b64' in r.body), JSON.stringify(r.body));
      fs.mkdirSync(rpNew); fs.writeFileSync(path.join(rpNew, 'junk'), 'x');
      fs.mkdirSync(rpExisting); fs.writeFileSync(path.join(rpExisting, 'state.txt'), 'dirty');
    });
    await check('background proc', async () => {
      const r = await call('POST', '/v1/exec', { lease_id: lease.lease_id, argv: [NODE, '-e', 'setInterval(()=>{},1000)'], background: true });
      assert(r.status === 200 && r.body.proc_id && r.body.pid, JSON.stringify(r.body));
      bgPid = r.body.pid;
      const s = await call('POST', '/v1/proc', { lease_id: lease.lease_id, proc_id: r.body.proc_id, action: 'status' });
      assert(s.body.running === true, JSON.stringify(s.body));
    });
    await check('release kills, restores, removes', async () => {
      const r = await call('POST', '/v1/release', { lease_id: lease.lease_id });
      assert(r.status === 200 && r.body.ok, JSON.stringify(r.body));
      await sleep(300);
      assert(!alive(bgPid), `bg pid ${bgPid} still alive`);
      assert(r.body.killed.includes(bgPid), 'bg pid not reported killed');
      assert(fs.readFileSync(path.join(rpExisting, 'state.txt'), 'utf8') === 'original', 'reset path not restored');
      assert(!exists(rpNew), 'created reset path not removed');
      assert(!exists(lease.root) && r.body.removed, 'lease root not removed');
      const again = await call('POST', '/v1/release', { lease_id: lease.lease_id });
      assert(again.status === 200 && again.body.ok, 'release not idempotent');
    });
    await check('timeout expiry auto-release', async () => {
      const r = await call('POST', '/v1/lease', { lease_id: 'selftest-exp', timeout_s: 1 });
      assert(r.status === 200, `lease ${r.status}`);
      const bg = await call('POST', '/v1/exec', { lease_id: 'selftest-exp', argv: [NODE, '-e', 'setInterval(()=>{},1000)'], background: true });
      let info;
      for (let i = 0; i < 30; i++) { await sleep(500); info = await call('GET', '/v1/info'); if (!info.body.lease) break; }
      assert(info.body.lease === null, 'lease not auto-released');
      await sleep(300);
      assert(!alive(bg.body.pid), 'expired lease proc alive');
      assert(!exists(r.body.root), 'expired lease root left');
      assert(fs.readFileSync(path.join(rpExisting, 'state.txt'), 'utf8') === 'original', 'reset path not restored after expiry');
      const again = await call('POST', '/v1/lease', { lease_id: 'selftest-3', timeout_s: 60 });
      assert(again.status === 200, 'cannot lease after expiry');
      await call('POST', '/v1/release', { lease_id: 'selftest-3' });
    });
  } finally {
    for (const [k, v] of Object.entries(savedEnv)) { if (v === undefined) delete process.env[k]; else process.env[k] = v; }
    if (runner.lease) await runner.release(runner.lease.id).catch(() => {});
    clearInterval(runner.watchdog);
    server.close();
    fs.rmSync(tmp, { recursive: true, force: true });
  }
  console.log(failures ? `${failures} check(s) FAILED` : 'selftest OK');
  process.exit(failures ? 1 : 0);
}

// ---------------------------------------------------------------- main

const [cmd, ...rest] = process.argv.slice(2);
const cfgArg = rest.find((a) => a.startsWith('--config='))?.slice(9);
const initFlags = {
  listen: rest.find((a) => a.startsWith('--listen='))?.slice(9),
  resetPaths: rest.filter((a) => a.startsWith('--reset-path=')).map((a) => a.slice(13)).filter(Boolean),
};
if (Number(process.versions.node.split('.')[0]) < 20) { console.error('Node >= 20 required'); process.exit(1); }
if (cmd === 'init') cmdInit(cfgArg || DEFAULT_CONFIG, initFlags);
else if (cmd === 'serve') cmdServe(cfgArg || DEFAULT_CONFIG).catch((e) => { console.error(e.message); process.exit(1); });
else if (cmd === 'selftest') cmdSelftest().catch((e) => { console.error(e.stack); process.exit(1); });
else { console.error('usage: node runner.mjs init [--reset-path=DIR ...] [--listen=HOST:PORT] | serve | selftest  [--config=path]'); process.exit(2); }
