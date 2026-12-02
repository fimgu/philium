// Agents: live conversations, approvals, terminals, diffs, and fleet overview.
// Supports Coordinator -> Agent / Reviewer hierarchies, KV cache telemetry, and clash warnings.
import { workspaceAgents, selectedAgentId, spawnRepoDefault } from "../lib/agent-workspace.js";
import { repoLabels } from "../lib/repo-labels.js";
import { kindResources } from "../lib/kind-resources.js";
import { For, Show, createSignal, createMemo, createEffect, on, onCleanup, Suspense, lazy } from "solid-js";
import { createResource } from "../lib/resource.js";
import { NotFound, Page, Button, Badge, Dot, Empty, ModelPicker, Menu, Modal, confirm, toast } from "../ui/kit.jsx";
import { Icon } from "../ui/icons.jsx";
import { Conversation, Composer, KvTelemetryBar, speedEffort, effortSpeed, agentAttachmentLoader, PlainError } from "../ui/conversation.jsx";
import { agentHue, AgentChip, RoleBadge, KvBadge, WarningPills } from "../ui/agent-chip.jsx";
import { SpawnModal } from "../ui/spawn-modal.jsx";
import { AgentProgressLine, AgentProgressPanel } from "../ui/agent-progress.jsx";
import { AccessApprovalBar } from "../ui/access-requests.jsx";
import { pendingAccessByAgent, agentNeedsUser, agentNeedsToolApproval } from "../lib/access-helpers.js";
import { rpc, fmt, sendError, useEvent } from "../lib/rpc.js";
import { route, go, paramsFor, registerCommands } from "../lib/nav.js";
const params = paramsFor("agents");
import HunkReview from "../ui/hunk-review.jsx";
import { AnsiDiff } from "../ui/ansi-diff.jsx";
import { steerKey } from "../lib/steer.js";
import { planLabel, approveLabel } from "../lib/plan-mode.js";
import { matchShortcut, shortcutLabel, cycle } from "../lib/shortcuts.js";
import { useStore, activeRepoId, agentEventsCache } from "../lib/store.js";
import { catchUpEvents } from "../lib/event-catchup.js";

const catchUp = (id, events, setEvents, stillCurrent) =>
  catchUpEvents({ id, events, setEvents, stillCurrent, merge: mergeEvents, fetch: rpc, onMerged: (next) => agentEventsCache.set(id, next) });
import { useScreenVisible, useVisibleEvent, useClock } from "../lib/visibility.js";
import { liveTps, sampleLiveTps } from "../lib/live-tps.js";
import "../styles/agents.css";
import "../styles/code.css";

export { agentHue, AgentChip, RoleBadge, KvBadge, WarningPills, SpawnModal };

const AgentTerminals = lazy(() => import("../ui/agent-terminals.jsx").then((m) => ({ default: m.AgentTerminals })));
const AgentBrowser = lazy(() => import("../ui/agent-browser.jsx").then((m) => ({ default: m.AgentBrowser })));
const AgentContext = lazy(() => import("../ui/agent-context.jsx").then((m) => ({ default: m.AgentContext })));
const AgentSurfaces = lazy(() => import("../ui/agent-surfaces.jsx").then((m) => ({ default: m.AgentSurfaces })));

const STATE = {
  provisioning: ["busy", "Starting"],
  running: ["busy", "Working"],
  waiting: ["warn", "Needs you"],
  idle: ["idle", "Idle"],
  stopped: ["", "Stopped"],
  failed: ["bad", "Failed"],
  tearing_down: ["busy", "Cleaning up"],
  done: ["", "Done"],
};
const stateDot = (s) => STATE[s]?.[0] ?? "";
const stateLabel = (s) => STATE[s]?.[1] ?? s;
const roleLabel = (r) => (r === "orchestrator" ? "Coordinator" : r === "reviewer" ? "Reviewer" : "Agent");
// "Needs you" badge + inline approval card already say "waiting"; don't repeat it as a warning pill.
const calmWarnings = (ws) => (ws ?? []).filter((w) => w?.kind !== "waiting");
// Repo memory loaded for this agent: count of active memories, or a dot for a working note only.
const memoryHint = (a) => {
  if (!a || a.strict) return "";
  const n = Number(a.memory_count) || 0;
  if (n > 0) return String(n);
  return a.has_working_note ? "•" : "";
};

/**
 * Fast-path O(K) event merge when incoming events are strictly newer than previous.at(-1).seq.
 * Falls back to Map deduplication + seq sort when events overlap or arrive out of order.
 */
function mergeEvents(previous, incoming) {
  if (!incoming?.length) return previous;
  if (!previous?.length) {
    let sorted = true;
    for (let i = 1; i < incoming.length; i++) {
      if (incoming[i].seq == null || incoming[i - 1].seq == null || incoming[i].seq <= incoming[i - 1].seq) {
        sorted = false;
        break;
      }
    }
    if (sorted) return incoming.slice();
  } else {
    const lastSeq = previous.at(-1)?.seq;
    if (lastSeq != null) {
      let canAppend = true;
      let prevSeq = lastSeq;
      for (let i = 0; i < incoming.length; i++) {
        const s = incoming[i].seq;
        if (s == null || s <= prevSeq) {
          canAppend = false;
          break;
        }
        prevSeq = s;
      }
      if (canAppend) return previous.concat(incoming);
    }
  }
  const bySeq = new Map(previous.map((event) => [event.seq, event]));
  for (const event of incoming) if (!bySeq.has(event.seq)) bySeq.set(event.seq, event);
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq);
}

// Quiet text filter: All / Live / Needs you (/ Warnings when present).
function AgentFilter(props) {
  const opts = () => [
    { value: "all", label: "All" },
    { value: "live", label: "Live" },
    { value: "waiting", label: `Needs you${props.telemetry.waiting ? ` ${props.telemetry.waiting}` : ""}` },
    ...(props.telemetry.warnings > 0 || props.filter === "warnings" ? [{ value: "warnings", label: `Warnings ${props.telemetry.warnings}` }] : []),
  ];
  return (
    <div class="agent-filter" role="group" aria-label="Show agents">
      <For each={opts()}>
        {(o) => <button type="button" class={props.filter === o.value ? "on" : ""} aria-pressed={props.filter === o.value} onClick={() => props.setFilter(o.value)}>{o.label}</button>}
      </For>
    </div>
  );
}

function AgentRow(props) {
  const a = () => props.agent;
  const state = () => props.needsToolApproval ? "waiting" : a().state;
  return (
    <div class={`list-item agent-row ${props.selected ? "on" : ""} ${props.picked ? "picked" : ""}`} style={{ "padding-left": `${12 + props.depth * 14}px` }} onClick={props.onClick}
      role="option" aria-selected={props.picked ? "true" : "false"} data-agent={a().name} title="Tick, or ⌘-click, to pick several; then Delete removes them">
      <input type="checkbox" class="pick" checked={!!props.picked} aria-label={`Pick ${a().name}`} onClick={(e) => { e.stopPropagation(); props.onPick?.(); }} />
      <Dot state={stateDot(state())} title={stateLabel(state())} />
      <div class="grow" style={{ "min-width": 0 }}>
        <div class="row" style={{ gap: "6px" }}>
          <span class="agent-row-name ellipsis">{a().name}</span>
          <Show when={(props.pendingAccess ?? 0) > 0}><span class="agent-row-flag">Access request</span></Show>
          <Show when={props.needsToolApproval}><span class="agent-row-flag">Needs you</span></Show>
          <Show when={(a().warnings ?? []).some((w) => w.kind === "clash")}><span class="agent-row-flag">Code overlap</span></Show>
        </div>
        <div class="xs faint ellipsis">{a().task_title || a().repo_name || a().branch || (a().model_ref ?? "").split("/").pop()}</div>
        <Show when={a().route_reason}><div class="xs faint ellipsis" data-testid="route-reason" title={`${a().model_ref ?? ""}: ${a().route_reason}`}>{(a().task_title || a().repo_name || a().branch) ? `${(a().model_ref ?? "").split("/").pop()} · ` : ""}{a().route_reason}</div></Show>
        <AgentProgressLine agent={a()} />
      </div>
      <span class="xs faint">{fmt.ago(a().last_active_at)}</span>
    </div>
  );
}

function Terminals(props) {
  const [list, { refetch }] = createResource(() => props.id, (id) => rpc("terminals.list").then((t) => t.filter((x) => x.agent_id === id)).catch(() => []));
  useVisibleEvent("terminals:exit", () => refetch(), { debounceMs: 120 });
  useVisibleEvent("terminals:changed", () => refetch(), { debounceMs: 120 });
  return (
    <div class="page-body">
      <Show when={(list() ?? []).length} fallback={<Empty title="No commands yet">Commands run by this agent appear here.</Empty>}>
        <div class="list">
          <For each={list()}>
            {(t) => (
              <div class="list-item" onClick={() => go("terminals", { id: t.id })}>
                <Dot state={t.state === "running" ? "busy" : t.exit_code === 0 ? "live" : "bad"} />
                <span class="mono small grow ellipsis">{t.title}</span>
                <span class="xs faint">{t.state === "running" ? "running" : `exit ${t.exit_code ?? "?"}`}</span>
                <span class="xs faint">{fmt.ago(t.created_at)}</span>
              </div>
            )}
          </For>
        </div>
      </Show>
    </div>
  );
}

function Impact(props) {
  const [imp] = createResource(() => props.id, (id) => rpc("codeindex.impact", { agent: id }).catch(() => null));
  const byFile = (list) => { const m = new Map(); for (const x of list ?? []) { if (!m.has(x.path)) m.set(x.path, []); m.get(x.path).push(x); } return [...m.entries()]; };
  return (
    <Show when={imp() && ((imp().changed ?? []).length || (imp().dependents ?? []).length)}>
      <div class="impact">
        <h3>Impact</h3>
        <div class="xs faint" title='"name match" means same symbol name only, not confirmed via resolution.'>Changed symbols and callers.</div>
        <div class="small dim" style={{ "margin-top": "8px" }}>Changed symbols ({imp().changed.length})</div>
        <For each={byFile(imp().changed)}>{([path, xs]) => (<><div class="ifile">{path}</div><For each={xs}>{(x) => <div class="irow">{x.kind} {x.name} :{x.line}</div>}</For></>)}</For>
        <Show when={(imp().dependents ?? []).length}>
          <div class="small dim" style={{ "margin-top": "8px" }}>Used by ({imp().dependents.length})</div>
          <For each={byFile(imp().dependents)}>{([path, xs]) => (<><div class="ifile">{path}</div><For each={xs}>{(x) => <div class={`irow ${x.exact ? "" : "possible"}`}>{x.name} :{x.line} uses {x.via}{x.exact ? "" : " (name match)"}</div>}</For></>)}</For>
        </Show>
      </div>
    </Show>
  );
}

function Checkpoints(props) {
  const [cps, { refetch }] = createResource(() => props.id, (id) => rpc("agents.checkpoints", { id }).catch(() => null));
  const [note, setNote] = createSignal("");
  const list = () => (Array.isArray(cps()) ? cps() : cps()?.checkpoints) || [];
  const undo = async (turn) => {
    setNote("");
    try {
      const p = await rpc("agents.checkpoint_preview", { id: props.id, turn });
      if ((p?.conflicts || []).length) return setNote(`Not restored. These files changed since that turn: ${p.conflicts.join(", ")}`);
      if (!(await confirm(`Restore ${(p?.paths || []).length} file(s)?`, "Files will be restored to how they were before this turn.", { danger: true, ok: "Restore" }))) return;
      await rpc("agents.checkpoint_restore", { id: props.id, turn });
      setNote("Restored.");
      refetch();
      props.onRestored?.();
    } catch (e) { setNote(String(e)); }
  };
  return (
    <Show when={cps()}>
      <Show when={cps().available !== false} fallback={<p class="small dim">{cps().reason}</p>}>
        <For each={list()}>{(c) => (
          <div class="row small">
            <span class="grow">Turn {c.turn} · {(c.paths || []).length} file(s){c.available === false ? " · no longer available" : ""}</span>
            <Button size="sm" variant="ghost" disabled={c.available === false} onClick={() => undo(c.turn)}>Undo turn</Button>
          </div>
        )}</For>
        <Show when={note()}><p class="small">{note()}</p></Show>
      </Show>
    </Show>
  );
}

function Changes(props) {
  const [diff, { refetch }] = createResource(() => props.id, (id) => rpc("agents.diff", { id, render: "delta" }).catch((e) => ({ error: String(e) })));
  const a = () => props.agent;
  const [toolsOpen, setToolsOpen] = createSignal(false);
  // Live: redraw after each tool call the agent finishes, while this tab is on screen.
  const visible = useScreenVisible();
  let timer;
  let stale = false;
  const later = () => { clearTimeout(timer); timer = setTimeout(() => (visible() ? refetch() : (stale = true)), 600); };
  useEvent("agents:events", (p) => {
    if (p?.id === props.id && p.events?.some((e) => e.type === "tool.finished" || /^turn\./.test(e.type ?? ""))) later();
  });
  createEffect(() => { if (visible() && stale) { stale = false; refetch(); } });
  onCleanup(() => clearTimeout(timer));
  const summary = () => (diff()?.stat ?? "").trim().split("\n").filter((l) => /files? changed/.test(l)).pop() ?? "";
  const lineClass = (l) => (l.startsWith("+++") || l.startsWith("---") || l.startsWith("diff ") ? "pd-file" : l.startsWith("@@") ? "pd-hunk" : l.startsWith("+") ? "pd-add" : l.startsWith("-") ? "pd-del" : "");
  return (
    <div class="page-body changes-body">
      <div class="row" style={{ "margin-bottom": "8px", "flex-wrap": "wrap" }}>
        <span class="small dim grow">{summary() || "Changes since this agent started"}</span>
        <Show when={a()?.repo_id}>
          <Button size="sm" variant="ghost" onClick={() => go("code", { repo_id: a().repo_id, ...(a().worktree_id ? { worktree_id: a().worktree_id } : {}) })}>
            <Icon name="graph" size={12} /> Open in Code
          </Button>
        </Show>
        <Button size="sm" variant="ghost" onClick={() => props.onOpenShell ? props.onOpenShell() : go("terminals")}>
          <Icon name="terminal" size={12} /> Terminal
        </Button>
      </div>
      <Show when={diff()?.error}><div class="err small">{diff().error}</div></Show>
      <Show when={diff() && !diff().error && !diff().patch}><Empty title="No changes yet" /></Show>
      <Show when={diff()?.truncated || diff()?.delta_truncated}><p class="small dim">Too large to show in full. Open in Code or a terminal for the rest.</p></Show>
      <Show when={diff()?.patch}>
        <Show when={diff().delta} fallback={
          <pre class="conv-pre plain-diff">{(diff().patch ?? "").split("\n").map((l) => <div class={lineClass(l)}>{l || " "}</div>)}</pre>
        }>
          <AnsiDiff text={diff().delta} keepScroll />
        </Show>
      </Show>
      <details class="changes-tools" onToggle={(e) => setToolsOpen(e.currentTarget.open)}>
        <summary class="small dim">Stage, revert, undo turns, impact</summary>
        <Show when={toolsOpen()}>
          <Show when={a()?.worktree_id}><HunkReview worktreeId={a().worktree_id} onChanged={refetch} /></Show>
          <Checkpoints id={props.id} onRestored={refetch} />
          <Impact id={props.id} />
        </Show>
      </details>
    </div>
  );
}

function Details(props) {
  const a = () => props.agent;
  const [host] = createResource(() => rpc("app.status").catch(() => null));
  const canChangeClusters = () => host()?.pilot === false;
  const kv = () => a()?.kv || {};
  const [kindInfo, { refetch: refetchKind }] = createResource(
    () => a()?.id,
    async (id) => {
      try { return { id, clusters: kindResources(await rpc("agents.kind_list", { id })) }; }
      catch (error) { return { id, clusters: [], error: String(error) }; }
    }
  );
  // Resources may retain the previous value while a new agent loads.
  const kindState = () => kindInfo()?.id === a()?.id ? kindInfo() : undefined;
  const [kindBusy, setKindBusy] = createSignal(false);

  const createKind = async () => {
    setKindBusy(true);
    try {
      const res = await rpc("agents.kind_create", { id: a().id }, { action: true });
      toast(`Created kind cluster ${res.cluster} (HTTP :${res.http_port})`, "secure");
      refetchKind();
      props.onRefetch?.();
    } catch (e) {
      toast(String(e), "danger");
    } finally {
      setKindBusy(false);
    }
  };

  const deleteKind = async (cluster) => {
    const owner = a().id;
    if (!canChangeClusters() || !await confirm("Delete test cluster?", `Delete ${cluster} and the workloads inside it? This cannot be undone.`)) return;
    if (a()?.id !== owner) return;
    setKindBusy(true);
    try {
      await rpc("agents.kind_delete", { id: owner, cluster }, { action: true });
      toast(`Deleted kind cluster ${cluster}`);
      refetchKind();
      props.onRefetch?.();
    } catch (e) {
      toast(String(e), "danger");
    } finally {
      setKindBusy(false);
    }
  };

  return (
    <div class="page-body agent-details">
      <KvTelemetryBar kv={kv()} />
      <div class="agent-details-grid" style={{ "margin-top": "12px" }}>
        <div class="detail-tile"><div class="xs faint">Role</div><div class="row gap-4"><RoleBadge role={a().role} /><span class="small">{a().parent_name ? `Helper of ${a().parent_name}` : roleLabel(a().role)}</span></div></div>
        <div class="detail-tile"><div class="xs faint">Model</div><div class="mono small">{a().model_ref}</div><Show when={a().route_reason}><div class="xs faint">{a().route_reason}</div></Show></div>
        <div class="detail-tile"><div class="xs faint">Reasoning Effort</div><div class="mono small">{a().effort ?? "default"}</div></div>
        <div class="detail-tile"><div class="xs faint">Security</div>
          <Show when={a().strict} fallback={<Badge tone="secure">Standard: trusted provider</Badge>}>
            <Badge tone="strict">Strict: sandboxed, network allowlist</Badge>
          </Show>
        </div>
        <div class="detail-tile"><div class="xs faint">Workspace</div><div class="mono xs ellipsis" title={a().cwd ?? a().worktree}>{a().cwd ?? a().worktree ?? "not running"}</div></div>
        <div class="detail-tile"><div class="xs faint">Branch</div><div class="mono small">{a().branch ?? "none"}</div></div>
        <div class="detail-tile"><div class="xs faint">Ports</div><div class="mono small">{a().port_base}–{a().port_base + 19} (kind HTTP :{a().port_base + 10}, HTTPS :{a().port_base + 11})</div></div>
        <div class="detail-tile"><div class="xs faint">Started</div><div class="small">{fmt.ago(a().created_at)}</div></div>
      </div>

      <h3 class="section-title">kind clusters</h3>
      <div class="card" style={{ padding: "12px", "margin-bottom": "12px" }}>
        <div class="row" style={{ "margin-bottom": "8px", "flex-wrap": "wrap" }}>
          <span class="small dim grow">
            Isolated cluster on ports <code class="mono">:{a().port_base + 10}</code> / <code class="mono">:{a().port_base + 11}</code>.
          </span>
          <Button size="sm" variant="primary" disabled={!canChangeClusters()} busy={kindBusy()} onClick={createKind}>
            <Icon name="plus" size={11} /> Create cluster
          </Button>
        </div>
        <Show when={host()?.pilot}><p class="small faint">Cluster inventory is read-only in this pilot.</p></Show>
        <Show when={(kindState()?.clusters ?? []).length} fallback={
          <div class="xs faint" role={kindState()?.error ? "alert" : undefined}>
            {kindState()?.error
              ? `Could not load kind clusters: ${kindState().error}`
              : kindInfo.loading || !kindState() ? "Loading kind clusters…" : "No active kind clusters for this agent."}
          </div>
        }>
          <div class="list">
            <For each={kindState()?.clusters ?? []}>
              {(cl) => (
                <div class="list-item">
                  <Dot state="live" />
                  <span class="mono small grow">{cl.handle}</span>
                  <span class="mono xs faint">HTTP :{cl.meta.http_port ?? "?"} · HTTPS :{cl.meta.https_port ?? "?"}</span>
                  <span class="mono xs faint ellipsis" style={{ "max-width": "240px" }} title={cl.meta.kubeconfig}>{cl.meta.kubeconfig}</span>
                  <Button size="sm" variant="ghost" disabled={!canChangeClusters() || kindBusy()} onClick={() => deleteKind(cl.handle)}>
                    <Icon name="trash" size={12} /> Delete
                  </Button>
                </div>
              )}
            </For>
          </div>
        </Show>
      </div>

      <Show when={(a().warnings ?? []).length}>
        <h3 class="section-title">Active Warnings</h3>
        <WarningPills warnings={a().warnings} max={10} />
      </Show>
      <h3 class="section-title">Resources owned</h3>
      <Show when={(a().resources ?? []).length} fallback={<div class="small faint">Nothing yet.</div>}>
        <table class="table">
          <thead><tr><th>Kind</th><th>Handle</th><th>State</th><th>Created</th></tr></thead>
          <tbody>
            <For each={a().resources}>
              {(r) => <tr><td>{r.kind}</td><td class="mono xs ellipsis" style={{ "max-width": "380px" }}>{r.handle}</td><td><Badge tone={r.state === "leaked" ? "danger" : ""}>{r.state}</Badge></td><td class="xs faint">{fmt.ago(r.created_at)}</td></tr>}
            </For>
          </tbody>
        </table>
      </Show>
      <Show when={(a().children ?? []).length}>
        <h3 class="section-title">Helpers ({a().children.length})</h3>
        <div class="row" style={{ "flex-wrap": "wrap", gap: "6px" }}>
          <For each={a().children}>
            {(c) => (
              <span onClick={() => go("agents", { id: c.id })} style={{ cursor: "pointer" }} class="row gap-4">
                <Dot state={stateDot(c.state)} />
                <AgentChip name={c.name} />
                <RoleBadge role={c.role} />
              </span>
            )}
          </For>
        </div>
      </Show>
    </div>
  );
}

// Per-session auto-allow toggle: when enabled for an agent, pending tool approvals
// are automatically approved for the remainder of that live session (never cross-repo access grants).
const [sessionAutoAllow, setSessionAutoAllow] = createSignal(new Set());
const isSessionAutoAllow = (id) => Boolean(id && sessionAutoAllow().has(id));
const setAgentAutoAllow = (id, on) => {
  if (!id) return;
  setSessionAutoAllow((prev) => {
    const next = new Set(prev);
    if (on) next.add(id);
    else next.delete(id);
    return next;
  });
};

const BROWSER_LABELS = {
  browser_open: ["Open page", "globe"],
  browser_navigate: ["Navigate", "globe"],
  browser_snapshot: ["Page snapshot", "camera"],
  browser_click: ["Click element", "globe"],
  browser_type: ["Type text", "globe"],
  browser_screenshot: ["Screenshot page", "camera"],
  browser_eval: ["Run page script", "globe"],
};

function formatPerm(request, args) {
  const raw = String(request.resource || "");
  const isBrowser = request.action === "mcp" && raw.startsWith("philium/browser_");
  const shortRes = raw.replace(/^philium\//, "");
  const [title, icon] = isBrowser
    ? (BROWSER_LABELS[shortRes] ?? [shortRes.replace(/^browser_/, "Browser ").replace(/_/g, " "), "globe"])
    : [request.action || "Permission", "shield"];
  const obj = args && typeof args === "object" && !Array.isArray(args) ? args : null;
  const keys = obj ? Object.keys(obj) : [];
  const inlineVal = obj?.url || obj?.command || obj?.path || (keys.length === 1 && typeof obj[keys[0]] === "string" ? obj[keys[0]] : null);
  const hasExtra = keys.length > (inlineVal ? 1 : 0);
  return { isBrowser, title, icon, shortRes, inlineVal, hasExtra, hasArgs: keys.length > 0 };
}

function PendingAgentPermissions(props) {
  const store = useStore();
  const requests = () => store.agentApprovals()?.[props.agent?.id];
  const [deciding, setDeciding] = createSignal(null);
  const autoApproved = new Set();
  const decide = async (request, decision, scope) => {
    if (deciding()) return;
    const agent = props.agent.id;
    setDeciding(request.request_id);
    try {
      await rpc("agents.permission", { id: agent, request_id: request.request_id, decision, scope }, { action: true });
    } catch (e) {
      // Another path (auto-allow, bulk approve, a second window) already answered it.
      if (!/no pending permission request/.test(String(e))) toast(String(e), "danger");
    } finally {
      await store.refetchAgentApprovals();
      setDeciding(null);
    }
  };
  const alwaysAllowSession = async (request) => {
    const agentId = props.agent?.id;
    if (!agentId) return;
    // Turning auto-allow on runs the effect below synchronously, which would approve
    // this same request a second time. Claim it first so only decide() answers it.
    autoApproved.add(request.request_id);
    setAgentAutoAllow(agentId, true);
    toast(`Always allowing tool calls for ${props.agent?.name ?? "this agent"} for this session`, "info");
    await decide(request, "approve", "session");
  };
  createEffect(() => {
    const a = props.agent;
    if (!a?.id) return;
    if (a.live === false && isSessionAutoAllow(a.id)) {
      setAgentAutoAllow(a.id, false);
      return;
    }
    if (!isSessionAutoAllow(a.id) || !a.live) return;
    const list = requests();
    if (!Array.isArray(list) || !list.length) return;
    const pending = list.filter((r) => !autoApproved.has(r.request_id));
    if (!pending.length) return;
    for (const r of pending) autoApproved.add(r.request_id);
    Promise.allSettled(
      pending.map((r) => rpc("agents.permission", { id: a.id, request_id: r.request_id, decision: "approve", scope: "session" }, { local: true })),
    ).finally(() => store.refetchAgentApprovals());
  });
  return (
    <Show when={agentNeedsToolApproval(props.agent, store.agentApprovals())}>
      <section class="agent-approvals" aria-label="Pending tool approvals">
        <Show when={Array.isArray(requests())} fallback={
          <div class="perm perm-card" role="status">
            <div class="perm-body row">
              <Icon name="shield" size={14} />
              <span class="grow small">This agent is waiting for approval. Its pending requests are temporarily unavailable.</span>
              <Button size="sm" busy={store.agentApprovals.loading} onClick={store.refetchAgentApprovals}>Retry approvals</Button>
            </div>
          </div>
        }>
          <For each={requests()}>{(request) => {
            const args = () => request.call_id && props.events?.find((event) =>
              event.type === "tool.started" && event.call_id === request.call_id
            )?.arguments;
            const meta = () => formatPerm(request, args());
            return <div class="perm perm-card">
              <div class="perm-body">
                <div class="perm-head">
                  <span class="perm-icon"><Icon name={meta().icon} size={13} /></span>
                  <span class="perm-title">{meta().title}</span>
                  <code class="perm-tag">{meta().shortRes}</code>
                  <Show when={meta().inlineVal}>
                    <code class="perm-target ellipsis" title={meta().inlineVal}>{meta().inlineVal}</code>
                  </Show>
                </div>
                <Show when={meta().hasExtra}>
                  <details class="perm-details">
                    <summary class="xs faint">Arguments</summary>
                    <pre class="conv-pre">{JSON.stringify(args(), null, 2)}</pre>
                  </details>
                </Show>
              </div>
              <div class="perm-foot">
                <span class="xs faint grow">
                  <Show when={meta().isBrowser} fallback="Tool approval requested">
                    Page content may be sent to this agent’s provider
                  </Show>
                </span>
                <div class="row gap-4" style={{ "flex-wrap": "wrap" }}>
                  <Button size="sm" variant="ghost" disabled={!!deciding()} onClick={() => decide(request, "deny")}>Deny</Button>
                  <Button size="sm" disabled={!!deciding()} onClick={() => decide(request, "approve", "session")}>Allow for session</Button>
                  <Button size="sm" disabled={!!deciding()} title="Auto-approve all tool calls for this agent until the session ends" onClick={() => alwaysAllowSession(request)}>Allow all this session</Button>
                  <Button size="sm" variant="primary" disabled={!!deciding()} onClick={() => decide(request, "approve", "once")}>Allow once</Button>
                </div>
              </div>
            </div>;
          }}</For>
        </Show>
      </section>
    </Show>
  );
}

function AgentView(props) {
  const screenVisible = useScreenVisible();
  const [tab, setTab] = createSignal("chat");
  const [aside, setAsideRaw] = createSignal(localStorage.getItem("agent.aside") ?? "none");
  const setAside = (v) => { setAsideRaw(v); localStorage.setItem("agent.aside", v); };
  const [asideW, setAsideW] = createSignal(Number(localStorage.getItem("agent.aside.w")) || 520);
  const [browserPing, setBrowserPing] = createSignal(false);
  createEffect(on(aside, (v, prev) => {
    if (v === "browser") setBrowserPing(false);
    else if (prev === "browser" && props.id) rpc("browser.hide", { owner: props.id }).catch(() => {});
  }));
  useVisibleEvent("browser:tab", (t) => {
    if (t?.owner !== props.id) return;
    if (aside() === "none") setAside("browser");
    else if (aside() !== "browser") setBrowserPing(true);
  });
  useVisibleEvent("browser:agent_action", (act) => {
    if (act?.owner !== props.id) return;
    if (aside() === "none") setAside("browser");
    else if (aside() !== "browser") setBrowserPing(true);
  });
  const drag = (e) => {
    e.preventDefault();
    const x0 = e.clientX, w0 = asideW();
    const move = (ev) => setAsideW(Math.max(320, Math.min(window.innerWidth - 560, w0 + (x0 - ev.clientX))));
    const up = () => { window.removeEventListener("pointermove", move); window.removeEventListener("pointerup", up); localStorage.setItem("agent.aside.w", String(asideW())); };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
  };
  const store = useStore();
  const [events, setEvents] = createSignal([]);
  // An agent that was just removed must not take the whole screen down with a failed read.
  const [info, { refetch }] = createResource(() => props.id, (id) => rpc("agents.get", { id }, { local: true }).catch(() => null));
  const models = store.models;
  const providers = store.providers;
  const [historyLoading, setHistoryLoading] = createSignal(false);
  const [historyError, setHistoryError] = createSignal("");
  const [historyCursor, setHistoryCursor] = createSignal(0);
  const [historyMore, setHistoryMore] = createSignal(false);
  let retryAfter = 0;
  let generation = 0, historyId, pendingHistory;
  const merge = mergeEvents;
  const load = async (id, after = 0) => {
    const request = ++generation;
    const liveDuringLoad = [];
    pendingHistory = { id, liveDuringLoad };
    if (historyId !== id) {
      historyId = id;
      setEvents(agentEventsCache.get(id) ?? []);
      setHistoryCursor(0);
      setHistoryMore(false);
    }
    retryAfter = after;
    setHistoryLoading(true);
    setHistoryError("");
    try {
      const result = await rpc("agents.events", { id, after, limit: 5000, page: true }, { local: true, fresh: true });
      if (request !== generation || props.id !== id) return;
      const evs = Array.isArray(result) ? result : result?.events;
      if (!Array.isArray(evs)) throw new Error("Invalid history response");
      setEvents((current) => {
        const next = after === 0 ? merge(evs, liveDuringLoad) : merge(current, evs);
        agentEventsCache.set(id, next);
        return next;
      });
      const next = evs.at(-1)?.seq ?? after;
      setHistoryCursor(next);
      setHistoryMore((result?.has_more ?? (evs.length === 5000)) && next > after);
    } catch (e) {
      if (request === generation && props.id === id) setHistoryError(String(e));
    } finally {
      if (request === generation && props.id === id) {
        pendingHistory = undefined;
        setHistoryLoading(false);
      }
    }
  };
  onCleanup(() => generation++);
  createEffect(on(() => props.id, (id) => load(id)));
  useVisibleEvent("agents:events", (p) => {
    if (p.id !== props.id || historyId !== props.id) return;
    if (pendingHistory?.id === p.id) pendingHistory.liveDuringLoad.push(...(p.events ?? []));
    setEvents((current) => {
      const next = merge(current, p.events ?? []);
      agentEventsCache.set(props.id, next);
      return next;
    });
  }, { onResume: () => catchUp(props.id, events, setEvents, () => historyId === props.id) });
  useVisibleEvent("agents:changed", (p) => { if (p.id === props.id) refetch(); });
  useVisibleEvent("library", () => refetch(), { debounceMs: 250 });

  // Read without suspending: a refetch on every agents:changed must not blank the whole screen.
  const infoNow = () => (info.state === "ready" || info.state === "refreshing") ? info.latest : undefined;
  const a = () => infoNow()?.id === props.id ? infoNow() : props.agent;
  const state = () => agentNeedsToolApproval(a(), store.agentApprovals()) ? "waiting" : a()?.state;
  const [effort, setEffort] = createSignal("default");
  const [effortPending, setEffortPending] = createSignal(false);
  let effortRequest = 0;
  onCleanup(() => effortRequest++);
  createEffect(on([() => props.id, () => a()?.model_ref], ([id]) => {
    const request = ++effortRequest;
    setEffort("default");
    setEffortPending(true);
    rpc("agents.get_effort", { id })
      .then((value) => { if (request === effortRequest && props.id === id) setEffort(value); })
      .catch(() => { if (request === effortRequest && props.id === id) setEffort("default"); })
      .finally(() => { if (request === effortRequest && props.id === id) setEffortPending(false); });
  }));
  const changeEffort = async (value) => {
    if (effortPending() || !live()) return;
    const id = props.id, request = ++effortRequest;
    setEffortPending(true);
    try {
      const saved = await rpc("agents.set_effort", { id, effort: speedEffort(value) });
      if (request === effortRequest && props.id === id) setEffort(saved);
    } catch (e) {
      if (request === effortRequest && props.id === id) toast(String(e), "danger");
    } finally {
      if (request === effortRequest && props.id === id) setEffortPending(false);
    }
  };
  const live = () => a()?.id === props.id ? a()?.live : props.agent?.live;
  const activeModel = createMemo(() => (models() ?? []).find((m) => m.ref === a()?.model_ref));

  const [modelPending, setModelPending] = createSignal(false);
  const nextModel = () => infoNow()?.id === props.id ? infoNow().next_model_ref : null;
  const selectedModel = () => nextModel() || a()?.model_ref || "";
  const familyProvider = () => (a()?.parent_id || a()?.children?.length) ? (a()?.model_ref || "").split("/")[0] : "";
  const changeModel = async (newRef) => {
    if (modelPending()) return false;
    if (!newRef || newRef === selectedModel()) return true;
    const previous = a()?.model_ref;
    const running = live() || a()?.state === "provisioning";
    setModelPending(true);
    try {
      const saved = await rpc("agents.set_model", { id: props.id, model: newRef }, { action: true });
      await refetch();
      const label = saved.split("/").pop();
      toast(saved === previous ? `Keeping ${label}` : running ? `${label} selected for the next turn` : `Model set to ${label}`, "secure");
      return true;
    } catch (e) {
      toast(String(e), "danger");
      return false;
    } finally {
      setModelPending(false);
    }
  };

  const [pickModel, setPickModel] = createSignal(0);
  const [resuming, setResuming] = createSignal(false);
  const isProvisioning = () => resuming() || a()?.state === "provisioning";
  createEffect(() => { props.id; setResuming(false); });
  createEffect(() => { if (live()) setResuming(false); });
  // Plan mode: read-only plan turns until the person approves the revision they read.
  const [plan, { refetch: refetchPlan, mutate: setPlan }] = createResource(() => props.id, (id) => rpc("agents.plan_get", { id }).catch(() => null));
  useVisibleEvent("agents:changed", (p) => {
    if (p.id !== props.id) return;
    if (p.plan) setPlan(p.plan);
    else refetchPlan();
  });
  const planNow = () => plan.state === "ready" || plan.state === "refreshing" ? plan.latest : null;
  const startPlan = () => rpc("agents.plan_mode", { id: props.id }, { action: true }).then(setPlan);
  const approvePlan = () => rpc("agents.plan_approve", { id: props.id, revision: planNow()?.revision ?? 0 }, { action: true })
    .then(setPlan)
    .catch((e) => { refetchPlan(); throw e; });
  const handleResume = async () => {
    if (isProvisioning()) return;
    setResuming(true);
    try {
      await rpc("agents.resume", { id: props.id }, { action: true });
    } catch (e) {
      setResuming(false);
      toast(String(e), "danger");
    }
  };
  // After /model the cursor belongs back in the message box. A model change can redraw or
  // briefly disable that box, so try again while nothing else has taken the focus.
  const backToComposer = () => {
    const focus = () => agentMain?.querySelector("textarea.composer-input:not(:disabled)")?.focus();
    focus();
    for (const ms of [150, 500, 1200]) setTimeout(() => { const el = document.activeElement; if (!el || el === document.body) focus(); }, ms);
  };
  const handleSlashModel = async (query) => {
    if (!query) {
      // Bare /model opens the picker; /model <name> still switches straight away.
      setPickModel((n) => n + 1);
      return true;
    }
    const q = query.toLowerCase();
    const provMap = Object.fromEntries((providers() ?? []).map((p) => [p.id, p]));
    const curProv = (a()?.model_ref || "").split("/")[0];
    const allowed = (models() ?? []).filter((m) => {
      if (m.enabled === 0) return false;
      const p = provMap[m.provider_id];
      if (!p || p.enabled === false) return false;
      if (a()?.strict || familyProvider()) return m.provider_id === curProv;
      return !!p.trusted;
    });
    const match =
      allowed.find((m) => m.ref.toLowerCase() === q || m.model_id.toLowerCase() === q) ||
      allowed.find((m) => `${m.provider_name || ""} ${m.display || ""} ${m.ref}`.toLowerCase().includes(q));
    if (!match) {
      toast(`No accepted model matching "${query}" in this session's trust boundary.`, "danger");
      return false;
    }
    return await changeModel(match.ref);
  };

  let observedId, observedLive;
  createEffect(() => {
    const id = props.id, value = live();
    if (typeof value !== "boolean") return;
    if (observedId === id && observedLive !== value) load(id);
    observedId = id; observedLive = value;
  });
  const busy = () => ["running", "waiting"].includes(a()?.state);
  const clock = useClock(500);
  const [rate, setRate] = createSignal(null);
  useEvent("gateway:progress", (p) => {
    if (!p.agent || p.agent !== a()?.name) return;
    const id = props.id;
    setRate((prev) => ({ id, sample: sampleLiveTps(prev?.id === id ? prev.sample : null, p, Date.now()) }));
  });
  useEvent("activity", (p) => {
    if (!p.agent || p.agent !== a()?.name || p.state === "pending") return;
    setRate((prev) => prev?.id === props.id && prev.sample.id === p.id
      ? { ...prev, sample: sampleLiveTps(prev.sample, { id: p.id, done: true }, Date.now()) } : prev);
  });
  const tps = () => screenVisible() && live() && a()?.state === "running" && rate()?.id === props.id
    ? liveTps(rate().sample, clock()) : null;

  let agentMain;

  // What is typed while the agent works waits here, survives a quit, and is sent when the step ends.
  const [queued, { refetch: refetchQueue }] = createResource(() => props.id, (id) => rpc("agents.queue_list", { id }).catch(() => []));
  useVisibleEvent("agents:queue", (p) => { if (p.id === props.id || p.id === a()?.id) refetchQueue(); });
  const queue = async (text, images = []) => {
    try { await rpc("agents.queue_add", { id: props.id, text, images }, { action: true }); refetchQueue(); return true; }
    catch (e) { toast(String(e), "danger"); return false; }
  };
  const steer = async (text) => {
    try {
      const r = await rpc("agents.steer", { id: props.id, text, key: steerKey(props.id, text) }, { action: true });
      if (r?.mode === "queued") { refetchQueue(); toast("This agent cannot take messages mid-turn yet, so it was queued for when this step ends."); }
      return true;
    } catch (e) { toast(String(e), "danger"); return false; }
  };
  const send = async (text, images = []) => {
    try { await rpc("agents.send", { id: props.id, text, images }, { action: true }); return true; }
    catch (e) {
      // It started working a moment before: queue instead of refusing.
      if (/session is busy|"type"\s*:\s*"busy"/i.test(String(e))) return queue(text, images);
      toast(sendError(e), "danger"); return false;
    }
  };

  const [removeReview, setRemoveReview] = createSignal(null);
  const [removingForce, setRemovingForce] = createSignal(false);

  const remove = async () => {
    const r = await rpc("agents.remove", { id: props.id }).catch((e) => ({ error: String(e) }));
    if (r?.error) return toast(r.error, "danger");
    if (r?.needs_confirmation) {
      const wtId = a()?.worktree_id;
      setRemoveReview({
        name: a()?.name || "agent",
        reason: r.reason || "This agent has unsaved work in its worktree.",
        branch: a()?.branch || "",
        loading: !!wtId,
        status: null,
        diff: null,
      });
      if (wtId) {
        const [st, df] = await Promise.all([
          rpc("workspace.worktree_status", { id: wtId }, { local: true }).catch(() => null),
          rpc("workspace.diff", { worktree_id: wtId }, { local: true }).catch(() => null),
        ]);
        setRemoveReview((prev) => prev ? { ...prev, loading: false, status: st, diff: df } : null);
      }
      return;
    }
    toast(`${a().name} removed`);
    go("agents", {});
  };

  const confirmForceRemove = async () => {
    if (removingForce()) return;
    setRemovingForce(true);
    try {
      const r2 = await rpc("agents.remove", { id: props.id, force: true }).catch((e) => ({ error: String(e) }));
      if (r2?.error) return toast(r2.error, "danger");
      if (r2?.needs_confirmation) return toast(r2.reason || `${a().name} could not be removed`, "danger");
      if (r2?.left?.length) toast(`Philium stopped tracking these but could not stop them safely, so check them yourself: ${r2.left.map((l) => l.handle).join("; ")}`, "danger");
      setRemoveReview(null);
      toast(`${a().name} removed`);
      go("agents", {});
    } finally {
      setRemovingForce(false);
    }
  };

  const toggleAside = (panel) => setAside(aside() === panel ? "none" : panel);

  const handleSlashRemember = async (raw) => {
    if (!raw) {
      setAside("context");
      toast("Usage: /remember [fact_key=]decision text", "info");
      return false;
    }
    if (a()?.strict) {
      toast("Strict agents cannot write to personal or repository memory.", "danger");
      return false;
    }
    let factKey = null;
    let body = raw;
    const eq = raw.indexOf("=");
    if (eq > 0 && eq < 48 && /^[a-zA-Z0-9._:/-]+$/.test(raw.slice(0, eq).trim())) {
      factKey = raw.slice(0, eq).trim();
      body = raw.slice(eq + 1).trim();
    }
    if (!body) return false;
    try {
      const scope = a()?.repo_id ? `repo:${a().repo_id}` : "global";
      await rpc("library.save", {
        content: body,
        category: "preference",
        scope,
        fact_key: factKey,
        trust_tier: "user_direct",
        provenance: `slash:remember:${a()?.name || "agent"}`,
      });
      toast(`Saved direct decision${factKey ? ` (${factKey})` : ""} (0 tokens)`, "secure");
      setAside("context");
      return true;
    } catch (e) {
      toast(String(e), "danger");
      return false;
    }
  };

  const handleSlashFork = async (brief) => {
    try {
      const cur = a();
      const forked = await rpc("agents.spawn", {
        role: cur?.role || "worker",
        repo_id: cur?.repo_id || null,
        model: cur?.model_ref || null,
        strict: !!cur?.strict,
        base: cur?.branch || null,
        brief: brief || `Forked from ${cur?.name}. Check memory_slate and working_note_get for current state.`,
      });
      toast(`Forked ${cur?.name} -> ${forked.name}`, "secure");
      store.refetchAgents?.();
      go("agents", { id: forked.id });
      return true;
    } catch (e) {
      toast(String(e), "danger");
      return false;
    }
  };

  const handleForkAt = async (seq) => {
    try {
      const cur = a();
      const { transcript } = await rpc("agents.fork_context", { id: props.id, seq }, { local: true });
      const forked = await rpc("agents.spawn", {
        role: cur?.role || "worker",
        repo_id: cur?.repo_id || null,
        model: cur?.model_ref || null,
        strict: !!cur?.strict,
        base: cur?.branch || null,
        brief: `Forked from ${cur?.name} at an earlier message. Continue from the conversation below; nothing after it happened for you. Files are the current checkout, not rewound.\n\n${transcript}`,
      });
      toast(`Forked ${cur?.name} from that message -> ${forked.name}`, "secure");
      store.refetchAgents?.();
      go("agents", { id: forked.id });
    } catch (e) {
      toast(String(e), "danger");
    }
  };

  const handleEditAt = async (seq, newText, mode = "fork") => {
    if (mode === "resend") {
      return send(newText, []);
    }
    try {
      const cur = a();
      const priorSeq = Math.max(0, Number(seq) - 1);
      let transcript = "";
      if (priorSeq > 0) {
        const res = await rpc("agents.fork_context", { id: props.id, seq: priorSeq }, { local: true }).catch(() => null);
        transcript = (res?.transcript || "").trim();
      }
      const brief = transcript
        ? `Forked from ${cur?.name} right before an edited message. Treat the prior conversation below as context, then execute the updated request at the end.\n\n${transcript}\n\n---\nUpdated request:\n${newText}`
        : newText;
      const forked = await rpc("agents.spawn", {
        role: cur?.role || "worker",
        repo_id: cur?.repo_id || null,
        model: cur?.model_ref || null,
        strict: !!cur?.strict,
        base: cur?.branch || null,
        brief,
      });
      toast(`Forked with edited message -> ${forked.name}`, "secure");
      store.refetchAgents?.();
      go("agents", { id: forked.id });
      return true;
    } catch (e) {
      toast(String(e), "danger");
      return false;
    }
  };
  // Opened from a history search hit: scroll to the closest message at or before it.
  createEffect(() => {
    const seq = Number(params().seq || 0);
    if (!seq || !events().length) return;
    queueMicrotask(() => {
      const nodes = [...(document.querySelectorAll(".agent-view [data-seq]") || [])];
      const hit = nodes.filter((n) => Number(n.dataset.seq) <= seq).at(-1);
      if (!hit) return;
      hit.scrollIntoView({ block: "center" });
      hit.classList.add("search-hit");
      setTimeout(() => hit.classList.remove("search-hit"), 2400);
    });
  });

  return (
    <div class="agent-view">
      <div class="agent-head">
        <div class="agent-title">
          <span class="agent-title-name">{a()?.name}</span>
          <RoleBadge role={a()?.role} />
          <span class="agent-title-state"><Dot state={stateDot(state())} />{stateLabel(state())}</span>
        </div>
        <ModelPicker
          compact
          value={selectedModel()}
          lockedProvider={familyProvider()}
          onValue={changeModel}
          models={models() ?? []}
          providers={providers() ?? []}
          strict={!!a()?.strict}
          currentProvider={(a()?.model_ref || "").split("/")[0]}
          openRequest={pickModel()}
          onDismiss={backToComposer}
        />
        <Show when={nextModel()}><span class="small dim" role="status">Next turn</span></Show>
        <Show when={a()?.strict}><Badge tone="strict"><Icon name="shield" size={11} /> Strict</Badge></Show>
        <Show when={planLabel(planNow())}>
          <span role="status"><Badge tone="accent" title="Messages run as read-only plan turns until you approve">{planLabel(planNow())}</Badge></span>
        </Show>
        <Show when={isSessionAutoAllow(props.id)}>
          <button
            type="button"
            class="badge strict"
            style={{ cursor: "pointer", border: "1px solid rgba(245, 180, 84, 0.35)" }}
            title="Always allowing tool calls for this session. Click to turn off."
            onClick={() => { setAgentAutoAllow(props.id, false); toast(`Turned off auto-allow for ${a()?.name ?? "agent"}`, "info"); }}
          >
            <Icon name="shield" size={10} /> Auto-allow ×
          </button>
        </Show>
        <Show when={a()?.parent_id}>
          <span class="xs faint" style={{ cursor: "pointer" }} onClick={() => go("agents", { id: a().parent_id })}>
            ↳ coordinator: <b>{a()?.parent_name || "parent"}</b>
          </span>
        </Show>
        <Show when={a()?.branch}>
          <span class="mono xs faint ellipsis">{`${a()?.repo_name || ""}#${a()?.branch}`}</span>
        </Show>
        <div class="grow" />
        <div class="agent-tabs" role="tablist" aria-label="Agent view">
          <For each={[{ value: "chat", label: "Chat" }, { value: "terms", label: "Commands" }, { value: "changes", label: "Changes" }, { value: "info", label: "Details" }]}>
            {(t) => <button type="button" role="tab" aria-selected={tab() === t.value} class={tab() === t.value ? "on" : ""} onClick={() => setTab(t.value)}>{t.label}</button>}
          </For>
        </div>
        <div class="agent-inspect" role="group" aria-label="Inspector panel">
          <button type="button" class={`icon-btn ${aside() === "terminal" ? "on" : ""}`} aria-pressed={aside() === "terminal"} onClick={() => toggleAside("terminal")} title="Shell: live terminal alongside chat" aria-label="Shell">
            <Icon name="terminal" size={14} />
          </button>
          <button type="button" class={`icon-btn ${aside() === "browser" ? "on" : ""}`} aria-pressed={aside() === "browser"} onClick={() => toggleAside("browser")} title="Browser: isolated agent browser" aria-label="Browser">
            <Icon name="globe" size={14} /><Show when={browserPing()}><span class="ping" /></Show>
          </button>
          <button type="button" class={`icon-btn ${aside() === "surfaces" ? "on" : ""}`} aria-pressed={aside() === "surfaces"} onClick={() => toggleAside("surfaces")} title="Apps: isolated KiCad, DBeaver, Chromium" aria-label="Apps">
            <Icon name="layers" size={14} />
          </button>
          <button type="button" class={`icon-btn ${aside() === "context" ? "on" : ""}`} aria-pressed={aside() === "context"} onClick={() => toggleAside("context")} aria-label="Memory"
            title={memoryHint(a()) ? `Memory: ${Number(a()?.memory_count) || 0} memories${a()?.has_working_note ? " + working note" : ""}, injected automatically` : "Memory: workspace memory & notes"}>
            <Icon name="brain" size={14} />
          </button>
        </div>
        <Show when={live()} fallback={
          <Button size="sm" busy={isProvisioning()} disabled={isProvisioning()} onClick={handleResume}>
            <Show when={!isProvisioning()}><Icon name="play" size={11} /></Show>
            {isProvisioning() ? "Starting…" : "Resume"}
          </Button>
        }>
          <Show when={planNow()?.locked} fallback={
            <Button size="sm" title="Plan first: messages run read-only until you approve the plan" onClick={startPlan}>Plan</Button>
          }>
            <Button size="sm" variant="primary" title="Approve this plan revision and let the agent make changes" onClick={approvePlan}>{approveLabel(planNow())}</Button>
          </Show>
          <Button size="sm" onClick={() => rpc("agents.stop", { id: props.id }, { action: true }).catch((e) => toast(String(e), "danger"))}><Icon name="stop" size={11} /> Stop</Button>
        </Show>
        <Button size="sm" variant="ghost" title="Remove agent and clean up" onClick={remove}><Icon name="trash" size={12} /></Button>
      </div>
      <Show when={tab() === "chat" && ((a()?.kv?.requests ?? 0) > 0 || (a()?.kv?.pending_requests ?? 0) > 0 || tps() != null)}>
        <div style={{ padding: "6px 16px 0" }}>
          <KvTelemetryBar kv={a()?.kv} liveTps={tps()} compact />
        </div>
      </Show>
      <Show when={(a()?.children ?? []).length}>
        <div class="cluster-subbar">
          <span class="xs faint">Helpers ({a().children.length}):</span>
          <For each={a().children}>
            {(c) => (
              <button type="button" class="cluster-subpill" onClick={() => go("agents", { id: c.id })}>
                <Dot state={stateDot(c.state)} />
                <span>{c.name}</span>
                <RoleBadge role={c.role} />
              </button>
            )}
          </For>
        </div>
      </Show>
      <Show when={a()?.error}><div class="shield danger" style={{ margin: "8px 16px 0" }}><PlainError text={a().error} /></div></Show>
          <Show when={a()?.rate_limited && a()?.state === "idle"}><div class="shield" role="status" style={{ margin: "8px 16px 0" }}>{a().rate_limited.until ? `The model provider's rate limit stopped the last step. ${a().name} continues at ${new Date(a().rate_limited.until).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}, or when you send a message.` : `Stopped at the rate limit after several tries. Send a message to continue.`}</div></Show>
      <Show when={calmWarnings(a()?.warnings).length}>
        <div style={{ padding: "6px 16px 0" }}><WarningPills warnings={calmWarnings(a()?.warnings)} max={4} /></div>
      </Show>
      <PendingAgentPermissions agent={a()} events={events()} />
      <AccessApprovalBar agentId={props.id} agentName={a()?.name} repoId={a()?.repo_id} strict={!!a()?.strict} />
      <div class="agent-body">
        <div class="agent-main" ref={agentMain}>
          <Show when={tab() === "chat"}>
            <Show when={isProvisioning()}>
              <div class="agent-provisioning-banner" role="status">
                <Dot state="busy" />
                <span>Starting sandboxed runtime &amp; loading workspace context…</span>
              </div>
            </Show>
            <Show when={historyLoading()}><div class="history-loading small dim" role="status">Loading saved conversation…</div></Show>
            <Show when={historyError()}><div class="history-error shield danger" role="alert">Unable to load saved conversation: {historyError()} <Button size="sm" onClick={() => load(props.id, retryAfter)}>Retry history</Button></div></Show>
            <Show when={historyMore()}><div class="history-more small dim" role="status">More saved history is available. Showing loaded pages only. <Button size="sm" disabled={historyLoading()} onClick={() => load(props.id, historyCursor())}>Load more history</Button></div></Show>
            <Conversation agent={a()?.name} events={events()} busy={busy()} readOnly={!live()} loadAttachment={agentAttachmentLoader(props.id)} onForkAt={handleForkAt} onEditAt={handleEditAt} emptyText={historyLoading() ? "Loading saved conversation…" : historyError() ? "History could not be loaded. Retry above." : isProvisioning() ? "Starting agent…" : live() ? "Send the first message to start." : "No saved messages. This agent is stopped. Resume it to continue."}
              externalApprovals />
            <Composer draftKey={`agent:${props.id}`} mentionTarget={a()?.worktree_id ? { worktree_id: a().worktree_id } : null} dropTarget={() => agentMain} onSend={send} busy={busy()} disabled={!live()}
              onQueue={queue} onSteer={steer} queued={((queued.state === "ready" || queued.state === "refreshing") ? queued.latest : null) ?? []} queueTarget={a()?.name}
              onTakeQueued={(q) => rpc("agents.queue_take", { id: props.id, item: q.id }).then((r) => r?.text).catch((e) => { toast(String(e), "danger"); return null; })}
              onRemoveQueued={(q) => rpc("agents.queue_remove", { id: props.id, item: q.id }).catch((e) => toast(String(e), "danger"))} onCancel={() => rpc("agents.cancel", { id: props.id }, { action: true }).catch((e) => toast(String(e), "danger"))}
              effort={effort()} speed={effortSpeed(effort())} effortOptions={activeModel()?.effort_details ?? []} effortPending={effortPending()} onEffort={changeEffort} onSpeed={changeEffort} onSlashModel={handleSlashModel}
              onSlashContext={() => setAside("context")} onSlashRemember={handleSlashRemember} onSlashFork={handleSlashFork} onSlashCompact={(focus) => rpc("agents.compact", { id: props.id, ...(focus ? { focus } : {}) }, { action: true }).then((r) => toast(r?.compacted === 0 ? "Nothing to compact yet." : "Context compacted.", "success")).catch((e) => { toast(String(e), "danger"); return false; })}
              placeholder={live() ? `Message ${a()?.name ?? ""}… (/ for commands, @ for files)` : isProvisioning() ? "Starting agent…" : "Stopped"} />
          </Show>
          <Show when={tab() === "terms"}><Terminals id={props.id} /></Show>
          <Show when={tab() === "changes"}><Changes id={props.id} agent={a()} onOpenShell={() => setAside("terminal")} /></Show>
          <Show when={tab() === "info" && infoNow()}><Details agent={infoNow()} onRefetch={refetch} /></Show>
        </div>
        <div class="agent-aside" classList={{ hidden: aside() === "none" }} style={{ width: `${asideW()}px` }}>
          <div class="aside-grip" onPointerDown={drag} title="Drag to resize" />
          <Show when={aside() !== "none"}>
            <div class="aside-header">
              <Icon name={aside() === "terminal" ? "terminal" : aside() === "browser" ? "globe" : aside() === "surfaces" ? "layers" : "brain"} size={13} />
              <span class="grow">{aside() === "terminal" ? "Shell" : aside() === "browser" ? "Browser" : aside() === "surfaces" ? "Apps" : "Memory & Context"}</span>
              <button type="button" class="icon-btn" onClick={() => setAside("none")} title="Close inspector panel" aria-label="Close inspector panel">
                <Icon name="x" size={13} />
              </button>
            </div>
          </Show>
          <Show when={aside() === "terminal"}>
            <div class="aside-body">
              <Suspense fallback={<div class="small dim" role="status">Loading terminals…</div>}>
                <AgentTerminals id={props.id} name={a()?.name ?? ""} live={live()} active={screenVisible() && aside() === "terminal"} />
              </Suspense>
            </div>
          </Show>
          <Show when={aside() === "browser"}>
            <div class="aside-body">
              <Suspense fallback={<div class="small dim" role="status">Loading browser…</div>}>
                <AgentBrowser agent={props.id} name={a()?.name} strict={a()?.strict} provider={a()?.model_ref?.split("/")[0]} active={screenVisible() && aside() === "browser"} visible={screenVisible() && aside() === "browser"} onActivity={() => setBrowserPing(true)} />
              </Suspense>
            </div>
          </Show>
          <Show when={aside() === "surfaces"}>
            <div class="aside-body">
              <Suspense fallback={<div class="small dim" role="status">Loading isolated apps…</div>}>
                <AgentSurfaces agentId={props.id} repoId={a()?.repo_id} />
              </Suspense>
            </div>
          </Show>
          <Show when={aside() === "context"}>
            <div class="aside-body">
              <Suspense fallback={<div class="small dim" role="status">Loading context slate…</div>}>
                <AgentContext agentId={props.id} name={a()?.name} repoId={a()?.repo_id} repoName={a()?.repo_name} modelRef={a()?.model_ref} strict={!!a()?.strict} />
              </Suspense>
            </div>
          </Show>
        </div>
      </div>
      <Show when={removeReview()}>
        {(rev) => {
          const patchLines = () => {
            const raw = rev().diff?.patch || "";
            if (!raw) return [];
            return raw.split("\n").slice(0, 260).map((line) => {
              let kind = "ctx";
              if (line.startsWith("diff --git") || line.startsWith("+++ ") || line.startsWith("--- ")) kind = "file";
              else if (line.startsWith("@@")) kind = "hunk";
              else if (line.startsWith("+")) kind = "add";
              else if (line.startsWith("-")) kind = "del";
              return { kind, line };
            });
          };
          const st = () => rev().status;
          const totalPatchLines = () => (rev().diff?.patch ? rev().diff.patch.split("\n").length : 0);
          return (
            <Modal open onClose={() => !removingForce() && setRemoveReview(null)} title={`Discard unsaved changes in ${rev().name}?`} width={720}>
              <div class="col" style={{ gap: "12px" }}>
                <div class="row" style={{ "flex-wrap": "wrap", gap: "6px" }}>
                  <Show when={rev().branch}><Badge>{rev().branch}</Badge></Show>
                  <Show when={(st()?.dirty_files?.length ?? 0) > 0}>
                    <Badge tone="strict">{st().dirty_files.length} uncommitted file{st().dirty_files.length === 1 ? "" : "s"}</Badge>
                  </Show>
                  <Show when={(st()?.unpushed_commits ?? 0) > 0}>
                    <Badge tone="danger">{st().unpushed_commits} unpushed commit{st().unpushed_commits === 1 ? "" : "s"}</Badge>
                  </Show>
                  <Show when={(st()?.unmerged_commits ?? 0) > 0 && !(st()?.unpushed_commits > 0)}>
                    <Badge tone="strict">{st().unmerged_commits} unmerged commit{st().unmerged_commits === 1 ? "" : "s"}</Badge>
                  </Show>
                </div>
                <p class="small dim" style={{ margin: 0 }}>
                  {rev().reason} Deleting will permanently remove this agent's worktree and <code class="mono">philium/*</code> branch.
                </p>
                <Show when={rev().loading}>
                  <div class="xs dim" role="status">Loading git diff…</div>
                </Show>
                <Show when={!rev().loading && rev().diff?.stat?.trim()}>
                  <pre class="remove-diff-stat">{rev().diff.stat.trim()}</pre>
                </Show>
                <Show when={!rev().loading && patchLines().length > 0}>
                  <div class="remove-diff-box">
                    <div class="diff-lines">
                      <For each={patchLines()}>
                        {(r) => <div class={`diff-line diff-line-${r.kind}`}>{r.line || " "}</div>}
                      </For>
                    </div>
                    <Show when={totalPatchLines() > 260 || rev().diff?.truncated}>
                      <div class="remove-diff-foot xs faint">
                        Showing first 260 of {totalPatchLines()} diff lines.
                      </div>
                    </Show>
                  </div>
                </Show>
                <div class="row" style={{ "justify-content": "flex-end", gap: "8px", "margin-top": "4px" }}>
                  <Button variant="ghost" disabled={removingForce()} onClick={() => setRemoveReview(null)}>Keep worktree</Button>
                  <Button variant="danger" busy={removingForce()} onClick={confirmForceRemove}>Discard &amp; delete worktree</Button>
                </div>
              </div>
            </Modal>
          );
        }}
      </Show>
    </div>
  );
}

function AgentGridCard(props) {
  const a = () => props.agent;
  const [events, setEvents] = createSignal([]);
  const [text, setText] = createSignal("");
  const [sending, setSending] = createSignal(false);
  let generation = 0;

  const load = async (id) => {
    const req = ++generation;
    const cached = agentEventsCache.get(id);
    const after = cached?.length ? (cached.at(-1)?.seq ?? 0) : 0;
    if (cached?.length) setEvents(cached);
    try {
      const evs = await rpc("agents.events", { id, after, limit: 5000 }, { local: true });
      if (req === generation && Array.isArray(evs)) {
        setEvents((cur) => {
          const next = mergeEvents(cur, evs);
          agentEventsCache.set(id, next);
          return next;
        });
      }
    } catch {}
  };

  onCleanup(() => generation++);
  createEffect(on(() => a()?.id, (id) => { if (id) load(id); }));
  useVisibleEvent("agents:events", (p) => {
    const id = a()?.id;
    if (!id || p.id !== id) return;
    setEvents((cur) => {
      const next = mergeEvents(cur, p.events ?? []);
      agentEventsCache.set(id, next);
      return next;
    });
  }, { onResume: () => { const id = a()?.id; if (id) catchUp(id, events, setEvents, () => a()?.id === id); } });

  const live = () => !!a()?.live;
  const busy = () => ["running", "waiting"].includes(a()?.state);

  const send = async (e) => {
    e?.preventDefault();
    const msg = text().trim();
    if (!msg || !live() || sending()) return;
    setSending(true);
    try {
      if (busy()) {
        await rpc("agents.queue_add", { id: a().id, text: msg, images: [] }, { action: true });
        toast(`Queued for ${a().name}: sent when this step ends`, "info");
      } else await rpc("agents.send", { id: a().id, text: msg, images: [] }, { action: true });
      setText("");
    } catch (err) {
      toast(sendError(err), "danger");
    } finally {
      setSending(false);
    }
  };


  return (
    <div
      class={`agent-card role-card-${a()?.role || "worker"} ${props.needsToolApproval || (props.pendingAccess ?? 0) > 0 ? "needs-you" : busy() ? "active" : ""}`}
      data-agent-card={a()?.name}
    >
      <div class="agent-card-head" onClick={() => props.onOpen?.(a().id)}>
        <Dot state={stateDot(props.needsToolApproval ? "waiting" : a()?.state)} />
        <AgentChip name={a()?.name} />
        <RoleBadge role={a()?.role} />
        <span class="xs dim">{stateLabel(props.needsToolApproval ? "waiting" : a()?.state)}</span>
        <KvBadge kv={a()?.kv} />
        <Show when={a()?.strict}><Badge tone="strict">Strict</Badge></Show>
        <Show when={(props.pendingAccess ?? 0) > 0}><Badge tone="strict">Access request</Badge></Show>
        <Show when={props.needsToolApproval}><Badge tone="strict">Needs you</Badge></Show>
        <Show when={a()?.parent_name}><span class="xs faint" title={`Helper of ${a().parent_name}`}>↳ {a().parent_name}</span></Show>
        <Show when={(a()?.children_count ?? 0) > 0}><span class="xs faint" title="Helpers">◈ {a().children_count}</span></Show>
        <span class="xs faint ellipsis grow" title={a()?.task_title || a()?.branch || a()?.model_ref}>
          {a()?.repo_name ? `${a().repo_name}${a().branch ? `@${a().branch}` : ""}` : (a()?.task_title || a()?.branch || a()?.model_ref)}
        </span>
        <span class="mono xs faint">{(a()?.model_ref ?? "").split("/").pop()}</span>
        <div class="row gap-4" onClick={(e) => e.stopPropagation()}>
          <Show when={a()?.role === "orchestrator"}>
            <Button size="sm" variant="ghost" onClick={() => props.onSpawnChild?.(a())} title="Add helper under this coordinator">
              <Icon name="plus" size={11} />
            </Button>
          </Show>
          <Show when={live()} fallback={
            <Button size="sm" onClick={() => rpc("agents.resume", { id: a().id }, { action: true }).catch((e) => toast(String(e), "danger"))} title="Resume agent">
              <Icon name="play" size={11} />
            </Button>
          }>
            <Show when={busy()}>
              <Button size="sm" onClick={() => rpc("agents.cancel", { id: a().id }, { action: true }).catch((e) => toast(String(e), "danger"))} title="Cancel current turn">
                Cancel
              </Button>
            </Show>
            <Button size="sm" onClick={() => rpc("agents.stop", { id: a().id }, { action: true }).catch((e) => toast(String(e), "danger"))} title="Stop agent">
              <Icon name="stop" size={11} />
            </Button>
          </Show>
          <Button size="sm" variant="ghost" onClick={() => props.onOpen?.(a().id)} title="Open full workspace (shell, browser, diff)">
            <Icon name="external" size={12} />
          </Button>
        </div>
      </div>
      <AgentProgressPanel agent={a()} />
      <Show when={calmWarnings(a()?.warnings).length}>
        <div class="agent-card-warnings">
          <WarningPills warnings={calmWarnings(a()?.warnings)} max={3} />
        </div>
      </Show>
      <Show when={a()?.error}><div class="shield danger xs" style={{ margin: "6px 10px 0" }}>{a().error}</div></Show>
      <PendingAgentPermissions agent={a()} events={events()} />
      <div class="agent-card-body">
        <Conversation
          agent={a()?.name}
          events={events()}
          busy={busy()}
          readOnly={!live()}
          loadAttachment={agentAttachmentLoader(a().id)}
          emptyText={live() ? `Send a message to ${a()?.name} below.` : "Stopped. Press play to resume."}
          externalApprovals
        />
      </div>
      <form class="agent-card-foot" onSubmit={send}>
        <input
          type="text"
          class="input agent-card-input"
          value={text()}
          disabled={!live() || sending()}
          placeholder={live() ? `Message ${a()?.name}…` : `${a()?.name} is stopped`}
          onInput={(e) => setText(e.currentTarget.value)}
        />
        <Button size="sm" variant="primary" type="submit" disabled={!live() || sending() || !text().trim()}>
          <Icon name="send" size={12} />
        </Button>
      </form>
    </div>
  );
}

/** Ultra-dense tile for Fleet Heatmap view (100+ agents on screen). */
function FleetHeatmapTile(props) {
  const a = () => props.agent;
  const state = () => props.needsToolApproval ? "waiting" : a()?.state;
  const warnings = () => a()?.warnings ?? [];
  return (
    <div
      class={`fleet-tile state-${state()} ${warnings().length ? "has-warning" : ""}`}
      onClick={() => props.onOpen?.(a().id)}
      title={`${a()?.name} (${roleLabel(a()?.role)}) · ${stateLabel(state())}${a()?.repo_name ? ` · ${a().repo_name}` : ""}${a()?.branch ? `@${a().branch}` : ""}`}
    >
      <div class="fleet-tile-top">
        <Dot state={stateDot(state())} />
        <AgentChip name={a()?.name} />
        <RoleBadge role={a()?.role} />
        <div class="grow" />
        <KvBadge kv={a()?.kv} />
      </div>
      <div class="fleet-tile-mid xs faint ellipsis">
        {a()?.repo_name ? `${a().repo_name}${a().branch ? `@${a().branch}` : ""}` : (a()?.task_title || (a()?.model_ref ?? "").split("/").pop())}
      </div>
      <AgentProgressLine agent={a()} />
      <Show when={warnings().length}>
        <WarningPills warnings={warnings()} compact max={2} />
      </Show>
      <div class="fleet-tile-foot" onClick={(e) => e.stopPropagation()}>
        <span class="xs faint">{stateLabel(state())}</span>
        <Show when={a()?.parent_name}><span class="xs faint">↳{a().parent_name}</span></Show>
        <div class="grow" />
        <Show when={a()?.live} fallback={
          <button type="button" class="fleet-mini-btn" onClick={() => rpc("agents.resume", { id: a().id }, { action: true }).catch((e) => toast(String(e), "danger"))} title="Resume">▶</button>
        }>
          <button type="button" class="fleet-mini-btn" onClick={() => rpc("agents.stop", { id: a().id }, { action: true }).catch((e) => toast(String(e), "danger"))} title="Stop">■</button>
        </Show>
      </div>
    </div>
  );
}

/** Quick Mission Dispatch Bar: 1-line launch for a Coordinator or Agent. */
function MissionDispatchBar(props) {
  const store = useStore();
  const repos = store.repos;
  const labels = createMemo(() => repoLabels(repos() ?? []));
  const [repo, setRepo] = createSignal(spawnRepoDefault(props.preset, activeRepoId()));
  createEffect(on(activeRepoId, (id) => setRepo(spawnRepoDefault(props.preset, id)), { defer: true }));
  const [role, setRole] = createSignal("orchestrator");
  const [brief, setBrief] = createSignal("");
  const [busy, setBusy] = createSignal(false);

  const dispatch = async (e) => {
    e?.preventDefault();
    const text = brief().trim();
    if (!text || busy()) return;
    setBusy(true);
    try {
      const a = await rpc("agents.spawn", {
        role: role(),
        repo_id: repo() || null,
        brief: text,
      });
      setBrief("");
      toast(`Dispatched ${roleLabel(role())} ${a.name}`, "secure");
      props.onSpawned?.(a);
    } catch (err) {
      toast(String(err), "danger");
    } finally {
      setBusy(false);
    }
  };

  return (
    <form class="mission-dispatch-bar" onSubmit={dispatch}>
      <select class="select mission-select" value={role()} onChange={(e) => setRole(e.currentTarget.value)} aria-label="Agent role">
        <option value="orchestrator">Coordinator (Splits work)</option>
        <option value="worker">Agent (Single worker)</option>
        <option value="reviewer">Reviewer (Audits diffs &amp; PRs)</option>
      </select>
      <select class="select mission-select" value={repo()} onChange={(e) => setRepo(e.currentTarget.value)} aria-label="Target repository">
        <option value="">No workspace (scratch folder)</option>
        <For each={repos() ?? []}>{(r) => <option value={r.id} selected={repo() === r.id}>{labels().get(r.id)}</option>}</For>
      </select>
      <input
        type="text"
        class="input mission-input"
        value={brief()}
        disabled={busy()}
        onInput={(e) => setBrief(e.currentTarget.value)}
        placeholder="Describe a task or goal…"
      />
      <Button size="sm" variant="primary" type="submit" busy={busy()} disabled={!brief().trim()}>
        <Icon name="send" size={12} /> Dispatch
      </Button>
    </form>
  );
}

export default function Agents() {
  const store = useStore();
  const list = store.agents;
  const refetch = store.refetchAgents;
  const screenVisible = typeof useScreenVisible === "function" ? useScreenVisible() : () => true;
  const [spawn, setSpawn] = createSignal(null);
  const [leftovers, setLeftovers] = createSignal([]);
  const [bulkReview, setBulkReview] = createSignal(null);
  const [bulkForceBusy, setBulkForceBusy] = createSignal(false);
  const [finishedOpen, setFinishedOpen] = createSignal(false);
  const [listLimit, setListLimit] = createSignal(50);
  const pendingByAgent = createMemo(() => pendingAccessByAgent(store.pendingAccess()));
  const needsToolApproval = (a) => agentNeedsToolApproval(a, store.agentApprovals());
  const needsYou = (a) => agentNeedsUser(a, pendingByAgent(), store.agentApprovals());
  const scoped = createMemo(() => workspaceAgents(list() ?? [], activeRepoId(), store.repos() ?? []));
  // Stopped or failed agents in the active workspace scope: what they found stays in Review and Board after they go.
  const finished = createMemo(() => scoped().filter((a) => a.state === "stopped" || a.state === "failed"));
  // Matches agents::INTERRUPTED: agents that were mid-turn when Philium quit.
  const interruptedCount = () => finished().filter((a) => /^Philium quit while this agent was working/.test(a.error || "")).length;
  async function resumeInterrupted() {
    const r = await rpc("agents.resume_interrupted", {}, { action: true }).catch((e) => ({ error: String(e) }));
    if (r?.error) return toast(r.error, "danger");
    toast(`Resuming ${r.resuming} agent${r.resuming === 1 ? "" : "s"}, a few at a time`, "good");
    refetch?.();
  }
  // One bulk removal, shared by "Remove finished" and a picked selection. Agents the backend
  // could not clean up are explained with the real reason, and a confirmed retry also takes
  // the leads their helpers were blocking.
  async function loadBulkItemDiff(idx, item) {
    if (!item?.worktree_id || item.loaded || item.loading) return;
    setBulkReview((prev) => prev ? {
      ...prev,
      items: prev.items.map((x, i) => i === idx ? { ...x, loading: true } : x),
    } : null);
    const [st, df] = await Promise.all([
      rpc("workspace.worktree_status", { id: item.worktree_id }, { local: true }).catch(() => null),
      rpc("workspace.diff", { worktree_id: item.worktree_id }, { local: true }).catch(() => null),
    ]);
    setBulkReview((prev) => prev ? {
      ...prev,
      items: prev.items.map((x, i) => i === idx ? { ...x, loading: false, loaded: true, status: st, diff: df } : x),
    } : null);
  }

  async function removeAgents(scope, ids) {
    const r = await rpc("agents.remove_many", { scope, ids }, { action: true }).catch((e) => ({ error: String(e) }));
    if (r.error) { toast(r.error, "bad"); return null; }
    const removed = [...(r.removed ?? [])];
    const left = [...(r.left ?? [])];
    const kept = r.kept ?? [];
    if (r.unsaved?.length) {
      const byId = new Map((list() || []).map((a) => [a.id, a]));
      const byName = new Map((list() || []).map((a) => [a.name, a.id]));
      const retry = [...r.unsaved.map((u) => u.id), ...kept.map((n) => byName.get(n)).filter(Boolean)];
      const items = r.unsaved.map((u) => {
        const meta = byId.get(u.id);
        return {
          id: u.id,
          name: u.name,
          reason: u.reason || "Worktree has unsaved changes.",
          branch: meta?.branch || "",
          worktree_id: meta?.worktree_id || null,
          loading: false,
          loaded: false,
          status: null,
          diff: null,
        };
      });
      setBulkReview({ items, activeIdx: 0, retry, removedCount: removed.length, left });
      if (items[0]?.worktree_id) loadBulkItemDiff(0, items[0]);
      if (removed.length) refetch?.();
      return r;
    }
    toast(`Removed ${removed.length} agent${removed.length === 1 ? "" : "s"}${kept.length ? `; kept ${kept.join(", ")}` : ""}`, removed.length ? "good" : "bad");
    if (left.length) setLeftovers(left);
    refetch?.();
    return r;
  }

  async function confirmBulkForceRemove() {
    const rev = bulkReview();
    if (!rev || bulkForceBusy()) return;
    setBulkForceBusy(true);
    try {
      const r2 = await rpc("agents.remove_many", { scope: "selected", force: true, ids: rev.retry }, { action: true }).catch((e) => ({ error: String(e) }));
      if (r2.error) { toast(r2.error, "bad"); return; }
      const totalRemoved = rev.removedCount + (r2.removed?.length ?? 0);
      const allLeft = [...rev.left, ...(r2.left ?? [])];
      const stillKept = [...(r2.kept ?? []), ...(r2.unsaved ?? []).map((u) => u.name)];
      setBulkReview(null);
      toast(`Removed ${totalRemoved} agent${totalRemoved === 1 ? "" : "s"}${stillKept.length ? `; kept ${stillKept.join(", ")}` : ""}`, totalRemoved ? "good" : "bad");
      if (allLeft.length) setLeftovers(allLeft);
      refetch?.();
    } finally {
      setBulkForceBusy(false);
    }
  }
  async function removeFinished() {
    const targets = finished();
    const ids = targets.map((a) => a.id);
    const names = targets.map((a) => a.name);
    if (!ids.length) return;
    if (!(await confirm(`Remove ${names.length} finished agent${names.length === 1 ? "" : "s"}?`, `${names.join(", ")}. Their folders and saved history go; what they found stays in Review and Board. Agents that are working or waiting for you stay.`, { danger: true, ok: "Remove" }))) return;
    await removeAgents("finished", ids);
  }
  // Everything in this workspace, working or not, with their worktrees, folders and processes.
  async function removeAll() {
    const targets = scoped();
    if (!targets.length) return;
    const names = targets.map((a) => a.name);
    if (!(await confirm(`Remove all ${names.length} agent${names.length === 1 ? "" : "s"}?`, `${names.join(", ")}. Working agents are stopped. Their worktrees, folders and processes go; what they found stays in Review and Board. An Improve Philium change still in progress stays.`, { danger: true, ok: "Remove all" }))) return;
    await removeAgents("all", targets.map((a) => a.id));
  }
  // Picked in the list with ⌘-click (or Ctrl), a range with Shift: removed together.
  const [picked, setPicked] = createSignal([]);
  let anchor = null;
  function pickRow(e, id) {
    const order = tree().map((x) => x.a.id);
    if (e.metaKey || e.ctrlKey) {
      setPicked((p) => (p.includes(id) ? p.filter((x) => x !== id) : [...p, id]));
      anchor = id;
    } else if (e.shiftKey && anchor && order.includes(anchor)) {
      const [i, j] = [order.indexOf(anchor), order.indexOf(id)].sort((x, y) => x - y);
      setPicked((p) => [...new Set([...p, ...order.slice(i, j + 1)])]);
    } else {
      setPicked([]);
      anchor = id;
      go("agents", { id });
    }
  }
  async function removePicked() {
    const all = list() || [];
    const allIds = new Set(all.map((a) => a.id));
    const ids = picked().filter((id) => allIds.has(id));
    if (!ids.length) return;
    // Helpers go with their lead; say so before anything is removed.
    const going = new Set(ids);
    for (let grew = true; grew; ) {
      grew = false;
      for (const a of all) if (a.parent_id && going.has(a.parent_id) && !going.has(a.id)) { going.add(a.id); grew = true; }
    }
    const agents = all.filter((a) => going.has(a.id));
    const working = agents.filter((a) => ["running", "provisioning", "waiting"].includes(a.state));
    const helpers = agents.length - ids.length;
    const what = `${agents.map((a) => a.name).join(", ")}.${helpers ? ` That includes ${helpers} helper${helpers === 1 ? "" : "s"} of the ones you picked.` : ""}${working.length ? ` ${working.map((a) => a.name).join(", ")} ${working.length === 1 ? "is" : "are"} working and will be stopped.` : ""} Their folders and saved history go; what they found stays in Review and Board.`;
    if (!(await confirm(`Remove ${agents.length} agent${agents.length === 1 ? "" : "s"}?`, what, { danger: true, ok: "Remove" }))) return;
    if (!(await removeAgents("selected", ids))) return;
    setPicked([]);
    if (selected() && !(list() || []).some((a) => a.id === selected())) go("agents", {});
  }
  const onKey = (e) => {
    if (!screenVisible() || (typeof route === "function" && route() !== "agents")) return;
    if (!picked().length || e.target?.closest?.("input, textarea, select, [contenteditable=true]")) return;
    if (e.key === "Delete" || e.key === "Backspace") { e.preventDefault(); removePicked(); }
    else if (e.key === "Escape") setPicked([]);
  };
  if (typeof window !== "undefined") {
    window.addEventListener("keydown", onKey);
    onCleanup(() => window.removeEventListener("keydown", onKey));
  }
  const [filter, setFilter] = createSignal("all");
  const [search, setSearch] = createSignal("");
  // Search across every agent's saved conversation, debounced and read-only.
  const [historyQuery, setHistoryQuery] = createSignal("");
  const [historyHits, setHistoryHits] = createSignal(null);
  let historyTimer;
  const runHistorySearch = (q) => {
    setHistoryQuery(q);
    clearTimeout(historyTimer);
    if (!q.trim()) return setHistoryHits(null);
    historyTimer = setTimeout(async () => {
      const hits = await rpc("agents.search_history", { query: q, limit: 50 }, { local: true }).catch((e) => ({ error: String(e) }));
      if (historyQuery() === q) setHistoryHits(hits);
    }, 200);
  };
  onCleanup(() => clearTimeout(historyTimer));
  const savedMode = localStorage.getItem("agents.viewMode");
  const initialMode = savedMode === "grid" || savedMode === "fleet" ? savedMode : "split";
  const [viewMode, setViewModeRaw] = createSignal(initialMode);
  const setViewMode = (m) => { setViewModeRaw(m); localStorage.setItem("agents.viewMode", m); };
  createEffect(() => {
    if (params().focusOwner && params().id) {
      setFilter('all'); setSearch(''); setViewModeRaw('split');
    }
    if (params().spawn) {
      setSpawn(typeof params().spawn === "object" ? params().spawn : {});
    }
  });

  let searchEl;
  const switchAgent = (dir) => {
    const ids = filtered().map((a) => a.id);
    const next = ids[cycle(ids.indexOf(selected()), ids.length, dir)];
    if (next) go("agents", { id: next });
  };
  const focusPane = (dir) => {
    const inputs = [...document.querySelectorAll(".agent-card-input, .conversation textarea")].filter((el) => !el.disabled);
    const el = inputs[cycle(inputs.indexOf(document.activeElement), inputs.length, dir)];
    el?.focus();
  };
  const shortcutActions = {
    "agent.new": () => setSpawn({}),
    "agent.next": () => switchAgent(1),
    "agent.prev": () => switchAgent(-1),
    "agent.split": () => setViewMode("split"),
    "agent.grid": () => setViewMode("grid"),
    "pane.next": () => focusPane(1),
    "pane.prev": () => focusPane(-1),
    "agent.search": () => searchEl?.focus(),
  };
  const onShortcut = (e) => {
    if (!screenVisible() || (typeof route === "function" && route() !== "agents") || spawn()) return;
    const run = shortcutActions[matchShortcut(e)];
    if (run) { e.preventDefault(); run(); }
  };
  if (typeof window !== "undefined") {
    window.addEventListener("keydown", onShortcut);
    onCleanup(() => window.removeEventListener("keydown", onShortcut));
  }

  const unregisterCommands = registerCommands([
    { id: "agent.new", label: "New agent or coordinator", kbd: shortcutLabel("agent.new"), run: () => setSpawn({}) },
    { id: "agent.next", label: "Agents: Next agent", kbd: shortcutLabel("agent.next"), run: () => switchAgent(1) },
    { id: "agent.prev", label: "Agents: Previous agent", kbd: shortcutLabel("agent.prev"), run: () => switchAgent(-1) },
    { id: "agent.search", label: "Agents: Search", kbd: shortcutLabel("agent.search"), run: () => searchEl?.focus() },
    { id: "agent.split", label: "Agents: Focus view", kbd: shortcutLabel("agent.split"), run: () => setViewMode("split") },
    { id: "agent.grid", label: "Agents: Grid view", kbd: shortcutLabel("agent.grid"), run: () => setViewMode("grid") },
    { id: "agent.fleet", label: "Agents: Fleet view", run: () => setViewMode("fleet") },
  ]);
  if (typeof onCleanup === "function" && unregisterCommands) onCleanup(unregisterCommands);

  const filtered = createMemo(() => {
    const q = search().trim().toLowerCase();
    return scoped().filter((a) => {
      if (filter() === "live" && !a.live) return false;
      if (filter() === "waiting" && !needsYou(a)) return false;
      if (filter() === "warnings" && !(a.warnings ?? []).some((w) => w.severity !== "info")) return false;
      if (q) {
        const roleText = a.role === "orchestrator" ? "coordinator" : a.role === "reviewer" ? "reviewer" : "agent";
        const hay = `${a.name} ${roleText} ${a.role || ""} ${a.repo_name || ""} ${a.branch || ""} ${a.task_title || ""}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
  });

  // Tree order: parents first, children indented beneath.
  const tree = createMemo(() => {
    const all = filtered();
    const ids = new Set(all.map((x) => x.id));
    const byParent = new Map();
    for (const a of all) {
      const p = a.parent_id && ids.has(a.parent_id) ? a.parent_id : null;
      if (!byParent.has(p)) byParent.set(p, []);
      byParent.get(p).push(a);
    }
    const out = [];
    const walk = (p, d) => (byParent.get(p) ?? []).forEach((a) => { out.push({ a, d }); walk(a.id, d + 1); });
    walk(null, 0);
    return out;
  });

  const selected = createMemo(() => {
    const requested = params().id;
    if (requested && list() && !list().some((a) => a.id === requested)) return requested;
    return selectedAgentId(tree().map(({ a }) => a), requested);
  });

  const telemetry = createMemo(() => {
    const l = scoped();
    let totalIn = 0, totalCached = 0, warnings = 0, clashes = 0;
    const allAlerts = [];
    for (const a of l) {
      totalIn += a.kv?.input_tokens || 0;
      totalCached += a.kv?.cached_tokens || 0;
      for (const w of a.warnings ?? []) {
        if (w.severity === "info") continue;
        warnings++;
        if (w.kind === "clash") clashes++;
        allAlerts.push({ agent: a, warning: w });
      }
    }
    const kvPct = totalIn > 0 ? Math.round((totalCached * 100) / totalIn) : 0;
    return {
      total: l.length,
      working: l.filter((a) => a.live && a.state === "running" && !needsToolApproval(a)).length,
      waiting: l.filter((a) => needsYou(a)).length,
      strict: l.filter((a) => a.strict).length,
      orchestrators: l.filter((a) => a.role === "orchestrator").length,
      kvPct,
      totalIn,
      totalCached,
      warnings,
      clashes,
      allAlerts,
    };
  });

  const openAgentFocus = (id) => {
    setViewMode("split");
    go("agents", { id });
  };

  const pendingTools = createMemo(() => scoped().filter((a) => a.live).flatMap((a) =>
    (store.agentApprovals()?.[a.id] ?? []).map((request) => ({ agent: a, request })),
  ));
  const [batchBusy, setBatchBusy] = createSignal(false);
  const approveAllWaiting = async () => {
    const snapshot = pendingTools();
    if (!snapshot.length || batchBusy()) return;
    setBatchBusy(true);
    try {
      const ok = await confirm(
        `Approve ${snapshot.length} tool request${snapshot.length === 1 ? "" : "s"} once?`,
        snapshot.map(({ agent, request }) => `${agent.name} · ${request.action} ${request.resource}`).join("\n"),
        { ok: "Approve once" },
      );
      if (!ok) return;
      const results = await Promise.allSettled(snapshot.map(({ agent, request }) => rpc("agents.permission", {
        id: agent.id, request_id: request.request_id, decision: "approve", scope: "once",
      }, { local: true })));
      const approved = results.filter((result) => result.status === "fulfilled").length;
      toast(`Approved ${approved} of ${snapshot.length} requests`, approved === snapshot.length ? "secure" : "warn");
      await store.refetchAgentApprovals();
    } finally {
      setBatchBusy(false);
    }
  };

  return (
    <Page title="Agents" headerClass="agents-page-head" flush
      sub={
        <Show when={scoped().length}>
          <span class="fleet-sub-telemetry">
            <span>{telemetry().working} working · {telemetry().total} agents</span>
            <Show when={telemetry().waiting > 0}>
              <span>· {telemetry().waiting} need you</span>
            </Show>
            <Show when={telemetry().warnings > 0}>
              <button type="button" class="warn-text link-btn" title="Show agents with warnings" onClick={() => { setViewMode("split"); setFilter("warnings"); }}>· {telemetry().warnings} warning{telemetry().warnings === 1 ? "" : "s"}</button>
            </Show>
          </span>
        </Show>
      }
      actions={<div class="row" style={{ gap: "8px", "flex-wrap": "wrap" }}>
        <Show when={scoped().length}>
          <Show when={viewMode() !== "split"}>
            <input
              ref={searchEl}
              type="search"
              class="input fleet-search"
              placeholder="Filter agents…"
              value={search()}
              onInput={(e) => setSearch(e.currentTarget.value)}
            />
          </Show>
          <input
            type="search"
            class="input fleet-search"
            placeholder="Search conversations…"
            aria-label="Search all agent conversations"
            value={historyQuery()}
            onInput={(e) => runHistorySearch(e.currentTarget.value)}
            onKeyDown={(e) => { if (e.key === "Escape") runHistorySearch(""); }}
          />
          <Show when={viewMode() !== "split"}>
            <AgentFilter filter={filter()} setFilter={(v) => { setFilter(v); if (v === "all") setFinishedOpen(true); }} telemetry={telemetry()} />
          </Show>
          <div class="view-switch" role="group" aria-label="Layout">
            <For each={[{ value: "split", label: "Focus", icon: "chat" }, { value: "grid", label: "Grid", icon: "grid" }, { value: "fleet", label: "Fleet", icon: "layers" }]}>
              {(m) => <button type="button" class={`icon-btn ${viewMode() === m.value ? "on" : ""}`} aria-pressed={viewMode() === m.value} title={`${m.label} layout`} aria-label={m.label} onClick={() => setViewMode(m.value)}><Icon name={m.icon} size={14} /></button>}
            </For>
          </div>
          <Menu
            title="Manage agents"
            items={[
              { label: `Remove finished (${finished().length})`, disabled: !finished().length, onClick: removeFinished },
              { label: `Remove all (${scoped().length})`, danger: true, disabled: !scoped().length, onClick: removeAll },
            ]}
          />
        </Show>
        <Button variant="primary" onClick={() => setSpawn({})}><Icon name="plus" size={12} /> New agent</Button>
      </div>}>

      <div class="agents-workspace" style={{ display: "flex", "flex-direction": "column", "min-height": "0" }}>
      <Show when={pendingTools().length > 0}>
        <div class="fleet-triage-strip" style={{ flex: "none" }}>
          <Button size="sm" busy={batchBusy()} onClick={approveAllWaiting}>
            Review tool approvals ({pendingTools().length})
          </Button>
        </div>
      </Show>

      <div class="agents-workspace-content" style={{ display: "flex", flex: "1", "min-height": "0", overflow: "hidden" }}>
      <Show when={scoped().length} fallback={
        <Empty icon={<Icon name="agents" size={28} />} title="No agents in this workspace"
          action={<Button variant="primary" onClick={() => setSpawn({})}>New agent</Button>}>
          Start an agent or coordinator for this workspace.
        </Empty>}>
        <Show when={viewMode() !== "split"} fallback={
          <div class="split" style={{ flex: "1", "min-width": "0" }}>
            <div class={`agent-list ${picked().length ? "picking" : ""}`} role="listbox" aria-multiselectable="true" aria-label="Agents">
              <div class="agent-list-search">
                <input
                  ref={searchEl}
                  type="search"
                  class="input"
                  placeholder="Filter agents… (⌘F)"
                  aria-label="Filter agents"
                  value={search()}
                  onInput={(e) => setSearch(e.currentTarget.value)}
                />
                <AgentFilter filter={filter()} setFilter={(v) => { setFilter(v); if (v === "all") setFinishedOpen(true); }} telemetry={telemetry()} />
              </div>
              <Show when={picked().length}>
                <div class="picked-bar" role="toolbar" aria-label="Picked agents">
                  <span class="picked-bar-count">{picked().length} picked</span>
                  <Show when={picked().length < tree().length}>
                    <Button size="sm" variant="ghost" onClick={() => setPicked(tree().map((x) => x.a.id))}>All</Button>
                  </Show>
                  <Button size="sm" variant="danger" onClick={removePicked}>Remove</Button>
                  <button type="button" class="icon-btn" onClick={() => setPicked([])} title="Clear selection" aria-label="Clear selection">
                    <Icon name="x" size={12} />
                  </button>
                </div>
              </Show>
              <Show when={historyHits()}>{(hits) => (
                <div class="history-hits" role="region" aria-label="Conversation search results">
                  <Show when={!hits().error} fallback={<p class="small dim" role="alert">Search unavailable: {hits().error}</p>}>
                    <p class="small dim" role="status">{hits().length ? `${hits().length}${hits().length >= 50 ? "+" : ""} match${hits().length === 1 ? "" : "es"}` : "No conversation mentions that."}</p>
                    <For each={hits()}>{(h) => (
                      <button type="button" class="history-hit" onClick={() => go("agents", { id: h.agent_id, seq: h.seq })}>
                        <span class="small"><strong>{h.agent}</strong> · {h.role === "user" ? "you" : "reply"}{h.at ? ` · ${fmt.ago(Date.parse(h.at))}` : ""}</span>
                        <span class="small dim">{h.snippet}</span>
                      </button>
                    )}</For>
                  </Show>
                </div>
              )}</Show>
              {(() => {
                const splitFinished = () => filter() === "all" && !search().trim();
                const activeRows = () => splitFinished() ? tree().filter(({ a }) => a.live || !["stopped", "failed", "done"].includes(a.state)) : tree();
                const doneRows = () => splitFinished() ? tree().filter(({ a }) => !a.live && ["stopped", "failed", "done"].includes(a.state)) : [];
                const showDone = () => finishedOpen() || activeRows().length === 0;
                const renderRow = ({ a, d }) => (
                  <AgentRow agent={a} depth={d} selected={a.id === selected()} picked={picked().includes(a.id)} needsToolApproval={needsToolApproval(a)} pendingAccess={pendingByAgent().get(a.id) ?? 0} onPick={() => pickRow({ metaKey: true }, a.id)} onClick={(e) => pickRow(e, a.id)} />
                );
                return (
                  <>
                    <For each={activeRows().slice(0, listLimit())}>{renderRow}</For>
                    <Show when={activeRows().length > listLimit()}>
                      <button type="button" class="agent-load-more" onClick={() => setListLimit((n) => n + 50)}>
                        Show more ({activeRows().length - listLimit()} remaining)
                      </button>
                    </Show>
                    <Show when={doneRows().length > 0}>
                      <div class="agent-section-head">
                        <button type="button" class="agent-section-toggle grow" aria-expanded={showDone()} onClick={() => setFinishedOpen((v) => !v)}>
                          <Icon name={showDone() ? "chevronDown" : "chevronRight"} size={11} />
                          <span>Finished ({doneRows().length})</span>
                        </button>
                        <Show when={interruptedCount() > 0}>
                          <Button size="sm" onClick={resumeInterrupted} title="Restart every agent that was interrupted and tell it to continue">Resume interrupted ({interruptedCount()})</Button>
                        </Show>
                        <Button size="sm" variant="ghost" onClick={removeFinished} title="Remove all finished agents in this workspace">Clear</Button>
                      </div>
                      <Show when={showDone()}>
                        <For each={doneRows().slice(0, listLimit())}>{renderRow}</For>
                        <Show when={doneRows().length > listLimit()}>
                          <button type="button" class="agent-load-more" onClick={() => setListLimit((n) => n + 50)}>
                            Show more finished ({doneRows().length - listLimit()} remaining)
                          </button>
                        </Show>
                      </Show>
                    </Show>
                  </>
                );
              })()}
            </div>
            <Show when={selected()}>{(id) => (
              <Show when={filtered().some((a) => a.id === id())} fallback={
                <NotFound title="Agent not found" action={<Button onClick={() => go("agents", {})}>Back to agents</Button>}>
                  This agent was removed or never existed.
                </NotFound>}>
                <AgentView id={id()} agent={filtered().find((a) => a.id === id())} />
              </Show>
            )}</Show>
          </div>
        }>
          <div class="agents-grid-wrap">
            <Show when={tree().length} fallback={<Empty title="No matching agents">Switch the filter above to see all agents.</Empty>}>
              <Show when={viewMode() === "grid"}>
                <div class={`agents-grid count-${Math.min(tree().length, 4)}`}>
                  <For each={tree()}>
                    {({ a }) => (
                      <AgentGridCard
                        agent={a}
                        needsToolApproval={needsToolApproval(a)}
                        pendingAccess={pendingByAgent().get(a.id) ?? 0}
                        onOpen={openAgentFocus}
                        onSpawnChild={(parent) => setSpawn({ parent_id: parent.id, role: "worker", repo_id: parent.repo_id })}
                      />
                    )}
                  </For>
                </div>
              </Show>

              <Show when={viewMode() === "fleet"}>
                <div class="fleet-heatmap-grid">
                  <For each={tree()}>
                    {({ a }) => <FleetHeatmapTile agent={a} needsToolApproval={needsToolApproval(a)} onOpen={openAgentFocus} />}
                  </For>
                </div>
              </Show>
            </Show>
          </div>
        </Show>
      </Show>
      </div>
      </div>
      <Show when={spawn()}>
        <SpawnModal preset={spawn()} onClose={(a) => { setSpawn(null); if (a) { refetch(); go("agents", { id: a.id }); } }} />
      </Show>
      <Show when={bulkReview()}>
        {(rev) => {
          const curItem = () => rev().items[rev().activeIdx] || rev().items[0];
          const patchLines = () => {
            const raw = curItem()?.diff?.patch || "";
            if (!raw) return [];
            return raw.split("\n").slice(0, 220).map((line) => {
              let kind = "ctx";
              if (line.startsWith("diff --git") || line.startsWith("+++ ") || line.startsWith("--- ")) kind = "file";
              else if (line.startsWith("@@")) kind = "hunk";
              else if (line.startsWith("+")) kind = "add";
              else if (line.startsWith("-")) kind = "del";
              return { kind, line };
            });
          };
          return (
            <Modal
              open
              width={740}
              title={`Discard unsaved work in ${rev().items.length} agent${rev().items.length === 1 ? "" : "s"}?`}
              onClose={() => !bulkForceBusy() && setBulkReview(null)}
            >
              <div class="col" style={{ gap: "12px" }}>
                <Show when={rev().items.length > 1}>
                  <div class="row" style={{ gap: "6px", "flex-wrap": "wrap" }}>
                    <For each={rev().items}>
                      {(it, idx) => (
                        <Button
                          size="sm"
                          variant={rev().activeIdx === idx() ? "primary" : "ghost"}
                          onClick={() => {
                            setBulkReview((prev) => prev ? { ...prev, activeIdx: idx() } : null);
                            loadBulkItemDiff(idx(), it);
                          }}
                        >
                          {it.name}
                        </Button>
                      )}
                    </For>
                  </div>
                </Show>
                <Show when={curItem()}>
                  {(it) => (
                    <>
                      <div class="row" style={{ gap: "6px", "flex-wrap": "wrap" }}>
                        <strong class="small">{it().name}</strong>
                        <Show when={it().branch}><Badge>{it().branch}</Badge></Show>
                        <Show when={(it().status?.dirty_files?.length ?? 0) > 0}>
                          <Badge tone="strict">{it().status.dirty_files.length} uncommitted</Badge>
                        </Show>
                        <Show when={(it().status?.unpushed_commits ?? 0) > 0}>
                          <Badge tone="danger">{it().status.unpushed_commits} unpushed</Badge>
                        </Show>
                      </div>
                      <p class="small dim" style={{ margin: 0 }}>{it().reason}</p>
                      <Show when={it().loading}><div class="xs dim" role="status">Loading git diff…</div></Show>
                      <Show when={!it().loading && it().diff?.stat?.trim()}>
                        <pre class="remove-diff-stat">{it().diff.stat.trim()}</pre>
                      </Show>
                      <Show when={!it().loading && patchLines().length > 0}>
                        <div class="remove-diff-box">
                          <div class="diff-lines">
                            <For each={patchLines()}>
                              {(r) => <div class={`diff-line diff-line-${r.kind}`}>{r.line || " "}</div>}
                            </For>
                          </div>
                        </div>
                      </Show>
                    </>
                  )}
                </Show>
                <div class="row" style={{ "justify-content": "flex-end", gap: "8px", "margin-top": "4px" }}>
                  <Button variant="ghost" disabled={bulkForceBusy()} onClick={() => setBulkReview(null)}>Keep unsaved</Button>
                  <Button variant="danger" busy={bulkForceBusy()} onClick={confirmBulkForceRemove}>
                    Discard &amp; delete {rev().items.length === 1 ? "worktree" : `all (${rev().items.length})`}
                  </Button>
                </div>
              </div>
            </Modal>
          );
        }}
      </Show>
      <Show when={leftovers().length > 0}>
        <Modal
          title={`${leftovers().length} leftover process${leftovers().length === 1 ? "" : "es"} to check`}
          onClose={() => setLeftovers([])}
          footer={
            <>
              <Button variant="ghost" onClick={() => { navigator.clipboard?.writeText(leftovers().map((l) => l.handle).join("\n")); toast("Copied handles", "good"); }}>Copy list</Button>
              <Button onClick={() => { setLeftovers([]); go("environments"); }}>Open Environments</Button>
              <Button variant="primary" onClick={() => setLeftovers([])}>Done</Button>
            </>
          }
        >
          <p class="small dim" style={{ margin: 0 }}>
            The agents were removed, but Philium could not stop these processes safely. Check or stop them yourself, or forget them in Environments.
          </p>
          <div class="leftover-list">
            <For each={leftovers()}>
              {(l) => (
                <div class="leftover-item">
                  <span class="xs faint">{l.agent || "agent"}</span>
                  <code>{l.handle}</code>
                </div>
              )}
            </For>
          </div>
        </Modal>
      </Show>
    </Page>
  );
}
