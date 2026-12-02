// FULL: an exhaustive, lived-in workspace for the interactive preview
// (node render.mjs --serve, ?set=full). Deterministic fictional data only.
import { Buffer } from "node:buffer";
import { POPULATED } from "./fixtures.js";
import { SHOWCASE, SHOWCASE_EVENTS } from "./showcase-fixtures.js";

const now = Date.now();
const min = 60000, hr = 3600000, day = 86400000;
const HOME = "/Users/dev/Philium";
let seed = 11;
const rnd = () => ((seed = Math.imul(seed ^ (seed >>> 15), 2246822507) + 0x6d2b79f5 | 0) >>> 0) / 4294967296;
const pick = (xs) => xs[Math.floor(rnd() * xs.length)];
const tev = (seq, type, o) => ({ seq, type, ...o });

// ---- providers & models ----
const provs = [
  { id: "claude", name: "Claude", kind: "claude_oauth", signed_in: true, trusted: true, enabled: true, guard: "redact", model_count: 7, account: { email: "you@example.com", plan: "Max" }, models_cached_at: now },
  { id: "chatgpt", name: "ChatGPT", kind: "chatgpt_oauth", signed_in: true, trusted: true, enabled: true, guard: "redact", model_count: 6, account: { email: "you@example.com", plan: "Pro" }, models_cached_at: now },
  { id: "google", name: "Google Antigravity", kind: "antigravity_oauth", signed_in: true, trusted: true, enabled: true, guard: "redact", model_count: 4, account: { email: "you@example.com", plan: "Ultra" }, models_cached_at: now },
  { id: "openrouter", name: "OpenRouter", kind: "openai_chat", base_url: "https://openrouter.ai/api/v1", has_key: true, trusted: false, enabled: true, guard: "strict", model_count: 312, models_cached_at: now },
  { id: "anthropic-api", name: "Anthropic API", kind: "anthropic", base_url: "https://api.anthropic.com/v1", has_key: true, trusted: true, enabled: true, guard: "redact", model_count: 7, models_cached_at: now },
  { id: "groq", name: "Groq", kind: "openai_chat", base_url: "https://api.groq.com/openai/v1", has_key: true, trusted: false, enabled: false, guard: "strict", model_count: 18, models_cached_at: now - 3 * day },
  { id: "local", name: "Local Ollama", kind: "openai_chat", base_url: "http://127.0.0.1:11434/v1", has_key: false, trusted: false, enabled: true, guard: "strict", model_count: 5, models_cached_at: now },
  { id: "lmstudio", name: "LM Studio", kind: "openai_chat", base_url: "http://127.0.0.1:1234/v1", has_key: false, trusted: false, enabled: true, guard: "strict", model_count: 0, models_error: "connection refused" },
];
const M = (provider_id, model_id, display, extra = {}) => ({
  provider_id, provider_name: provs.find((p) => p.id === provider_id).name, model_id, ref: `${provider_id}/${model_id}`, display, enabled: 1, context_window: 200000, ...extra,
});
const effort = [{ value: "low", label: "Fast" }, { value: "default", label: "Default" }, { value: "high", label: "Deep" }];
const models = [
  M("claude", "claude-opus-5-5", "Opus 5.5", { effort_details: effort, price_in: 15, price_out: 75 }),
  M("claude", "claude-sonnet-5-5", "Sonnet 5.5", { effort_details: effort, price_in: 3, price_out: 15 }),
  M("claude", "claude-haiku-5-5", "Haiku 5.5", { price_in: 1, price_out: 5 }),
  M("chatgpt", "gpt-6.1", "GPT 6.1", { effort_details: effort, context_window: 400000, price_in: 5, price_out: 20 }),
  M("chatgpt", "gpt-6.1-sol", "GPT 6.1 Sol", { effort_details: effort, context_window: 400000 }),
  M("chatgpt", "gpt-6-luna", "GPT 6 Luna", { context_window: 400000 }),
  M("google", "gemini-3.8-pro", "Gemini 3.8 Pro", { context_window: 1000000 }),
  M("google", "gemini-3.8-flash", "Gemini 3.8 Flash", { context_window: 1000000 }),
  M("openrouter", "deepseek-v4", "DeepSeek V4", { trust: "untrusted", price_in: 0.3, price_out: 1.1 }),
  M("openrouter", "kimi-k3", "Kimi K3", { trust: "untrusted", price_in: 0.6, price_out: 2.5 }),
  M("openrouter", "glm-5", "GLM 5", { trust: "untrusted", enabled: 0 }),
  M("anthropic-api", "claude-opus-5-5", "Opus 5.5 (API)", { price_in: 15, price_out: 75 }),
  M("local", "qwen3-coder", "Qwen3 Coder", { trust: "untrusted", context_window: 131072 }),
  M("local", "llama-5-70b", "Llama 5 70B", { trust: "untrusted", context_window: 131072 }),
  M("local", "devstral-2", "Devstral 2", { trust: "untrusted", enabled: 0 }),
];
const modelRefs = models.filter((m) => m.enabled).map((m) => m.ref);

// ---- repos & worktrees ----
const repoNames = ["web", "api", "mobile", "infra", "design-system", "billing", "search", "docs", "data-pipeline", "philium"];
const repos = repoNames.map((name, i) => ({
  id: `r${i + 1}`, name, path: `${HOME}/repos/acme/${name}`, default_branch: "main", branch: "main",
  dirty: i % 3 === 1, dirty_count: i % 3 === 1 ? 2 + i : 0, dirty_files: i % 3 === 1 ? [" M package.json", "?? scratch.md"] : [],
  worktree_count: 0, remote_url: `git@github.com:acme/${name}.git`,
}));

// ---- agents ----
const names = ["lion", "otter", "heron", "wren", "ibis", "crane", "fox", "moth", "badger", "newt", "kite", "lynx", "orca", "puffin", "raven", "stoat", "tapir", "vole", "yak", "zebu",
  "egret", "finch", "gecko", "hare", "jay", "koala", "lemur", "marten", "narwhal", "ocelot", "panda", "quail", "robin", "seal", "tern", "urchin", "viper", "walrus", "xerus", "bison",
  "cobra", "dingo", "eland", "ferret", "gibbon", "hyena", "impala", "jackal", "kudu", "llama", "mink", "nene", "oryx", "pika"];
const briefs = [
  "Add rate limiting to checkout API", "Migrate pricing page to server components", "Write load tests for /api/checkout", "Triage flaky e2e suite",
  "Generate OpenAPI client", "Dark mode tokens", "Upgrade to Node 24 in CI", "Fix cart badge overflow on mobile", "Cache product images at the edge",
  "Typo tolerant search", "Audit third-party scripts", "Split billing webhooks into a queue", "Port invoices to the new PDF renderer",
  "Terraform: move staging to the new VPC", "Add OpenTelemetry spans to the API", "Remove the legacy feature-flag client", "Paginate the admin user list",
  "Accessibility pass on the settings pages", "Speed up cold start of the mobile app", "Backfill search index for archived orders", "Write docs for the webhook retries",
  "Replace moment with Temporal", "Reduce Docker image size", "Investigate p95 latency spike on /search", "Refactor the auth middleware",
  "Add SSO for enterprise accounts", "Nightly data export to S3", "Stabilise the Android release build", "Lint rule for unused exports", "Design system: new Button sizes",
];
const states = ["running", "running", "running", "waiting", "idle", "running", "failed", "stopped", "done", "running", "idle", "waiting"];
const warnKinds = [
  { kind: "clash", severity: "high", text: "Edits overlap with another agent in src/api/checkout/route.ts" },
  { kind: "kv_cache", severity: "low", text: "Prompt cache went cold after 7 minutes idle" },
  { kind: "rate_limit", severity: "med", text: "Provider returned 429. Retrying in 40s" },
  { kind: "guard", severity: "med", text: "An API key was redacted from a prompt" },
];
const agents = [];
const coordinators = [];
names.forEach((name, i) => {
  const repo = repos[i % repos.length];
  const role = i % 9 === 0 ? "orchestrator" : i % 7 === 3 ? "reviewer" : "worker";
  const state = role === "orchestrator" ? (i === 45 ? "done" : "running") : states[i % states.length];
  const parent = role === "worker" ? coordinators.find((c) => c.repo_id === repo.id) ?? (i % 4 === 1 ? coordinators.at(-1) : null) : null;
  const model_ref = role === "orchestrator" ? "claude/claude-opus-5-5" : pick(modelRefs);
  const a = {
    id: `a${i + 1}`, name, state, live: ["running", "waiting", "idle"].includes(state), strict: model_ref.startsWith("local/") || model_ref.startsWith("openrouter/") || i % 13 === 5,
    role, model_ref, repo_id: repo.id, repo_name: repo.name, branch: `agent/${name}`, worktree_id: `w${i + 1}`, cwd: `${HOME}/worktrees/${name}`,
    title: briefs[i % briefs.length], task_title: briefs[i % briefs.length], task_id: `t${i + 1}`,
    created_at: now - (i * 37 + 5) * min, last_active_at: now - (i % 11) * 3 * min,
    parent_id: parent?.id ?? null, parent_name: parent?.name ?? null,
    effort: pick(["low", "default", "high"]), memory_count: i % 5, has_working_note: i % 4 === 0,
    warnings: state === "waiting" ? [{ kind: "waiting", severity: "med", text: "Waiting for your approval" }] : i % 6 === 2 ? [warnKinds[i % warnKinds.length]] : i % 17 === 4 ? warnKinds.slice(0, 3) : [],
    kv: { hit: +(0.4 + rnd() * 0.55).toFixed(2), warm: rnd() > 0.2 },
    rate_limited: i % 23 === 7,
    error: state === "failed" ? pick(["Process exited with code 1 after 3 retries", "HAL 502: upstream connection reset", "Context window exceeded (412k > 400k)"]) : null,
    route_reason: i % 8 === 2 ? "Claude at 92%, used ChatGPT" : i % 11 === 6 ? "Explore job: fast model" : null,
    port_base: 42000 + i * 10,
  };
  if (role === "orchestrator") coordinators.push(a);
  agents.push(a);
});
for (const a of agents) {
  const kids = agents.filter((k) => k.parent_id === a.id);
  a.children = kids.map((k) => ({ id: k.id, name: k.name, state: k.state, role: k.role }));
  a.children_count = kids.length;
}
for (const r of repos) r.worktree_count = agents.filter((a) => a.repo_id === r.id && a.live).length;

const worktrees = agents.filter((a) => a.state !== "done").map((a, i) => ({
  id: a.worktree_id, repo_id: a.repo_id, agent_id: a.id, branch: a.branch, path: a.cwd, agent_name: a.name, created_at: a.created_at, state: "active",
  status: { unsaved: i % 3 === 0, dirty_files: i % 3 === 0 ? ["src/index.ts", "src/lib/util.ts", "README.md"].slice(0, 1 + (i % 3)) : [], ahead: i % 5, behind: i % 4 === 3 ? 2 : 0, unpushed_commits: i % 5, unmerged_commits: i % 5 },
}));

// ---- per-agent transcripts ----
const tools = [
  ["mcp_philium_shell_run", (a) => ({ command: pick(["pnpm vitest run", "cargo test -q", "rg -n TODO src", "git status -s", "pnpm lint", "terraform plan -out=plan.tfplan"]) }), "ok"],
  ["read", () => ({ file_path: pick(["src/api/route.ts", "src/lib/redis.ts", "package.json", "infra/main.tf", "src/components/Button.tsx"]) }), "120 lines"],
  ["edit", () => ({ file_path: pick(["src/api/route.ts", "src/lib/auth.ts", "src/components/Cart.tsx"]) }), "1 edit applied"],
  ["mcp_philium_browser_open", () => ({ url: "http://localhost:3000/checkout" }), "opened"],
];
const transcript = (a) => {
  let seq = 1;
  const ev = [tev(seq++, "message.created", { role: "user", content: `${a.title}. Keep the change small, add tests, and tell me what you verified.` })];
  const turns = 2 + (a.name.length % 4);
  for (let t = 0; t < turns; t++) {
    ev.push(tev(seq++, "model.delta", { delta: pick([
      "Let me look at how this is wired today before changing anything.",
      "Found it. The handler reads config on every request, so I'll hoist it and add a test.",
      "Running the focused tests to confirm the fix.",
      "That passes. Checking the neighbouring callers so nothing else regresses.",
    ]) }));
    ev.push(tev(seq++, "model.finished", { usage: {} }));
    const [tool, args, result] = pick(tools);
    const call = `c${t}`;
    ev.push(tev(seq++, "tool.started", { call_id: call, tool, arguments: args(a) }));
    if (tool === "mcp_philium_shell_run") ev.push(tev(seq++, "tool.output", { call_id: call, data: " ✓ src/lib/util.test.ts (8 tests) 41ms\n ✓ src/api/route.test.ts (5 tests) 310ms\n\n Tests  13 passed (13)\n" }));
    const ok = !(a.state === "failed" && t === turns - 1);
    ev.push(tev(seq++, "tool.finished", { call_id: call, ok, duration_ms: 200 + t * 900, result: ok ? result : "exit 1" }));
    if (tool === "edit") ev.push(tev(seq++, "file.changed", { path: args().file_path, diff: "@@ -12,4 +12,6 @@\n const cfg = loadConfig();\n-export function handler(req) {\n+export function handler(req, { cfg } = defaults) {\n+  if (!cfg.enabled) return notFound();\n   return respond(req);\n }" }));
  }
  if (a.state === "waiting") {
    ev.push(tev(seq++, "tool.started", { call_id: "perm", tool: "mcp_philium_shell_run", arguments: { command: "git push origin " + a.branch } }));
    ev.push(tev(seq++, "permission.requested", { request_id: `perm-${a.id}`, call_id: "perm", action: "shell", resource: "git push origin " + a.branch }));
  } else if (a.state === "failed") {
    ev.push(tev(seq++, "error", { message: a.error }));
  } else {
    ev.push(tev(seq++, "model.delta", { delta: `Done. **${a.title}**\n\n- Changed 3 files, added 2 tests\n- \`pnpm vitest run\` passes (13 tests)\n- No public API changes` }));
    ev.push(tev(seq++, "model.finished", { usage: {} }));
    ev.push(tev(seq++, "assistant.completed", { text: "" }));
  }
  return ev;
};
const perAgent = {};
for (const a of agents) {
  perAgent[`agents.get:${a.id}`] = a;
  perAgent[`agents.events:${a.id}`] = a.id === "a1" ? SHOWCASE_EVENTS : transcript(a);
}

// ---- board ----
const taskStatus = (a) => (a.state === "done" ? "done" : a.state === "failed" ? "open" : a.role === "reviewer" ? "in_review" : "claimed");
const tasks = agents.map((a, i) => ({
  id: `t${i + 1}`, title: a.title + (i >= briefs.length ? ` (${a.repo_name})` : ""), status: taskStatus(a), priority: 1 + (i % 3), owner: a.name, owner_agent_id: a.id,
  repo_id: a.repo_id, depends_on: i % 7 === 3 ? [`t${i}`] : [], blocked: i % 7 === 3 && agents[i - 1]?.state !== "done", detail: `${a.title}.\n\nAcceptance: tests pass, no new lint warnings, docs updated.`,
  created_at: a.created_at,
}));
for (let i = 0; i < 24; i++) tasks.push({
  id: `tb${i}`, title: pick(["Investigate", "Fix", "Document", "Benchmark", "Remove", "Add tests for"]) + " " + pick(["webhook retries", "session expiry", "image CDN", "search ranking", "CSV export", "audit log", "feature flags", "rate limiter"]) + ` #${i + 1}`,
  status: i % 6 === 5 ? "cancelled" : i % 4 === 3 ? "done" : "open", priority: 1 + (i % 3), owner: null, depends_on: [], repo_id: repos[i % repos.length].id, detail: "Backlog item.", created_at: now - i * hr,
});
const mail = agents.slice(0, 30).map((a, i) => ({
  id: i + 1, from_agent: a.name, to_target: i % 3 === 0 ? "all" : "you", body: pick([
    `Task ${a.task_id}: ready for review, 2 files changed.`, `Task ${a.task_id}: blocked on credentials for staging.`, `Heads up: I touched src/lib/auth.ts, rebase before editing.`,
    `Task ${a.task_id}: tests green, pushing branch.`, "Can someone own the flaky cart drawer test?",
  ]), created_at: now - i * 7 * min, guard_findings: i % 9 === 4 ? 1 : 0,
}));

// ---- terminals ----
const terms = agents.filter((a) => a.live).slice(0, 18).flatMap((a, i) => [
  { id: `term${i * 2}`, title: `${a.name} shell`, agent_id: a.id, agent: a.name, state: "running", cmd: "zsh", cwd: a.cwd, created_at: a.created_at, workspace_id: a.repo_id },
  ...(i % 2 ? [] : [{ id: `term${i * 2 + 1}`, title: `${a.name}: ${pick(["pnpm dev", "pnpm test --watch", "cargo watch -x test", "docker compose up"])}`, agent_id: a.id, agent: a.name, state: i % 6 === 4 ? "exited" : "running", exit_code: i % 6 === 4 ? 1 : undefined, cmd: "pnpm dev", cwd: a.cwd, created_at: a.created_at + min, workspace_id: a.repo_id }]),
]);

// ---- activity & stats ----
const rows = Array.from({ length: 400 }, (_, i) => {
  const a = agents[i % agents.length];
  const [provider, model] = a.model_ref.split("/");
  const tin = 4000 + Math.floor(rnd() * 60000), tout = 200 + Math.floor(rnd() * 6000);
  return {
    id: 10000 - i, ts: now - i * 23000, started_ms: now - i * 23000, agent: i % 19 === 0 ? "" : a.name, provider, model,
    status: i % 41 === 5 ? 500 : i % 53 === 7 ? 429 : 200, ttft_ms: 180 + Math.floor(rnd() * 1800), duration_ms: 800 + Math.floor(rnd() * 20000), avg_tps: 30 + Math.floor(rnd() * 70),
    input_tokens: tin, output_tokens: tout, tokens_in: tin, tokens_out: tout, cost: provider === "openrouter" ? +(tin * 3e-7 + tout * 1.1e-6).toFixed(4) : provider === "local" ? null : 0,
    guard: i % 29 === 0 ? "redacted" : "", guard_actions: i % 29 === 0 ? 1 : 0,
  };
});
const statRow = (name, i, extra = {}) => ({ id: name, name, agent: name, provider: name, provider_id: name, model: name, requests: 900 - i * 31, tokens_in: 4.8e6 - i * 1.5e5, tokens_out: 7.1e5 - i * 2e4, input_tokens: 4.8e6 - i * 1.5e5, output_tokens: 7.1e5 - i * 2e4, cost: +(24 - i * 0.7).toFixed(2), avg_ttft_ms: 380 + i * 23, avg_tps: 72 - i, error_rate: (i % 5) * 0.004, guard_actions: i % 4, ...extra });
const points = Array.from({ length: 24 * 7 }, (_, i) => {
  const h = i % 24, busy = h > 8 && h < 20;
  return { t: now - (168 - i) * hr, ts: now - (168 - i) * hr, requests: 20 + (busy ? 80 : 6) + Math.floor(rnd() * 40), tokens_in: 1e5 + (busy ? 6e5 : 4e4) * rnd(), tokens_out: 2e4 + (busy ? 9e4 : 5e3) * rnd(), cost: +((busy ? 2.2 : 0.3) * rnd()).toFixed(2) };
});
const insightsModels = models.filter((m) => m.enabled).map((m, i) => ({
  provider_id: m.provider_id, model: m.model_id, requests: 900 - i * 55, p50_ttft_ms: 300 + i * 60, p95_ttft_ms: 1400 + i * 200, avg_tps: 80 - i * 3, cache_hit: m.provider_id === "local" ? null : +(0.75 - i * 0.04).toFixed(2),
  error_rate: (i % 4) * 0.006, cost: m.price_in && !["claude", "chatgpt", "google"].includes(m.provider_id) ? +(9 - i * 0.4).toFixed(2) : 0, included: ["claude", "chatgpt", "google"].includes(m.provider_id) ? 900 - i * 55 : 0, priced: 0, tokens_in: 4e6 - i * 2e5, tokens_out: 7e5 - i * 3e4,
}));
const insights = {
  ...POPULATED["stats.insights"],
  totals: { requests: 9842, errors: 61, tokens_in: 4.1e7, tokens_out: 6.3e6, tokens_cached: 2.7e7, cost: 186.4 },
  spend: { today: { cost: 21.42, requests: 1288, unpriced: 40, included: 1010 }, week: { cost: 186.4, requests: 9842, unpriced: 320, included: 7700 }, month: { cost: 702.9, requests: 40210, unpriced: 1400, included: 31002 } },
  models: insightsModels,
  repos: repos.map((r, i) => ({ id: r.id, name: r.name, requests: 2400 - i * 210, tokens: 9e6 - i * 7e5, cost: +(48 - i * 4).toFixed(1) })),
  agents: agents.slice(0, 25).map((a, i) => ({ id: a.name, name: a.name, requests: 600 - i * 20, tokens: 3e6 - i * 1e5, cost: +(18 - i * 0.6).toFixed(1) })),
};
const win = (name, used, resetIn, extra = {}) => ({ name, scope: "account", used_percent: used, resets_at: Math.floor(now / 1000) + resetIn, models: [], projected_full_at: null, ...extra });
const usageAccounts = {
  checked_at: now,
  accounts: [
    ...POPULATED["usage.accounts"].accounts.slice(0, 2),
    { provider_id: "google", provider_name: "Google Antigravity", kind: "antigravity_oauth", account: "y***@example.com", plan: "Ultra", enabled: true, stale: false, limit_reached: false, error: null, key_status: null,
      windows: [win("Gemini 3.8 Pro", 71, 2 * 3600, { scope: "model", models: ["gemini-3.8-pro"] }), win("Gemini Flash", 18, 2 * 3600, { scope: "model", models: ["gemini-3.8-flash"] })], banked_resets: null, details: [], last_used_ms: now - 2 * min, fetched_at: now - 9000 },
    ...POPULATED["usage.accounts"].accounts.slice(2),
  ],
};

// ---- memory, skills, mcp, misc ----
const memCats = ["convention", "fact", "procedure", "gotcha", "preference", "correction"];
const memTexts = [
  "Route handlers live in src/api/**/route.ts and return NextResponse.json.", "Use the shared Redis client from src/lib/redis.ts.", "Unit tests: pnpm vitest run. E2E: pnpm e2e with the dev server on :3000.",
  "Terraform state lives in the acme-tfstate bucket; never run apply from a laptop.", "Billing webhooks must be idempotent; key on event.id.", "Prefer Temporal over Date math in new code.",
  "Mobile release builds need JDK 21; CI caches Gradle under ~/.gradle.", "Search index rebuilds take ~40 minutes; run them off-peak.", "Design tokens come from tokens.css, not hardcoded hex.",
  "The cart drawer e2e test is flaky because of an animation; wait for [data-open=true].", "Docs site deploys from docs/ on merge to main.", "Never log full request bodies in the API; they contain PII.",
];
const memories = Array.from({ length: 60 }, (_, i) => ({
  id: `m${i + 1}`, title: memTexts[i % memTexts.length].split(/[;.]/)[0].slice(0, 48), content: memTexts[i % memTexts.length], category: memCats[i % memCats.length],
  status: i % 15 === 7 ? "proposed" : "active", scope: i % 4 === 0 ? "global" : `repo:${repos[i % repos.length].id}`, trust_tier: pick(["verified", "observed", "user_direct", "agent_inferred"]),
  created_at: (now - i * 9 * hr) / 1000, updated_at: (now - i * 2 * hr) / 1000, files: [],
}));
const skillDefs = [
  ["review-pr", "Review a pull request with real workflow testing and a coverage matrix."], ["release", "Bump the version, tag, publish and watch the release land."],
  ["nextjs-conventions", "Routing, data fetching and caching rules for acme/web."], ["db-migrations", "Write reversible Postgres migrations and verify them on a branch database."],
  ["k6-load-test", "Generate and run k6 load tests against a local endpoint."], ["accessibility-audit", "Run axe and keyboard checks on changed pages."],
  ["changelog", "Draft release notes from merged PRs."], ["terraform-plan", "Plan infra changes and summarise the diff for review."],
  ["flaky-test", "Find and quarantine flaky tests with a tracking issue."], ["perf-profile", "Profile a slow endpoint and propose fixes."],
  ["storybook", "Add stories for new components."], ["sql-explain", "Explain and index slow queries."], ["i18n", "Extract strings and add translations."],
  ["incident-notes", "Turn a Slack incident thread into a postmortem draft."], ["dependency-bump", "Upgrade dependencies in small, tested steps."],
];
const skills = { global_dir: "~/.philium/skills", skills: skillDefs.map(([name, description], i) => ({ name, description, scope: i % 3 === 2 ? "repo" : "global", enabled: i % 5 !== 4 })) };
const mcp = [
  { name: "github", command: "github-mcp-server", transport: "stdio", enabled: true, approval: "ask", repos: [] },
  { name: "linear", url: "https://mcp.linear.app/sse", transport: "http", enabled: true, approval: "ask", repos: [] },
  { name: "sentry", url: "https://mcp.sentry.dev/mcp", transport: "http", enabled: true, approval: "auto", repos: ["r1", "r2"] },
  { name: "postgres", command: "postgres-mcp --read-only", transport: "stdio", enabled: true, approval: "ask", repos: ["r6"] },
  { name: "figma", url: "http://127.0.0.1:3845/mcp", transport: "http", enabled: false, approval: "ask", repos: ["r5"] },
  { name: "playwright", command: "npx @playwright/mcp", transport: "stdio", enabled: true, approval: "auto", repos: [] },
];
const sessions = Array.from({ length: 40 }, (_, i) => ({ id: `s${i + 1}`, title: pick(["Plan the onboarding flow", "Why is p95 up on /search?", "Draft the Q1 roadmap", "Explain this Terraform diff", "Name ideas for the billing service", "Review my SQL", "Summarise yesterday's incident", "Compare queue options"]) + (i > 7 ? ` (${i})` : ""), model: pick(modelRefs), updated_at: now - i * 3 * hr }));
const chatEvents = POPULATED["hal GET /sessions/s1/events"];
const events = Array.from({ length: 60 }, (_, i) => {
  const a = agents[i % agents.length];
  const [kind, summary] = pick([["agent.spawned", `${a.name} started on ${a.title}`], ["task.claimed", `${a.name} claimed ${a.task_id}`], ["guard.blocked", "API key redacted from a prompt"], ["task.review", `${a.name} moved ${a.task_id} to review`], ["agent.failed", `${a.name} failed: exit 1`]]);
  return { id: i + 1, kind, ts: now - i * 4 * min, summary, agent: a.name };
});
const pending = agents.filter((a) => a.state === "waiting").slice(0, 3).map((a, i) => {
  const target = repos[(i + 3) % repos.length];
  return {
    id: `acc${i}`, status: "pending", agent_id: a.id, agent_name: a.name, agent_repo_id: a.repo_id, strict: a.strict, target_kind: "repo", target_hint: target.name,
    resolved_repo_id: target.id, resolved_repo_name: target.name, resolved_path: target.path, requested_scopes: ["read", "code"], reason: "Needs the shared types from this repo", created_at: now - i * 3 * min,
  };
});
const browserTabs = agents.filter((a) => a.live).slice(0, 12).map((a, i) => ({ id: `b${i}`, url: pick(["http://localhost:3000/checkout", "https://docs.rs/tokio", "https://github.com/acme/web/pull/" + (480 + i), "https://vitest.dev/api/"]), title: `${a.name} · preview`, agent: a.name, visible: false, loading: i % 5 === 2, error: null }));
const surfaces = [
  { id: "sf1", name: "Grafana (local)", recipe_id: "grafana-local", state: "running" },
  { id: "sf2", name: "KiCad", recipe_id: "kicad", state: "running" },
  { id: "sf3", name: "pgAdmin", recipe_id: "pgadmin", state: "stopped" },
];
const termBuf = Buffer.from([
  "\x1b[38;5;110mlion\x1b[38;5;244m web $\x1b[0m pnpm vitest run",
  "", " \x1b[32m✓\x1b[0m src/lib/rate-limit.test.ts \x1b[2m(4 tests)\x1b[0m", " \x1b[32m✓\x1b[0m src/api/checkout/route.test.ts \x1b[2m(6 tests)\x1b[0m",
  " \x1b[31m✗\x1b[0m src/components/Cart.test.tsx \x1b[2m(1 failed)\x1b[0m", "", " Tests  \x1b[31m1 failed\x1b[0m | \x1b[32m20 passed\x1b[0m (21)",
  "\x1b[38;5;110mlion\x1b[38;5;244m web $\x1b[0m ",
].join("\r\n")).toString("base64");

export const FULL = {
  ...POPULATED,
  ...SHOWCASE,
  ...perAgent,
  "app.status": { root: HOME, desk: { ok: true }, version: "1.4.0" },
  "app.settings_get": { theme: "dark", sweep_hours: "24", notifications: "true" },
  "app.events": events,
  "app.disk": { worktrees: { bytes: 18.3e9 }, repos: { bytes: 6.1e9 }, data: { bytes: 1.2e9 } },
  "access.pending": pending,
  "providers.default": "claude/claude-opus-5-5",
  "providers.list": provs,
  "providers.models": models,
  "agents.list": agents,
  "agents.get": agents[0],
  "agents.events": SHOWCASE_EVENTS,
  "agents.names": ["alpaca", "beaver", "civet", "dhole", "ermine", "fossa"],
  "board.list": tasks,
  "board.get": { ...tasks[0], check_results: [{ name: "pnpm test", passed: true }, { name: "pnpm lint", passed: false, detail: "2 warnings treated as errors" }], playbook_progress: null },
  "board.mail_inbox": mail,
  "board.mail_threads": mail.slice(0, 12),
  "terminals.list": terms,
  "terminals.buffer": { data: termBuf },
  "workspace.repos_list": repos,
  "workspace.worktrees": worktrees,
  "workspace.worktree_status": worktrees[0].status,
  "workspace.overview": {
    repo_id: "r1", path: repos[0].path, pilot: true,
    tasks: tasks.filter((t) => t.repo_id === "r1" && t.status !== "done"),
    agents: agents.filter((a) => a.repo_id === "r1"),
    worktrees: worktrees.filter((w) => w.repo_id === "r1").map((w) => ({ ...w, handle: w.branch })),
    resources: [{ owner: "lion", kind: "dev_server", handle: "localhost:3001", state: "live" }, { owner: "heron", kind: "container", handle: "k6-runner", state: "live" }, { owner: "fox", kind: "process", handle: "vite on :42103", state: "leaked" }],
  },
  "reaper.proposals": POPULATED["reaper.proposals"],
  "reaper.ledger": POPULATED["reaper.ledger"],
  "native.status": {
    ready: false,
    missing: ["Register a Windows runner: start `node runner.mjs serve` on it, then add it in Settings → Native testing (docs/NATIVE-E2E.md steps 1-2)", "Approve the test workspace in Settings → Native testing"],
    runners: [{ name: "mac-1", os: "darwin", arch: "arm64", live: { reachable: true, busy: true, gui: { session: true } }, lease: { id: "l1", agent: "lion", ready: 1 } }],
    workspaces: [{ id: "w1", name: "adaptive-test", url: "https://test.example.com", approved: 0 }],
    leases: [], fixtures: [],
  },
  "activity.list": rows,
  "activity.quotas": SHOWCASE["activity.quotas"],
  "stats.summary": {
    totals: { requests: 9842, tokens_in: 4.1e7, tokens_out: 6.3e6, cost: 186.4, error_rate: 0.006, avg_tps: 66, avg_ttft_ms: 402, guard_actions: 34, unpriced_requests: 320, tokens_cached: 2.7e7 },
    by_agent: agents.slice(0, 25).map((a, i) => statRow(a.name, i)),
    by_provider: provs.map((p, i) => statRow(p.id, i * 3)),
    by_model: models.filter((m) => m.enabled).map((m, i) => statRow(m.model_id, i * 2, { provider_id: m.provider_id })),
  },
  "stats.timeseries": points,
  "stats.insights": insights,
  "usage.accounts": usageAccounts,
  "codeindex.status": { files: 412, symbols: 3870, indexed_at: now - 2 * min, state: "ready" },
  "codeindex.tree": POPULATED["codeindex.tree"],
  "codeindex.graph": POPULATED["codeindex.graph"],
  "codeindex.clashes": { clashes: [{ a: "lion", b: "otter", severity: "high", detail: ["src/api/checkout/route.ts"] }, { a: "kite", b: "orca", severity: "med", detail: ["infra/main.tf"] }] },
  "skills.list": skills,
  "mcp.servers_list": mcp,
  "library.list": memories,
  "library.count": { count: memories.length },
  "library.status": { memories: memories.length, proposed: memories.filter((m) => m.status === "proposed").length },
  "browser.tabs": browserTabs,
  "surfaces.list": surfaces,
  "surfaces.status": { runtime: "docker" },
  "hal GET /sessions": sessions,
  ...Object.fromEntries(sessions.map((s, i) => [`hal GET /sessions/${s.id}/events`, i === 0 ? chatEvents : []])),
};
