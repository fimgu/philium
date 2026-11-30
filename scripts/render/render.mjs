// Headless render harness: serves ../../dist with a stubbed Tauri bridge and
// screenshots every screen and modal in EMPTY and POPULATED fixture states.
// usage: node render.mjs [outDir] [--only=agents,board] [--sets=empty,populated]
// visible preview: node render.mjs --serve --port=PORT
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { EMPTY, POPULATED, FAILING, SLOW, HUGE, STALE } from "./fixtures.js";
import { FULL } from "./full-fixture.js";
import { checkAgentMessaging, checkChatMessaging } from "./robustness.mjs";
import { checkStoppedHistory } from "./stopped-history.mjs";
import { checkEffortProgress, checkLiveTps } from "./effort-progress.mjs";
import { checkCodeGraph } from "./code-review.mjs";
import { checkReviewPreview } from "./review-preview.mjs";
import { checkMemoryLive, checkMcpLive, checkSkillsLive, checkSurfacesLive, checkHomeSetupLive, checkHomeSetupBackground } from "./live-refresh.mjs";
const SETS = { empty: EMPTY, populated: POPULATED, failing: FAILING, slow: SLOW, huge: HUGE, stale: STALE, full: FULL };

const here = path.dirname(fileURLToPath(import.meta.url));
const args = process.argv.slice(2);
const out = path.resolve(args.find((a) => !a.startsWith("--")) ?? path.join(here, "out"));
const opt = (k, d) => (args.find((a) => a.startsWith(`--${k}=`)) ?? `--${k}=${d}`).split("=")[1];
const only = opt("only", "").split(",").filter(Boolean);
const sets = opt("sets", "empty,populated,failing,slow,huge").split(",");
// --overlap: also flag visible controls and text runs whose boxes collide.
const overlap = args.includes("--overlap");
const CHROME = process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const SIZES = [[1440, 900], [1280, 800]];
const SCREENS = ["home", "agents", "board", "review", "environments", "chat", "terminals", "browser", "surfaces", "skills", "memory", "repos", "code", "activity", "stats", "providers", "settings"];
const serveOnly = args.includes("--serve");
const dist = serveOnly
  ? path.resolve(here, "../../dist-fixture")
  : path.resolve(process.env.PHILIUM_RENDER_DIST ?? path.join(here, "../../dist"));

const mime = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".woff2": "font/woff2", ".png": "image/png", ".svg": "image/svg+xml" };
const server = http.createServer((req, res) => {
  const url = new URL(req.url, "http://localhost");
  if (serveOnly && ["/", "/index.html", "/fixture.js"].includes(url.pathname)) {
    const state = url.searchParams.get("set") || "full";
    const route = url.searchParams.get("screen") || "home";
    if (!Object.hasOwn(SETS, state) || !SCREENS.includes(route)) {
      res.writeHead(400).end("Unknown fixture or screen");
      return;
    }
    if (url.pathname === "/fixture.js") {
      res.setHeader("content-type", mime[".js"]);
      res.end(`(${stub.toString()})(${JSON.stringify(SETS[state])}, ${JSON.stringify(state)}, true);\nlocalStorage.setItem("route", ${JSON.stringify(route)});`);
      return;
    }
    const query = new URLSearchParams({ set: state, screen: route });
    res.setHeader("content-type", mime[".html"]);
    res.end(fs.readFileSync(path.join(dist, "index.html"), "utf8").replace("<head>", `<head><script src="/fixture.js?${query.toString().replaceAll("&", "&amp;")}"></script>`));
    return;
  }
  let p;
  try {
    p = path.resolve(dist, `.${decodeURIComponent(url.pathname)}`);
  } catch {
    res.writeHead(400).end("Invalid path");
    return;
  }
  if (p !== dist && !p.startsWith(`${dist}${path.sep}`)) {
    res.writeHead(404).end();
    return;
  }
  if (!fs.existsSync(p) || fs.statSync(p).isDirectory()) p = path.join(dist, "index.html");
  res.setHeader("content-type", mime[path.extname(p)] ?? "application/octet-stream");
  fs.createReadStream(p).pipe(res);
});

const stub = (fx, setName, serveOnly = false) => {
  const fixtures = fx;
  window.__permissionCalls = [];
  const listeners = new Map();
  window.__test = { sends: [], mode: "reject", holdShell: false, codeCalls: [] };
  // 1x1 PNG referenced by the populated agent transcript.
  window.__test.blobs = new Map([["abababababababababababababababababababababababababababababababab", Uint8Array.from(atob("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="), (c) => c.charCodeAt(0))]]);
  if (setName === "populated") {
    fixtures["workspace.worktrees"].forEach((w) => { w.state = "active"; });
    fixtures["codeindex.tree"].files.unshift({ path: "src/review.py", syms: [{ name: "review", kind: "function", line: 3 }] });
    fixtures["codeindex.graph"].nodes.push({ id: "src/review.py", path: "src/review.py", label: "review.py", kind: "file", group: "src", weight: 8, changed_by: [{ worktree_id: "w1", agent: "lion" }] });
  }
  const nativeScale = CanvasRenderingContext2D.prototype.scale;
  CanvasRenderingContext2D.prototype.scale = function(x, y) { this.canvas.__graphScale = x; return nativeScale.call(this, x, y); };
  window.__fixtures = fixtures;
  window.__emit = (topic, payload) => {
    for (const [id, subscribed] of listeners) {
      if (subscribed === topic) window[`_${id}`]?.({ event: topic, id, payload });
    }
  };
  window.__agentState = (state) => {
    fixtures["agents.get"].state = state;
    fixtures["agents.list"].find((a) => a.id === "a1").state = state;
    window.__emit("agents:changed", { id: "a1" });
  };
  // Simulates a plan-mode turn finishing: the backend bumps the revision and emits agents:changed.
  window.__planTurn = (id = "a1") => {
    const st = window.__test.plans?.[id];
    if (!st?.locked) return;
    st.revision += 1;
    window.__emit("agents:changed", { id, plan: { ...st } });
  };
  let permissionSeq = 2000;
  let cb = 1;
  // Interactive preview (--serve): writes change the in-memory fixtures so
  // the user can click around. Returns undefined to fall through to the
  // read-only fixture handling below.
  const NONE = Symbol("none");
  if (serveOnly) window.__test.mode = "accept";
  const get = (k, d) => (fixtures[k] ??= d);
  const uid = (p) => `${p}${Date.now().toString(36)}${Math.floor(Math.random() * 1e4)}`;
  const slug = (s) => String(s || "item").toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "item";
  const later = (ms, f) => setTimeout(f, ms);
  const agentEvents = (id) => (fixtures[`agents.events:${id}`] ??= id === "a1" ? (fixtures["agents.events"] ?? []) : []);
  const pushAgentEvents = (id, evs) => {
    const list = agentEvents(id);
    let seq = (list.at(-1)?.seq ?? 0) + 1;
    const stamped = evs.map((e) => ({ ...e, seq: seq++ }));
    list.push(...stamped);
    window.__emit("agents:events", { id, events: stamped });
  };
  const setAgent = (id, patch) => {
    const list = get("agents.list", []);
    const a = list.find((x) => x.id === id);
    if (a) Object.assign(a, patch);
    if (fixtures[`agents.get:${id}`]) Object.assign(fixtures[`agents.get:${id}`], patch);
    window.__emit("agents:changed", { id });
    return a;
  };
  const fakeReply = (id, text) => {
    later(400, () => { setAgent(id, { state: "running", live: true }); pushAgentEvents(id, [{ type: "turn.started" }, { type: "model.delta", delta: "On it. " }]); });
    later(1400, () => pushAgentEvents(id, [{ type: "model.delta", delta: `This is the fixture preview, so nothing really ran. You said: "${String(text).slice(0, 200)}"` }, { type: "model.finished", usage: {} }, { type: "assistant.completed", text: "" }]));
    later(1600, () => setAgent(id, { state: "idle" }));
  };
  const live = async (m, x) => {
    // Per-id lookups for sets that ship one record per agent.
    if (m === "agents.get" && x.id) return fixtures[`agents.get:${x.id}`] ?? get("agents.list", []).find((a) => a.id === x.id) ?? fixtures["agents.get"];
    if (m === "agents.events" && x.id) {
      const evs = agentEvents(x.id).filter((e) => e.seq > (x.after ?? 0));
      return x.page ? { events: evs, has_more: false } : evs;
    }
    if (m === "agents.pending_permissions") {
      const resolved = new Set(window.__permissionCalls.map(({ request_id }) => request_id));
      const out = {};
      for (const a of get("agents.list", [])) {
        const p = agentEvents(a.id).filter((e) => e.type === "permission.requested" && !resolved.has(e.request_id));
        if (p.length) out[a.id] = p;
      }
      return out;
    }
    if (m === "agents.permission") {
      window.__permissionCalls.push(x);
      pushAgentEvents(x.id, [{ type: "permission.resolved", request_id: x.request_id, decision: x.decision }]);
      setAgent(x.id, { state: "running", warnings: [] });
      fakeReply(x.id, x.decision === "deny" ? "(denied)" : "(approved)");
      return {};
    }
    if (m === "access.pending") return get("access.pending", []).filter((r) => !x.agent_id || r.agent_id === x.agent_id);
    if (m === "access.catalog") return get("workspace.repos_list", []).filter((r) => r.id !== x.exclude_repo_id);
    if (m === "access.decide") {
      fixtures["access.pending"] = get("access.pending", []).filter((r) => r.id !== x.request_id);
      window.__emit("access:changed", {});
      return {};
    }
    // Providers
    if (m === "providers.save") {
      const list = get("providers.list", []);
      const id = slug(x.id || x.name);
      const existing = list.find((p) => p.id === id);
      if (x.create && existing) throw `A provider with id '${id}' already exists`;
      if (!x.name?.trim()) throw "Name is required";
      const rec = { ...(existing ?? {}), id, name: x.name, kind: x.kind, base_url: x.base_url || existing?.base_url, has_key: !!x.api_key || !!existing?.has_key,
        trusted: !!x.trusted, guard: x.guard, enabled: x.enabled !== false, model_count: existing?.model_count ?? 3, models_cached_at: Date.now() };
      if (existing) Object.assign(existing, rec); else list.push(rec);
      if (!existing) {
        const ms = get("providers.models", []);
        for (const [mid, disp] of [["model-large", "Large"], ["model-medium", "Medium"], ["model-small", "Small"]]) ms.push({ provider_id: id, provider_name: x.name, model_id: mid, ref: `${id}/${mid}`, display: `${x.name} ${disp}`, enabled: 1, trust: x.trusted ? undefined : "untrusted", context_window: 128000 });
      }
      window.__emit("providers:changed", { id });
      return rec;
    }
    if (m === "providers.remove") {
      fixtures["providers.list"] = get("providers.list", []).filter((p) => p.id !== x.id);
      fixtures["providers.models"] = get("providers.models", []).filter((p) => p.provider_id !== x.id);
      window.__emit("providers:changed", { id: x.id });
      return {};
    }
    if (m === "providers.set_default") { fixtures["providers.default"] = x.ref; window.__emit("providers:changed", {}); return x.ref; }
    if (m === "providers.set_model") {
      const mm = get("providers.models", []).find((r) => r.provider_id === x.provider && r.model_id === x.model);
      if (mm) Object.assign(mm, "enabled" in x ? { enabled: x.enabled ? 1 : 0 } : {}, x.alias !== undefined ? { alias: x.alias } : {});
      return {};
    }
    if (m === "providers.refresh_models") return get("providers.models", []).filter((r) => r.provider_id === x.id);
    if (m === "providers.oauth_start") {
      const sub = { claude_oauth: ["claude", "Claude"], chatgpt_oauth: ["chatgpt", "ChatGPT"], antigravity_oauth: ["google", "Google Antigravity"] }[x.kind] ?? [slug(x.kind), x.kind];
      const flow = { id: uid("oauth"), user_code: "PHIL-1234", verify_url: "https://example.com/verify", manual_url: "https://example.com/verify", listening: true };
      later(2500, () => {
        const list = get("providers.list", []);
        const p = list.find((r) => r.id === sub[0]);
        const rec = { id: sub[0], name: sub[1], kind: x.kind, signed_in: true, trusted: true, enabled: true, guard: "redact", model_count: 3, account: { email: "you@example.com", plan: "Pro" }, models_cached_at: Date.now() };
        if (p) Object.assign(p, rec); else list.push(rec);
        window.__emit("oauth:done", { id: flow.id, ok: true });
        window.__emit("providers:changed", { id: sub[0] });
      });
      return flow;
    }
    if (m === "providers.oauth_paste" || m === "providers.oauth_cancel") return {};
    if (m === "providers.oauth_signout") {
      const p = get("providers.list", []).find((r) => r.id === x.id);
      if (p) { p.signed_in = false; p.account = null; }
      window.__emit("providers:changed", { id: x.id });
      return {};
    }
    // Agents
    if (m === "agents.spawn") {
      const names = get("agents.names", []);
      const list = get("agents.list", []);
      const name = x.name || names.shift() || `agent-${list.length + 1}`;
      const repo = get("workspace.repos_list", []).find((r) => r.id === x.repo_id);
      const parent = list.find((p) => p.id === x.parent_id);
      const a = { id: uid("a"), name, state: "running", live: true, role: x.role || "worker", strict: !!x.strict, model_ref: x.model || fixtures["providers.default"] || "",
        repo_id: x.repo_id || null, repo_name: repo?.name, branch: `agent/${name}`, title: (x.brief || "New agent").split("\n")[0].slice(0, 80), parent_id: parent?.id ?? null, parent_name: parent?.name ?? null,
        created_at: Date.now(), last_active_at: Date.now(), warnings: [], children: [], children_count: 0 };
      list.unshift(a);
      fixtures[`agents.get:${a.id}`] = a;
      fixtures[`agents.events:${a.id}`] = [];
      window.__emit("agents:changed", { id: a.id });
      if (x.brief) { pushAgentEvents(a.id, [{ type: "message.created", role: "user", content: x.brief }]); fakeReply(a.id, x.brief); }
      return a;
    }
    if (m === "agents.send") {
      pushAgentEvents(x.id, [{ type: "message.created", role: "user", content: x.text, images: x.images?.length || 0 }]);
      fakeReply(x.id, x.text);
      return {};
    }
    if (m === "agents.stop") { setAgent(x.id, { state: "stopped", live: false }); return {}; }
    if (m === "agents.cancel") { setAgent(x.id, { state: "idle" }); return {}; }
    if (m === "agents.resume") { setAgent(x.id, { state: "idle", live: true }); return {}; }
    if (m === "agents.remove" || m === "agents.remove_many") {
      const ids = new Set(x.ids ?? [x.id]);
      fixtures["agents.list"] = get("agents.list", []).filter((a) => !ids.has(a.id));
      for (const id of ids) window.__emit("agents:changed", { id, removed: true });
      return { removed: [...ids] };
    }
    // Board
    if (m === "board.create") {
      const t = { id: uid("t"), title: x.title, status: "open", priority: Number(x.priority) || 2, owner: null, depends_on: [], repo_id: x.repo_id, detail: "", created_at: Date.now() };
      get("board.list", []).unshift(t);
      window.__emit("board:changed", {});
      return t;
    }
    if (m === "board.update") {
      const t = get("board.list", []).find((r) => r.id === x.task_id);
      if (t) Object.assign(t, x.patch ?? {});
      window.__emit("board:changed", {});
      return t ?? {};
    }
    if (m === "board.get") {
      const t = get("board.list", []).find((r) => r.id === x.task_id);
      return t ? { check_results: [], playbook_progress: null, ...t } : undefined;
    }
    if (m === "board.reset") { fixtures["board.list"] = []; window.__emit("board:changed", {}); return {}; }
    if (m === "board.mail_send") {
      get("board.mail_inbox", []).unshift({ id: Date.now(), from_agent: "you", to_target: x.to, body: x.body, created_at: Date.now() });
      return {};
    }
    // Memory, MCP, skills, settings
    if (m === "library.save") { get("library.list", []).unshift({ id: uid("m"), title: String(x.content).slice(0, 48), status: "active", created_at: Date.now() / 1000, updated_at: Date.now() / 1000, files: [], ...x }); window.__emit("library", {}); return {}; }
    if (m === "library.forget") { fixtures["library.list"] = get("library.list", []).filter((r) => r.id !== x.id); window.__emit("library", {}); return {}; }
    if (m === "mcp.servers_save") {
      const list = get("mcp.servers_list", []);
      const i = list.findIndex((s) => s.name === (x.original ?? x.server.name));
      if (i >= 0) list[i] = x.server; else list.push(x.server);
      return {};
    }
    if (m === "mcp.servers_delete") { fixtures["mcp.servers_list"] = get("mcp.servers_list", []).filter((s) => s.name !== x.name); return {}; }
    if (m === "skills.set_enabled") {
      const s = get("skills.list", { skills: [] }).skills.find((r) => r.name === x.name);
      if (s) s.enabled = !!x.enabled;
      return {};
    }
    if (m === "app.settings_set") {
      const s = get("app.settings_get", {});
      if (x.key !== undefined) s[x.key] = x.value; else Object.assign(s, x.values ?? x);
      return {};
    }
    if (m === "app.update_check") return { available: false };
    if (m === "workspace.repo_remove") { fixtures["workspace.repos_list"] = get("workspace.repos_list", []).filter((r) => r.id !== x.id); return {}; }
    if (m === "terminals.kill") { const t = get("terminals.list", []).find((r) => r.id === x.id); if (t) { t.state = "exited"; t.exit_code = 130; } return {}; }
    if (m === "terminals.clear_exited") { fixtures["terminals.list"] = get("terminals.list", []).filter((r) => r.state !== "exited"); return {}; }
    if (m === "terminals.write" || m === "terminals.resize") return {};
    return undefined;
  };
  const bridge = {
    metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main", windowLabel: "main" } },
    transformCallback(f) { const id = cb++; window[`_${id}`] = f; return id; },
    unregisterCallback() {},
    convertFileSrc: (p) => p,
    async invoke(cmd, a) {
      if (cmd === "plugin:event|listen") {
        listeners.set(a.handler, a.event);
        return a.handler;
      }
      if (cmd === "plugin:event|unlisten") {
        listeners.delete(a.eventId);
        return;
      }
      if (cmd.startsWith("plugin:")) return 1;
      if (cmd === "drafts_put_blob") {
        const bytes = new Uint8Array(a);
        const digest = [...new Uint8Array(await crypto.subtle.digest("SHA-256", bytes))].map((b) => b.toString(16).padStart(2, "0")).join("");
        const sig = bytes.slice(0, 4).join();
        const media = sig === "137,80,78,71" ? "image/png" : sig.startsWith("255,216,255") ? "image/jpeg" : null;
        if (!media) throw "Unsupported image. Use PNG, JPEG, GIF or WebP.";
        (window.__test.blobs ??= new Map()).set(digest, bytes);
        return { sha256: digest, media_type: media, size: bytes.length };
      }
      if (cmd === "drafts_blob") { const b = window.__test.blobs?.get(a.sha256); if (!b) throw "Draft image is missing"; return b; }
      if (cmd === "drafts_load") return structuredClone(window.__test.drafts?.[a.key] ?? { text: "", images: [] });
      if (cmd === "drafts_save") { (window.__test.drafts ??= {})[a.key] = structuredClone(a.draft); return null; }
      if (cmd === "agent_attachment") { (window.__test.attachmentCalls ??= []).push(a); const b = window.__test.blobs?.get(a.sha256); if (!b) throw "attachment not found in this conversation"; return b; }
      if (cmd === "capture_screenshot") { window.__test.captures = (window.__test.captures ?? 0) + 1; if (window.__test.screenshot === "denied") throw "screen-permission"; return window.__test.screenshot ?? new Uint8Array(); }
      if (cmd === "open_screen_settings") { window.__test.settingsOpened = (window.__test.settingsOpened ?? 0) + 1; return null; }
      if (cmd === "rpc") (window.__rpcLog ??= []).push(a.method);
      if (fixtures.__delay) await new Promise((r) => setTimeout(r, fixtures.__delay));
      if (fixtures.__fail && (cmd === "rpc" || cmd === "hal")) {
        window.__n = (window.__n ?? 0) + 1;
        throw fixtures.__fail[window.__n % fixtures.__fail.length];
      }
      if (cmd === "rpc" && serveOnly) {
        const r = await live(a.method, a.args ?? {});
        if (r !== undefined) return r === NONE ? null : JSON.parse(JSON.stringify(r));
      }
      if (cmd === "rpc") {
        if (a.method === "providers.oauth_start" && a.args.kind === "chatgpt_oauth") {
          return { id: "chatgpt-test", user_code: "TEST-CODE", verify_url: "https://example.com/verify" };
        }
        if (a.method === "release_intake.origin_connection" || a.method === "release_intake.origin_accounts" || a.method === "release_intake.origin_connect") {
          const id = a.args.repo_id;
          const origin = id === "r2" ? "demo/hal" : "demo/philium";
          const selections = window.__test.github ??= {};
          if (a.method === "release_intake.origin_accounts") return { accounts: ["work-account", "personal-account"] };
          if (a.method === "release_intake.origin_connect") {
            if (!a.args.login) throw new Error("Expected an explicit login");
            selections[origin] = a.args.login;
          }
          return { origin, login: selections[origin] ?? null, token_saved: false };
        }
        if(a.method==='managed.list' && a.args.task_id==='t2' && a.args.repo_id==='r1')return {tasks:[{id:'t2',agent:'a1',owner:'lion',title:'Refactor worktree cleanup'}],jobs:[{id:'board-job',task:'t2',agent:'a1',cid:'c'.repeat(64),state:'active',expires:Date.now()+60000}]};
        if(a.method==='managed.logs' && a.args.id==='board-job') {if(a.args.task_id!=='t2'||a.args.repo_id!=='r1')throw Error('Unscoped task logs');return {text:'board task fixture output'};}
        if(a.method==='managed.list') return {tasks:[{id:'t1',agent:'a1',owner:'lion',title:'Offline check'}],jobs:window.__test.managed?[{...window.__test.managed}]:[]};
        if(a.method==='managed.launch') {if(a.args.repo_id!=='r1'||a.args.task_id!=='t1'||a.args.agent_id!=='a1'||a.args.profile!=='alpha'||a.args.command!=='echo marker')throw Error('Incorrect preview binding');return window.__test.managed={id:'j1',task_name:'Offline check',agent_name:'lion',profile:'alpha',cid:'b'.repeat(64),expires:Date.now()+60000,state:'active'};}
        if(a.method==='managed.logs') return {text:'fixture marker',truncated:false};
        if(a.method==='managed.release') {if(a.args.id!=='j1'||a.args.repo_id!=='r1')throw Error('Wrong release');Object.assign(window.__test.managed,{state:'released',receipt:'removal verified'});return window.__test.managed;}
        if(a.method==='environments.runtimes') return ['alpha','beta'].map(id=>({id,runtime:'docker',profile:id,label:id}));
        if(a.method==='environments.profiles') return ['alpha','beta'];
        if(a.method==='environments.containers') return [{id:'a'.repeat(64),name:`${a.args.profile}-node`,cluster:'sandbox',image:'fixture:local',status:'Up'}];
        if(a.method==='environments.logs') {if(window.__test.holdLogs)await new Promise(resolve=>window.__test.releaseLogs=resolve);return {text:`${a.args.profile} fixture log`,truncated:false};}
        if (a.method === "agents.get_effort") return window.__test.efforts?.[a.args.id] ?? "default";
        // Plan mode latch (agents.rs set_plan/bump_plan_revision): sends while locked bump the revision.
        if (a.method.startsWith("agents.plan_")) {
          const plans = (window.__test.plans ??= {});
          const st = (plans[a.args.id] ??= { locked: false, revision: 0 });
          if (a.method === "agents.plan_mode") st.locked = true;
          if (a.method === "agents.plan_approve") {
            if (st.locked && a.args.revision !== st.revision) throw "The plan changed since you reviewed it. Read the latest plan, then approve again.";
            st.locked = false;
          }
          (window.__test.planCalls ??= []).push({ method: a.method, ...a.args });
          return { ...st };
        }
        if (a.method === "library.context_slate" && setName === "populated") return {
          budget_tokens: 2000, used_tokens: 180, items: [
            { id: "m1", content: "Run cargo test with the system TMPDIR; the session temp dir is a blocked root.", trust_tier: "user_direct", fact_key: "test.tmpdir", scope: "repo:r1", rank_features: { bm25_rrf: 0.016, dense_rrf: 0, rerank_score: 0, exact_key_match: 0, scope_local: 1, token_efficiency: 1.2 } },
            { id: "m2", content: "Releases are cut from main only after the review gate passes.", trust_tier: "agent_inferred", scope: "repo:r1", rank_features: { bm25_rrf: 0.016, dense_rrf: 0, rerank_score: 0, exact_key_match: 0, scope_local: 1, token_efficiency: 0.9 } },
          ],
        };
        if (a.method === "library.ranker_feedback") { (window.__test.feedback ??= []).push(a.args); return { recorded: true }; }
        if (a.method === "sandbox.test_profile") return { ok: true, probes: [
          { name: "read ~/.ssh", ok: true, detail: "denied" },
          { name: "direct egress to 1.1.1.1:443", ok: true, detail: "blocked" },
          { name: "allowed host via proxy", ok: true, detail: "200 ok" },
        ] };
        if (a.method === "surfaces.catalog") return structuredClone(window.__test.recipes ??= [
          { id: "kicad", name: "KiCad", category: "eda", description: "PCB design", builtin: 1 },
          { id: "grafana-local", name: "Grafana (local)", category: "custom", description: "grafana/grafana:latest", builtin: 0 },
        ]);
        if (a.method === "surfaces.remove_recipe") {
          const r = (window.__test.recipes ?? []).find((x) => x.id === a.args.id);
          if (r?.builtin) throw "built-in surface recipes cannot be deleted";
          window.__test.recipes = (window.__test.recipes ?? []).filter((x) => x.id !== a.args.id);
          return null;
        }
        if (a.method === "app.settings_get" && localStorage.getItem("route") === "review") return { ...(fx["app.settings_get"] ?? {}), release_engineering_tools: "true" };
        if (a.method === "agents.set_effort") {
          if (window.__test.holdEffort) await new Promise((resolve) => { window.__test.releaseEffort = resolve; });
          (window.__test.efforts ??= {})[a.args.id] = a.args.effort;
          return a.args.effort;
        }
        if (window.__test.historyMode) {
          const t = window.__test;
          if (a.method === "agents.list") return structuredClone(Object.values(t.historyAgents));
          if (a.method === "agents.get") return structuredClone(t.historyAgents[a.args.id]);
          if (a.method === "agents.events") {
            const id = a.args.id;
            t.historyCalls.push(id);
            (t.historyPages ??= []).push({ id, after: a.args.after, limit: a.args.limit });
            const events = (t.historyEvents[id] ?? []).filter((e) => e.seq > (a.args.after ?? 0));
            const limit = a.args.limit ?? 5000;
            const response = structuredClone(events.slice(0, limit));
            if (t.holdHistory) await new Promise((resolve, reject) => t.historyPending.push({ id, response, resolve, reject }));
            if (t.failHistory) throw "Saved history unreadable";
            return a.args.page ? { events: response, has_more: events.length > limit } : response;
          }
          if (["agents.resume", "agents.stop"].includes(a.method)) {
            t.historyActions.push(a.method);
            t.historyAgents[a.args.id].live = a.method === "agents.resume";
            t.historyAgents[a.args.id].state = a.method === "agents.resume" ? "idle" : "stopped";
            window.__emit("agents:changed", { id: a.args.id });
            return {};
          }
        }
        if (["codeindex.source", "codeindex.changes", "codeindex.file_diff"].includes(a.method)) {
          window.__test.codeCalls.push({ method: a.method, ...a.args });
          const live = !!(a.args.worktree_id || a.args.working_tree);
          const base = { base_commit: "abc123base", revision: live ? `working-tree:${a.args.worktree_id || 'local'}` : "abc123base", worktree_id: a.args.worktree_id || null, path: a.args.path, truncated: false };
          if (window.__test.slowSource && a.method === "codeindex.source") await new Promise((r) => setTimeout(r, 400));
          if (a.method === "codeindex.changes") return { ...base, files: live ? [
            { path: "src/review.py", status: "M", added: 1, removed: 1 },
            { path: "src/new.py", status: "?", added: 2, removed: 0 },
            { path: "src/deleted.py", status: "D", added: 0, removed: 3 },
            { path: "image.bin", status: "M", added: null, removed: null },
          ] : [], note: live ? "" : "Base commit has no working-tree changes." };
          const deleted = a.args.path === "src/deleted.py";
          const binary = a.args.path === "image.bin";
          if (a.method === "codeindex.source") return { ...base, exists: !deleted, binary, language: "python", text: deleted || binary ? "" : `# ${base.revision}\n\ndef review():\n    return ${live ? 42 : 1}\n`, note: deleted ? "File was deleted in this worktree." : binary ? "Binary file." : "" };
          const delta = a.args.render === "delta" && live && !binary ? { delta: `\x1b[1;38;2;255;255;255m${a.args.path}\x1b[0m\n\x1b[38;2;143;184;255m\u2022 \x1b[0m\x1b[38;2;143;184;255m@@ -3,2 +3,2 @@\x1b[0m def review():\n\x1b[48;2;60;20;28m-    return 1\x1b[0m\n\x1b[48;2;20;60;32m+    return \x1b[48;2;30;110;50m42\x1b[0m\n`, delta_truncated: false } : {};
          return { ...base, ...delta, ...(a.args.render === "delta" && window.__test.deltaMissing ? { delta: null, delta_notice: "Delta is not installed on the login PATH. Showing native diff." } : {}), ...(delta.delta && window.__test.deltaTruncated ? { delta_truncated: true } : {}), binary, patch: !live || binary ? "" : `diff --git a/${a.args.path} b/${a.args.path}\n--- a/${a.args.path}\n+++ b/${a.args.path}\n@@ -3,2 +3,2 @@\n def review():\n-    return 1\n+    return 42\n`, note: binary ? "Binary files differ." : !live ? "No changes in base commit view." : "" };
        }
        if (["agents.cancel", "agents.stop"].includes(a.method) && window.__test.failCancel) throw 'Cancellation unavailable';
        if (a.method === "agents.shell" && window.__test.holdShell) {
          await new Promise((resolve) => { window.__test.releaseShell = resolve; });
        }
        if (a.method === "agents.send") {
          window.__test.sends.push(a.args);
          await new Promise((resolve) => { window.__test.releaseSend = resolve; });
          if (window.__test.mode === "reject") throw 'HAL 409 Conflict: {"type":"busy","message":"session is busy"}';
          return {};
        }
        if (a.method === "agents.queue_list") return structuredClone(window.__test.queued ?? []);
        if (a.method === "agents.queue_add") {
          const t = window.__test;
          if (t.rejectQueue) throw "Fixture queue unavailable";
          (t.queued ??= []).push({ ...structuredClone(a.args), id: t.queued.length + 1 });
          return {};
        }
        if (a.method === "agents.permission") {
          window.__permissionCalls.push(a.args);
          queueMicrotask(() => {
            const event = { type: "permission.resolved", seq: permissionSeq++, request_id: a.args.request_id, decision: a.args.decision };
            for (const [id, topic] of listeners) {
              if (topic === "agents:events") window[`_${id}`]?.({ event: topic, id, payload: { id: a.args.id, events: [event] } });
            }
          });
        }
        if (a.method === "agents.pending_permissions") {
          const resolved = new Set(window.__permissionCalls.map(({ request_id }) => request_id));
          return { a1: (fixtures["agents.events"] ?? []).filter((event) =>
            event.type === "permission.requested" && !resolved.has(event.request_id)
          ) };
        }
        if (a.method === 'workspace.overview') {
          const id=a.args.repo_id;
          if (window.__failOverview) throw 'Fixture database unavailable';
          if (window.__holdOverview && id==='r1') await new Promise(r=>window.__resumeOverview=r);
          return {repo_id:id,path:`/fixture/${id}/same`,tasks:[{title:`task-${id}`,status:'open'}],agents:[],worktrees:[],resources:[{owner:`agent-${id}`,kind:'kind_cluster',handle:`cluster-${id}`,state:'live'}],pilot:true};
        }
        const v = fixtures[a.method];
        if (v !== undefined) return JSON.parse(JSON.stringify(v));
        if (/\.(list|tabs|names|proposals|ledger|inbox|threads|playbooks|branches|worktrees|models|grants|catalog|pending)$|repos_list/.test(a.method)) return [];
        if (/\.(set|save|send|open|navigate|show|hide|close|create|spawn)/.test(a.method)) return {};
        return {};
      }
      if (cmd === "hal") {
        if (a.path.endsWith("/cancel") && window.__test.failCancel) throw 'Cancellation unavailable';
        if (a.method === "POST" && a.path.endsWith("/messages")) {
          window.__test.sends.push(a.body);
          if (window.__test.mode === "reject") throw 'HAL 409 Conflict: {"type":"busy"}';
          const key = `hal GET ${a.path.replace(/\/messages$/, "/events")}`;
          const events = fixtures[key] ?? [];
          const seq = (events.at(-1)?.seq ?? 0) + 1;
          fixtures[key] = [...events, { type: "turn.started", seq }, ...(window.__test.chatWorking ? [{ type: "tool.started", seq: seq + 1, call_id: "chat-progress-fixture", tool: "fixture_tool", arguments: {} }] : [{ type: "assistant.completed", seq: seq + 1, text: "Accepted" }])];
          return {};
        }
        const key = `hal ${a.method} ${a.path.split("?")[0]}`;
        if (fixtures[key] !== undefined) {
          const value = JSON.parse(JSON.stringify(fixtures[key]));
          if (a.path.includes("/events")) return value.filter((e) => e.seq > Number(new URLSearchParams(a.path.split("?")[1]).get("after") ?? 0));
          return value;
        }
        return a.method === "GET" ? [] : {};
      }
      return null;
    },
  };
  if (serveOnly) {
    window.__philiumFixtureBridge = bridge;
  } else {
    window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
    window.__TAURI_INTERNALS__ = bridge;
  }
};

if (!fs.existsSync(path.join(dist, "index.html"))) throw new Error(`Run npm run build${serveOnly ? " -- --mode fixture" : ""} first`);
await new Promise((resolve, reject) => server.once("error", reject).listen(serveOnly ? Number(opt("port", 0)) : 0, "127.0.0.1", resolve));
const port = server.address().port;
if (serveOnly) {
  console.log(`Fixture preview (no browser launched): http://127.0.0.1:${port}/?screen=home&set=full`);
} else {
  await renderScreens();
}

async function renderScreens() {
const { default: puppeteer } = await import("puppeteer-core");
const problems = [];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const browser = await puppeteer.launch({ executablePath: CHROME, headless: "new", args: ["--no-sandbox"] });

async function open(fx, setName, w, h, route) {
  const page = await browser.newPage();
  await page.setViewport({ width: w, height: h, deviceScaleFactor: 1 });
  await page.evaluateOnNewDocument(`(${stub.toString()})(${JSON.stringify(fx)}, ${JSON.stringify(setName)})`);
  await page.evaluateOnNewDocument((r) => {localStorage.setItem("route", r);if(r==='board')localStorage.setItem('agents.viewMode','grid');else localStorage.removeItem('agents.viewMode');if(r==='environments')localStorage.setItem('philium.activeRepo','r1');else localStorage.removeItem('philium.activeRepo');}, route);
  page.on("pageerror", (e) => { problems.push(`${setName} ${route} pageerror: ${e.message}`); });
  page.on("console", (m) => { if (m.type() === "error") problems.push(`${setName} ${route} console.error: ${m.text().slice(0, 200)}`); });
  await page.goto(`http://127.0.0.1:${port}/`);
  await page.waitForSelector(".sidebar");
  await sleep(fx.__delay ? 700 : 500);
  return page;
}
const clickText = (page, sel, text) => page.evaluate((s, t) => { const el = [...document.querySelectorAll(s)].find((e) => e.textContent.trim().includes(t)); el?.click(); return !!el; }, sel, text);

for (const setName of sets) {
  const fx = SETS[setName];
  for (const [w, h] of (only.length === 1 && ['review','home'].includes(only[0]) ? [...SIZES,[800,600]] : SIZES)) {
    const dir = path.join(out, `${setName}-${w}x${h}`);
    fs.mkdirSync(dir, { recursive: true });
    const shot = async (page, name) => { await page.screenshot({ path: path.join(dir, `${name}.png`) }); console.log("shot", setName, w, name); };
    for (const s of SCREENS) {
      if (only.length && !only.includes(s)) continue;
      const page = await open(fx, setName, w, h, s);
      await sleep(setName === "slow" ? 300 : 0);
      await shot(page, s);
      const bad = await page.evaluate(() => {
        const out = [];
        const t = document.querySelector(".main")?.innerText ?? "";
        for (const w of ["undefined", "NaN", "[object Object]", "null"]) { const mm = t.match(new RegExp(`.{0,30}(^|[^\\w])${w.replace(/[\[\]]/g, "\\$&")}([^\\w]|$).{0,30}`)); if (mm) out.push("text contains " + w + " near: " + JSON.stringify(mm[0])); }
        if (!t.trim()) out.push("blank screen");
        const m = document.querySelector(".main");
        if (m && m.scrollWidth > m.clientWidth + 1) out.push("horizontal overflow of main " + m.scrollWidth + ">" + m.clientWidth);
        if (document.documentElement.scrollWidth > innerWidth + 1) out.push("document horizontal overflow");
        return out;
      });
      for (const b of bad) problems.push(`${setName} ${w}x${h} ${s}: ${b}`);
      if (overlap) {
        const hits = await page.evaluate(() => {
          const main = document.querySelector(".main");
          if (!main) return [];
          // Leaf-ish things a person reads or clicks.
          const els = [...main.querySelectorAll("button, a, input, select, textarea, .badge, h1, h2, h3, label, summary, code, strong, .dot")]
            .filter((e) => {
              const r = e.getBoundingClientRect();
              if (r.width < 2 || r.height < 2) return false;
              const cs = getComputedStyle(e);
              if (cs.visibility === "hidden" || cs.opacity === "0" || cs.position === "fixed") return false;
              // A label that wraps its control is a container, not a leaf.
              if (e.tagName === "LABEL" && e.querySelector("input, select, textarea, button, details")) return false;
              return !e.closest("[aria-hidden='true'], .toast, .modal, dialog, .tooltip, canvas, svg, .xterm, .board-drawer, .ws-diff, pre");
            });
          const label = (e) => `${e.tagName.toLowerCase()}${e.className && typeof e.className === "string" ? "." + e.className.trim().split(/\s+/)[0] : ""} "${(e.innerText || e.value || e.getAttribute("aria-label") || "").trim().slice(0, 24)}"`;
          const out = [];
          for (let i = 0; i < els.length && out.length < 6; i++) {
            const a = els[i], ra = a.getBoundingClientRect();
            for (let j = i + 1; j < els.length; j++) {
              const b = els[j];
              if (a.contains(b) || b.contains(a)) continue;
              const rb = b.getBoundingClientRect();
              const x = Math.min(ra.right, rb.right) - Math.max(ra.left, rb.left);
              const y = Math.min(ra.bottom, rb.bottom) - Math.max(ra.top, rb.top);
              // Tolerate shared borders and sub-pixel touches.
              if (x <= 3 || y <= 3) continue;
              // Content scrolling under a sticky header is intended, not a layout collision.
              const sticky = (el) => { for (let n = el; n && n !== main; n = n.parentElement) if (getComputedStyle(n).position === "sticky") return n; return null; };
              if (sticky(a) !== sticky(b)) continue;
              // Only count it when both are actually painted at the shared spot (not clipped or scrolled away).
              let cx = Math.max(ra.left, rb.left) + x / 2, cy = Math.max(ra.top, rb.top) + y / 2;
              if (cx < 0 || cy < 0 || cx > innerWidth || cy > innerHeight) {
                b.scrollIntoView({ block: "center", inline: "center" });
                const r1 = a.getBoundingClientRect(), r2 = b.getBoundingClientRect();
                cx = (Math.max(r1.left, r2.left) + Math.min(r1.right, r2.right)) / 2;
                cy = (Math.max(r1.top, r2.top) + Math.min(r1.bottom, r2.bottom)) / 2;
              }
              const stack = document.elementsFromPoint(cx, cy);
              const painted = (el) => stack.some((n) => n === el || el.contains(n));
              if (painted(a) && painted(b)) { out.push(`overlap ${label(a)} × ${label(b)} (${Math.round(x)}x${Math.round(y)}px)`); break; }
            }
          }
          return out;
        });
        for (const b of hits) problems.push(`${setName} ${w}x${h} ${s}: ${b}`);
      }
      if (s === "stats" && setName === "populated") {
        try {
          await page.waitForFunction(() => {
            const card = (name) => document.querySelector(`article[aria-label="${name} usage"]`)?.textContent ?? "";
            const models = document.querySelector('table[aria-label="Models"]')?.textContent ?? "";
            return card("Claude").includes("5-hour window") && /Resets in \d/.test(card("Claude"))
              && card("ChatGPT").includes("35% used") && card("ChatGPT").includes("Banked resets")
              && !document.querySelector('table[aria-label="Provider usage"]')
              && models.includes("On plan") && !models.includes("$0.000")
              && document.querySelector('.st-activity .segmented');
          }, { timeout: 3000 });
        } catch (e) { problems.push(`${w} Stats live account usage and activity: ${e.message}`); }
      }
      if(s==='environments' && setName==='populated') {
        try {
          await clickText(page,'button','Containers'); await page.waitForSelector('select option[value="alpha"]');
          const sel='select:has(option[value="alpha"])'; await page.select(sel,'alpha');
          await page.waitForSelector('[aria-label="Runtime inventory"] summary'); await page.click('[aria-label="Runtime inventory"] summary');
          await clickText(page,'button','Logs'); await page.waitForFunction(()=>document.querySelector('aside pre')?.textContent==='alpha fixture log');
          await page.evaluate(()=>window.__test.holdLogs=true);await page.click('aside[aria-label="Container logs"] .btn');await page.waitForFunction(()=>!!window.__test.releaseLogs);
          await page.select(sel,'beta');await page.evaluate(()=>window.__test.releaseLogs());await page.waitForFunction(()=>document.querySelector('[aria-label="Runtime inventory"]')?.innerText.includes('beta'));
          if(await page.$('aside[aria-label="Container logs"]'))throw Error('Stale peer logs remained visible');
          await clickText(page,'button','Task sandboxes');if(await page.$('[aria-label="Runtime inventory"]')) throw Error('Machine inventory leaked into checkout');
          await clickText(page,'button','New task sandbox');await page.waitForSelector('fieldset select option[value="t1"]');await page.select('fieldset select:has(option[value="t1"])','t1');await page.evaluate(()=>{const s=[...document.querySelectorAll('fieldset select')].find(x=>[...x.options].some(o=>o.value==='alpha'));s.value='alpha';s.dispatchEvent(new Event('change',{bubbles:true}));});await page.type('fieldset textarea','echo marker');
          await clickText(page,'button','Preview sandbox');await page.waitForFunction(()=>document.body.innerText.includes('Start offline sandbox')&&!window.__test.managed);await clickText(page,'button','Start offline sandbox');await page.waitForSelector('[aria-label="Managed task sandboxes"] summary');await page.click('[aria-label="Managed task sandboxes"] summary');await clickText(page,'button','Sandbox logs');await page.waitForFunction(()=>document.body.innerText.includes('fixture marker'));
          await page.click('[aria-label="Managed task sandboxes"] .ws-actions button:nth-child(2)');await clickText(page,'button','Release sandbox');await clickText(page,'button','Keep sandbox');if(await page.evaluate(()=>window.__test.managed.state)!=='active')throw Error('Dismissed release removed sandbox');await clickText(page,'button','Release sandbox');await clickText(page,'button','Confirm release');await page.waitForFunction(()=>document.body.innerText.includes('removal verified'));
        } catch(e){problems.push(`${w} environments: ${e.message}`);}
      }
      if (setName === 'populated') {
        const live = { memory: checkMemoryLive, settings: checkMcpLive, skills: checkSkillsLive, surfaces: checkSurfacesLive }[s];
        if (live) { try { await live(page); } catch (e) { problems.push(`${w} ${s} live: ${e.message}`); } }
      }
      // The setup card only shows while setup is incomplete, which is the empty set.
      if (setName === 'empty' && s === 'home') {
        try { await checkHomeSetupLive(page); await checkHomeSetupBackground(page); } catch (e) { problems.push(`${w} home live: ${e.message}`); }
      }
      if (s === 'review' && setName === 'populated') {
        try { await checkReviewPreview(page); await page.$eval('details[aria-label="More review tools"]', d => d.scrollIntoView()); await shot(page, 'review-tools'); } catch (e) { problems.push(`${w} review: ${e.message}`); }
      }
      if (s === "agents") {
        if (setName === "populated") await page.evaluate(() => { window.__test.holdShell = true; });
        if (await clickText(page, ".list-item", "lion")) {
          await sleep(500); await shot(page, "agents-detail");
          if (setName === "populated") {
            if (!(await page.$(".composer textarea"))) problems.push(`${w} delayed shell hid conversation`);
            await page.evaluate(() => { window.__test.holdShell = false; window.__test.releaseShell?.(); });
            const errors = await page.evaluate(async () => {
              const errors = [];
              const cards = [...document.querySelectorAll(".agent-approvals .perm")];
              if (cards.length !== 3) return [`expected three browser permission cards, got ${cards.length}`];
              if (!cards[0].innerText.includes("https://example.com/permission-test")) errors.push("browser target URL missing");
              for (const [i, label] of ["Allow once", "Deny", "Allow for session"].entries()) {
                if (!cards[i].innerText.includes("Browser permission")) errors.push("browser permission title missing");
                const card = [...document.querySelectorAll(".agent-approvals .perm")][0];
                const button = [...(card?.querySelectorAll("button") ?? [])].find((b) => b.textContent.trim() === label);
                if (!button) errors.push(`missing ${label}`);
                else button.click();
                for (let retry = 0; retry < 50 && document.querySelectorAll(".agent-approvals .perm").length > 2 - i; retry++) {
                  await new Promise((resolve) => setTimeout(resolve, 20));
                }
              }
              await new Promise((r) => setTimeout(r, 50));
              const calls = window.__permissionCalls;
              const expected = [["approve", "once"], ["deny", undefined], ["approve", "session"]];
              if (calls.length !== 3) errors.push(`expected three decisions, got ${calls.length}`);
              expected.forEach(([decision, scope], i) => {
                const c = calls[i];
                if (!c || c.id !== "a1" || c.request_id !== `browser-perm-${i}` || c.decision !== decision || c.scope !== scope) errors.push(`wrong approval payload ${i}`);
              });
              const resolved = [...document.querySelectorAll(".perm.done")];
              if (resolved.length !== 3 || resolved.some((c) => c.querySelector("button"))) errors.push("resolved permission controls remain actionable");
              return errors;
            });
            errors.forEach((e) => problems.push(`${w} browser approval: ${e}`));
            await shot(page, "agents-permissions-resolved");
            const tpsErrors = await checkLiveTps(page);
            for (const error of tpsErrors) problems.push(`${w} live TPS: ${error}`);
            if (!tpsErrors.length) console.log(`pass ${w} live TPS`);
            for (const error of await checkEffortProgress(page, shot)) problems.push(`${w} effort/progress: ${error}`);
            for (const error of await checkAgentMessaging(page)) problems.push(`${w} messaging: ${error}`);
            await shot(page, "agents-messaging-checked");
            for (const error of await checkStoppedHistory(page, shot)) problems.push(`${w} stopped history: ${error}`);
          }
        } else if (setName === "populated") problems.push(`${w} browser approval: agent detail did not open`);
        if (await clickText(page, "button", "New agent")) { await sleep(300); await shot(page, "modal-new-agent"); }
      }
      if (s === "code" && setName === "populated") {
        for (const error of await checkCodeGraph(page, shot)) problems.push(`${w} code review: ${error}`);
      }
      if (s === "repos" && setName === "populated") {
        try {
          const chooseRepo = async (i) => page.evaluate(index => document.querySelectorAll(".ws-repo")[index].click(), i);
          const picker = 'select[aria-label="GitHub account"]';
          const connect = async login => {
            await page.waitForFunction(sel => !document.querySelector(sel)?.disabled && document.querySelector(sel)?.options.length === 3, { timeout: 4000 }, picker);
            await page.select(picker, login);
            if (!await clickText(page, "button", "Connect GitHub")) throw new Error("Account connect button not found");
            await page.waitForFunction(name => document.querySelector('[aria-label="GitHub connection"] strong')?.textContent === name, { timeout: 4000 }, login);
          };
          await chooseRepo(0); await connect("work-account");
          await chooseRepo(1); await connect("personal-account");
          await chooseRepo(0);
          await page.waitForFunction(() => document.querySelector('[aria-label="GitHub connection"] strong')?.textContent === "work-account", { timeout: 4000 });
        } catch (e) { problems.push(`${w} GitHub repository accounts: ${e.message}`); }
      }
      if (s === "providers") {
        if (setName === "empty") {
          try {
            await page.evaluate(() => {
              Object.defineProperty(navigator, "clipboard", { value: { writeText: async (text) => {
                if (window.__test.denyCopy) throw new Error("Clipboard denied");
                window.__test.copiedCode = text;
              } } });
            });
            if (!await clickText(page, "button", "Sign in with ChatGPT")) throw new Error("ChatGPT sign-in is missing");
            await page.waitForFunction(() => document.body.innerText.includes("TEST-CODE"), { timeout: 4000 });
            if (!await clickText(page, "button", "Copy code")) throw new Error("Copy button is missing");
            await page.waitForFunction(() => window.__test.copiedCode === "TEST-CODE" && document.body.innerText.includes("Code copied"), { timeout: 4000 });
            await page.evaluate(() => { window.__test.denyCopy = true; });
            await clickText(page, "button", "Copy code");
            await page.waitForFunction(() => document.body.innerText.includes("Could not copy the code"), { timeout: 4000 });
            await clickText(page, "button", "Cancel");
            await page.waitForFunction(() => !document.body.innerText.includes("TEST-CODE"), { timeout: 4000 });
          } catch (e) { problems.push(`${w} ChatGPT code copy: ${e.message}`); }
        }
        if (await clickText(page, "button", "Add provider")) { await sleep(300); await shot(page, "modal-add-provider"); }
      }
      if (s === "chat" && setName === "populated") {
        if (await clickText(page, ".list-item", "Gateway retry")) {
          await sleep(600); await shot(page, "chat-conversation");
          for (const error of await checkChatMessaging(page)) problems.push(`${w} chat messaging: ${error}`);
        }
      }
      if (s === "board" && setName === "populated") {
        try {await clickText(page,'.board-task-title','Refactor worktree');await page.waitForSelector('.board-drawer details summary');await page.click('.board-drawer summary');await clickText(page,'.board-drawer button','Sandbox logs');await page.waitForFunction(()=>document.querySelector('.board-drawer pre')?.textContent==='board task fixture output');await shot(page,'board-detail');await clickText(page,'.board-drawer button','Open agent');await page.waitForFunction(()=>!document.querySelector('.board-drawer')&&document.querySelector('.agent-head .agent-chip')?.textContent==='lion'&&localStorage.getItem('agents.viewMode')==='grid',{timeout:4000});}catch(e){problems.push(`${w} board inspection: ${e.message} ${await page.evaluate(()=>[localStorage.getItem('route'),document.querySelector('.main')?.innerText.slice(0,420),document.querySelector('.toast')?.textContent].join(' '))}`);}
      }
      if (s === "agents" || s === "chat") {
        await page.evaluate((s) => window.__philiumGo(s, s === "agents" ? { id: "deleted-id" } : { session: "deleted-id" }), s);
        await sleep(600); await shot(page, `${s}-stale-id`);
        const t = await page.evaluate(() => document.querySelector(".main")?.innerText ?? "");
        if (setName === "populated" && !/not found/i.test(t)) problems.push(`${setName} ${w}x${h} ${s}: stale id shows no not-found state`);
      }
      if (s === "home") {
        if (setName==='populated') {
          const picker='select[aria-label="Active workspace repository"]';
          await page.evaluate(()=>window.__holdOverview=true);
          await page.select(picker,'r1'); await page.waitForFunction(()=>!!window.__resumeOverview);
          await page.select(picker,'r3'); await page.waitForFunction(()=>document.querySelector('.checkout-home')?.innerText.includes('cluster-r3'));
          await page.evaluate(()=>window.__resumeOverview()); await sleep(80);
          const info=await page.$eval('.checkout-home',el=>el.innerText);
          if (info.includes('cluster-r1') || !info.includes('task-r3') || !info.includes('agent-r3')) problems.push(`home ${w}: checkout scope or resource attribution`);
          await page.evaluate(()=>window.__failOverview=true); await clickText(page,'button','Refresh');
          await page.waitForSelector('[role="alert"]');
          if (await page.$('.checkout-home')) problems.push(`home ${w}: stale records after error`);
          await page.evaluate(()=>window.__failOverview=false); await clickText(page,'button','Refresh'); await page.waitForSelector('.checkout-home');
          await shot(page,'selected-checkout'); await page.select(picker,'');
        }
        if (await clickText(page, "button", "Improve Philium")) { await sleep(400); await shot(page, "modal-improve"); }
        await page.keyboard.press("Escape");
        await page.keyboard.down("Meta"); await page.keyboard.press("k"); await page.keyboard.up("Meta");
        await sleep(300); await shot(page, "modal-palette");
      }
      await page.close();
    }
  }
}
await browser.close();
if (problems.length) { console.log("\nPROBLEMS (" + problems.length + ")"); for (const p of [...new Set(problems)]) console.log(" - " + p); process.exitCode = 1; } else console.log("\nno problems");
server.close();
}
