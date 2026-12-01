import { For, Show, createSignal, onCleanup } from "solid-js";
import { agentProgress, currentStep, turnElapsed, planView } from "../lib/agent-progress.js";
import { fmt } from "../lib/rpc.js";

const [tick, setTick] = createSignal(Date.now());
let users = 0;
let timer;
function useTick() {
  if (users++ === 0) timer = setInterval(() => setTick(Date.now()), 1000);
  onCleanup(() => { if (--users === 0) clearInterval(timer); });
  return tick;
}

/** One dot per plan phase: filled when done, ringed while active, red when blocked. */
export function PlanDots(props) {
  return (
    <span class="plan-dots" aria-label="Plan phases">
      <For each={props.dots}>{(d) => <span class={`plan-dot ${d.state}`} title={d.label} />}</For>
    </span>
  );
}

/** Compact progress for list rows and tiles: intent, phase dots, current item (or last step), elapsed. */
export function AgentProgressLine(props) {
  const now = useTick();
  const p = () => agentProgress(props.agent);
  const plan = () => planView(props.agent?.plan);
  const step = () => currentStep(props.agent, p());
  const busy = () => props.agent?.state === "running" || props.agent?.state === "waiting";
  // Approval and errors outrank the plan: they are what the person has to act on.
  const urgent = () => ["waiting", "failed", "stopped"].includes(props.agent?.state);
  const text = () => (!urgent() && plan()?.current) || step();
  return (
    <Show when={plan() || step()}>
      <Show when={plan()}>
        <div class="agent-plan-intent xs ellipsis" title={plan().intent}>{plan().intent}</div>
      </Show>
      <div class={`agent-progress-line xs ${busy() ? "busy" : "faint"}`} title={text()}>
        <Show when={plan()?.dots.length}><PlanDots dots={plan().dots} /></Show>
        <span class="ellipsis grow">{text()}</span>
        <Show when={plan()?.count} fallback={
          <Show when={p()?.checklist_total > 0}>
            <span class="agent-progress-count">{p().checklist_done}/{p().checklist_total}</span>
          </Show>
        }>
          <span class="agent-progress-count">{plan().count}</span>
        </Show>
        <Show when={busy() && turnElapsed(p(), now())}>
          <span class="mono">{turnElapsed(p(), now())}</span>
        </Show>
      </div>
    </Show>
  );
}

/** Full card panel: step, checklist bar + items, elapsed, last activity, tools run. */
export function AgentProgressPanel(props) {
  const now = useTick();
  const p = () => agentProgress(props.agent);
  const [open, setOpen] = createSignal(false);
  const plan = () => planView(props.agent?.plan);
  const total = () => p()?.checklist_total ?? 0;
  const done = () => p()?.checklist_done ?? 0;
  const busy = () => props.agent?.state === "running" || props.agent?.state === "waiting";
  const last = () => Math.max(p()?.last_event_at ?? 0, props.agent?.last_active_at ?? 0);
  return (
    <Show when={p() || busy() || plan() || props.agent?.helpers_plan?.length}>
      <div class="agent-progress" onClick={(e) => e.stopPropagation()}>
        <div class="agent-progress-head xs">
          <Show when={busy()}><span class="agent-progress-pulse" /></Show>
          <span class={`ellipsis grow ${busy() ? "" : "faint"}`} title={currentStep(props.agent, p())}>{currentStep(props.agent, p())}</span>
          <Show when={turnElapsed(p(), now())}>
            <span class="faint" title={busy() ? "Time in this turn" : "Last turn took"}>{busy() ? "⏱" : "took"} <span class="mono">{turnElapsed(p(), now())}</span></span>
          </Show>
          <span class="faint" title="Last activity">{(now(), fmt.ago(last()))}</span>
          <Show when={p()?.tools_run}><span class="faint" title="Tool calls this turn">{p().tools_run} steps</span></Show>
        </div>
        <Show when={plan()}>
          <div class="agent-plan" data-testid="agent-plan">
            <div class="agent-plan-intent sm" title="What this agent is trying to achieve">{plan().intent}</div>
            <button class="agent-progress-plan xs" onClick={() => setOpen(!open())} aria-expanded={open()}>
              <PlanDots dots={plan().dots} />
              <span class="ellipsis grow">{plan().phase ? `${plan().phase} · ` : ""}{plan().current}</span>
              <span class="agent-progress-count">{plan().count}</span>
              <span class="faint">{open() ? "▾" : "▸"}</span>
            </button>
            <Show when={open()}>
              <ol class="agent-plan-phases xs">
                <For each={plan().phasesDetail}>
                  {(ph) => (
                    <li>
                      <span class="faint">{ph.name}</span>
                      <ul class="agent-progress-list">
                        <For each={ph.items}>{(it) => <li class={it.status}><span>{{ done: "☑", active: "▶", blocked: "⚠" }[it.status] ?? "☐"}</span> {it.text}</li>}</For>
                      </ul>
                    </li>
                  )}
                </For>
              </ol>
            </Show>
          </div>
        </Show>
        <Show when={props.agent?.helpers_plan?.length}>
          <ul class="agent-plan-helpers xs" aria-label="Helpers">
            <For each={props.agent.helpers_plan}>
              {(h) => (
                <li title={h.intent ?? ""}>
                  <span class="agent-plan-helper-name">{h.name}</span>
                  <span class="ellipsis grow faint">{h.current?.text ?? h.intent ?? h.state}</span>
                  <Show when={h.total > 0}><span class="agent-progress-count">{h.done}/{h.total}</span></Show>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show when={!plan() && total() > 0}>
          <button class="agent-progress-plan xs" onClick={() => setOpen(!open())} aria-expanded={open()}>
            <span class="agent-progress-bar"><span style={{ width: `${Math.round((done() / total()) * 100)}%` }} /></span>
            <span>Plan {done()}/{total()}</span>
            <span class="faint">{open() ? "▾" : "▸"}</span>
          </button>
          <Show when={open()}>
            <ul class="agent-progress-list xs">
              <For each={p().checklist}>
                {(it) => <li class={it.done ? "done" : ""}><span>{it.done ? "☑" : "☐"}</span> {it.text}</li>}
              </For>
            </ul>
          </Show>
        </Show>
      </div>
    </Show>
  );
}
