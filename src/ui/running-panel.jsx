// Running: everything Philium has going right now. Background jobs (supervisor) and live
// agent trees with what each spent, each with a Stop button. Stop is immediate and nothing
// restarts by itself.
import { For, Show, createEffect, createSignal, on } from "solid-js";
import { createResource } from "../lib/resource.js";
import { Button, Badge, Dot, confirm, toast, createLoadErrors, LoadError } from "./kit.jsx";
import { rpc, fmt } from "../lib/rpc.js";
import { go } from "../lib/nav.js";
import { useVisibleEvent, useClock } from "../lib/visibility.js";
import "../styles/workspace.css";

export function spendLine(t) {
  const used = fmt.compact(t.tokens ?? 0);
  return t.cap ? `${used} of ${fmt.compact(t.cap)} tokens` : `${used} tokens`;
}

export function RunningPanel() {
  const [errors, wrap] = createLoadErrors();
  const [trees, tr] = createResource(() => wrap(rpc("agents.running"), [], "trees"));
  const [jobs, jb] = createResource(() => wrap(rpc("supervisor.list"), [], "jobs"));
  const [busy, setBusy] = createSignal("");
  useVisibleEvent("agents:changed", () => tr.refetch(), { debounceMs: 300 });
  // Spend and jobs move without an event of their own: refresh every few seconds while shown.
  const clock = useClock(5000);
  createEffect(on(clock, () => { tr.refetch(); jb.refetch(); }, { defer: true }));

  async function stopTree(t) {
    const n = t.agents.length;
    if (!(await confirm(`Stop ${t.name}?`, n > 1 ? `Stops ${t.name} and its ${n - 1} helper${n === 2 ? "" : "s"} now. They stay stopped until you resume them.` : "Stops it now. It stays stopped until you resume it.", { danger: true, ok: "Stop" }))) return;
    setBusy(`tree:${t.root}`);
    try {
      const r = await rpc("agents.stop_tree", { root: t.root }, { action: true });
      toast(`Stopped ${r.stopped} agent${r.stopped === 1 ? "" : "s"}`, "good");
    } catch (e) { toast(String(e), "danger"); } finally { setBusy(""); tr.refetch(); }
  }

  async function stopJob(j) {
    if (!(await confirm(`Stop ${j.name}?`, `${j.reason}. It stays stopped until Philium restarts.`, { danger: true, ok: "Stop" }))) return;
    setBusy(`job:${j.id}`);
    try { await rpc("supervisor.cancel", { id: j.id }, { action: true }); } catch (e) { toast(String(e), "danger"); } finally { setBusy(""); jb.refetch(); }
  }

  return (
    <section class="home-sec running-panel">
      <div class="row" style={{ "margin-bottom": "8px" }}>
        <h2 class="grow">Running</h2>
      </div>
      <LoadError what="what is running" errors={errors()} onRetry={() => { tr.refetch(); jb.refetch(); }} />
      <div class="cleanup-list">
        <For each={trees() ?? []} fallback={<div class="small faint" style={{ padding: "10px 14px" }}>No agents running.</div>}>
          {(t) => (
            <div class="cleanup-row">
              <Dot state="live" />
              <div class="cleanup-main">
                <div class="cleanup-title">
                  <button type="button" class="running-name" title="Open in Agents" onClick={() => go("agents", { id: t.root })}>{t.name}</button>
                  <span class="ws-muted">· {t.agents.length} live{t.size > t.agents.length ? ` of ${t.size}` : ""}</span>
                  <Show when={t.cap && t.tokens >= t.cap}><Badge tone="strict">Budget spent</Badge></Show>
                </div>
                <small class="ws-muted">{spendLine(t)} · {t.agents.map((a) => `${a.name} (${a.state})`).join(", ")}</small>
              </div>
              <div class="ws-actions">
                <Button size="sm" variant="danger" busy={busy() === `tree:${t.root}`} disabled={!!busy()} onClick={() => stopTree(t)}>Stop</Button>
              </div>
            </div>
          )}
        </For>
      </div>
      <details class="running-jobs">
        <summary class="small faint">{(jobs() ?? []).length} background job{(jobs() ?? []).length === 1 ? "" : "s"}</summary>
        <div class="cleanup-list">
          <For each={jobs() ?? []}>
            {(j) => (
              <div class="cleanup-row">
                <Dot state="live" />
                <div class="cleanup-main">
                  <div class="cleanup-title"><strong>{j.name}</strong><span class="ws-muted">· {j.owner}</span></div>
                  <small class="ws-muted">{j.reason} · started {fmt.ago(j.started)}</small>
                </div>
                <div class="ws-actions">
                  <Button size="sm" busy={busy() === `job:${j.id}`} disabled={!!busy()} onClick={() => stopJob(j)}>Stop</Button>
                </div>
              </div>
            )}
          </For>
        </div>
      </details>
    </section>
  );
}
