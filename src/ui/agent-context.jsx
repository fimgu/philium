// Agent Memory side panel: quiet, immediate memory & notes right next to chat.
import { For, Show, createSignal, createEffect, on } from "solid-js";
import { createResource } from "../lib/resource.js";
import { Button, Badge, Meter, toast } from "./kit.jsx";
import { Icon } from "./icons.jsx";
import { AccessGrantModal } from "./access-requests.jsx";
import { rpc } from "../lib/rpc.js";
import { useVisibleEvent } from "../lib/visibility.js";
import {
  isGrantActive,
  lifetimeLabel,
  parseScopes,
  scopeMeta,
  targetDisplay,
  targetKindLabel,
} from "../lib/access-helpers.js";
import "../styles/surfaces-memory.css";
import "../styles/access.css";

const TIER = {
  user_direct: { label: "Direct", tone: "secure" },
  verified_run: { label: "Verified", tone: "accent" },
  agent_inferred: { label: "Agent", tone: "" },
  untrusted: { label: "Untrusted", tone: "strict" },
};

export function AgentContext(props) {
  const [newText, setNewText] = createSignal("");
  const [saving, setSaving] = createSignal(false);
  const [noteOpen, setNoteOpen] = createSignal(false);
  const [req, setReq] = createSignal("");
  const [dec, setDec] = createSignal("");
  const [fail, setFail] = createSignal("");
  const [nextSteps, setNextSteps] = createSignal("");
  const [noteSaving, setNoteSaving] = createSignal(false);
  const [grantOpen, setGrantOpen] = createSignal(false);

  const scope = () => (props.repoId ? `repo:${props.repoId}` : "global");

  const [grants, { refetch: refetchGrants }] = createResource(
    () => [props.agentId || "", props.repoId || ""],
    ([agentId, repoId]) => {
      if (!agentId && !repoId) return [];
      const args = agentId ? { agent_id: agentId } : { repo_id: repoId };
      return rpc("access.grants", args, { local: true }).catch(() => []);
    },
  );
  const activeGrants = () => (grants() ?? []).filter(isGrantActive);
  useVisibleEvent("access:changed", () => refetchGrants(), { debounceMs: 150 });
  useVisibleEvent("access:requested", () => refetchGrants(), { debounceMs: 150 });

  const revokeGrant = async (id) => {
    try {
      await rpc("access.revoke", { id }, { action: true });
      toast("Access revoked");
      refetchGrants();
    } catch (err) {
      toast(String(err), "danger");
    }
  };

  const [slate, { refetch: refetchSlate }] = createResource(
    () => [props.repoId || "", !!props.strict, props.modelRef || ""],
    ([repoId, strict, modelRef]) =>
      rpc("library.context_slate", {
        repo_id: repoId || null,
        q: "",
        model_ref: modelRef || null,
        strict,
        include_global: !repoId,
      }, { local: true }).catch(() => null),
  );

  const [proposed, { refetch: refetchProposed }] = createResource(
    () => props.repoId || "global",
    () => rpc("library.list", { scope: scope(), status: "proposed", limit: 20 }, { local: true }).catch(() => []),
  );

  const [note, { refetch: refetchNote }] = createResource(
    () => scope(),
    (s) => rpc("library.working_note_get", { scope: s }, { local: true }).catch(() => null),
  );

  createEffect(on(note, (n) => {
    if (!n) return;
    setReq(n.requirements ?? "");
    setDec(n.decisions ?? "");
    setFail(n.failed_attempts ?? "");
    setNextSteps(n.next_steps ?? "");
  }));

  const refreshAll = () => { refetchSlate(); refetchProposed(); refetchNote(); };
  useVisibleEvent("library", refreshAll, { debounceMs: 250 });

  const saveDirect = async (e) => {
    e?.preventDefault();
    const text = newText().trim();
    if (!text || saving()) return;
    setSaving(true);
    try {
      await rpc("library.save", {
        content: text,
        category: "preference",
        scope: scope(),
        trust_tier: "user_direct",
        provenance: `operator:agent:${props.name || "focus"}`,
      });
      setNewText("");
      toast("Saved", "secure");
      refreshAll();
    } catch (err) { toast(String(err), "danger"); }
    finally { setSaving(false); }
  };

  const saveNote = async (e) => {
    e?.preventDefault();
    if (noteSaving()) return;
    setNoteSaving(true);
    try {
      await rpc("library.working_note_set", {
        scope: scope(),
        requirements: req(),
        decisions: dec(),
        failed_attempts: fail(),
        next_steps: nextSteps(),
        updated_by: "user",
      });
      toast("Notes saved", "secure");
      setNoteOpen(false);
      refreshAll();
    } catch (err) { toast(String(err), "danger"); }
    finally { setNoteSaving(false); }
  };

  const promote = async (id) => {
    try { await rpc("library.promote", { id }); toast("Approved", "secure"); refreshAll(); }
    catch (err) { toast(String(err), "danger"); }
  };

  const forget = async (id) => {
    try { await rpc("library.forget", { id }); refreshAll(); }
    catch (err) { toast(String(err), "danger"); }
  };

  // Helpful / not helpful on injected memories feeds the learned ranker (Memory > Train).
  const [rated, setRated] = createSignal({});
  const rate = async (item, helpful) => {
    try {
      await rpc("library.ranker_feedback", {
        scope: scope(),
        query: "",
        memory_id: item.id,
        features: item.rank_features ?? {},
        helpful,
      });
      setRated((r) => ({ ...r, [item.id]: helpful }));
    } catch (err) { toast(String(err), "danger"); }
  };

  const pct = () => {
    const s = slate();
    return s?.budget_tokens ? Math.min(100, Math.round((s.used_tokens * 100) / s.budget_tokens)) : 0;
  };

  const fmtBudget = () => {
    const b = slate()?.budget_tokens ?? 2000;
    return b % 1000 === 0 ? `${b / 1000}k` : `${(b / 1000).toFixed(1)}k`;
  };

  const hasNote = () => {
    const n = note();
    return !!(n && (n.requirements || n.decisions || n.failed_attempts || n.next_steps));
  };

  const hasActiveMemory = () =>
    (slate()?.items ?? []).length > 0 || (slate()?.procedures ?? []).length > 0 || hasNote();

  return (
    <div class="ctx-panel">
      <div class="ctx-header">
        <Icon name="brain" size={14} />
        <strong class="grow">Memory</strong>
        <Badge tone={props.strict ? "strict" : "secure"}>
          {props.strict ? "Strict" : props.repoName || "Global"}
        </Badge>
      </div>

      <Show when={props.strict}>
        <div class="shield strict small">
          <Icon name="shield" size={13} />
          Disabled in Strict mode.
        </div>
      </Show>

      <Show when={!props.strict}>
        <div class="col" style={{ gap: "4px" }}>
          <div class="row xs dim">
            <span class="grow">Context</span>
            <Show when={slate()?.reranker}>
              <span
                class="ctx-rerank-tag"
                title={typeof slate().reranker === "string" ? `Reranked (${slate().reranker})` : "Cross-encoder reranked"}
              >
                Reranked
              </span>
            </Show>
            <span class="mono">{slate()?.used_tokens ?? 0} / {fmtBudget()}</span>
          </div>
          <Meter value={pct()} tone={pct() > 85 ? "strict" : "secure"} />
          <div class="xs faint">
            {hasActiveMemory()
              ? "Auto-injected on session start. Save more via /remember or below."
              : "Auto-injected on session start. Type /remember <fact> in chat or save below."}
          </div>
        </div>

        <form class="row" style={{ gap: "6px" }} onSubmit={saveDirect}>
          <input
            class="input grow"
            style={{ height: "30px", "font-size": "12px" }}
            placeholder="Remember for this workspace…"
            value={newText()}
            onInput={(e) => setNewText(e.currentTarget.value)}
          />
          <Button size="sm" variant="primary" type="submit" busy={saving()} disabled={!newText().trim()}>Save</Button>
        </form>

        <Show when={(proposed() ?? []).length > 0}>
          <div class="ctx-section">
            <div class="ctx-section-head">
              <span class="grow">Pending ({proposed().length})</span>
            </div>
            <For each={proposed()}>
              {(m) => (
                <div class="mem-card proposed">
                  <div class="mem-body">{m.content}</div>
                  <div class="row" style={{ "justify-content": "flex-end" }}>
                    <Button size="sm" variant="ghost" title="Turn down this suggested memory. It is not saved." onClick={() => forget(m.id)}>Reject</Button>
                    <Button size="sm" variant="primary" onClick={() => promote(m.id)}><Icon name="check" size={11} /> Approve</Button>
                  </div>
                </div>
              )}
            </For>
          </div>
        </Show>

        <div class="ctx-section">
          <div class="ctx-section-head">
            <span class="grow">Notes</span>
            <Button size="sm" variant="ghost" onClick={() => setNoteOpen(!noteOpen())}>
              {noteOpen() ? "Done" : hasNote() ? "Edit" : "Add"}
            </Button>
          </div>
          <Show when={noteOpen()} fallback={
            <Show when={hasNote()}>
              <div class="mem-card">
                <Show when={note()?.requirements}><div class="xs"><b class="dim">Req:</b> {note().requirements}</div></Show>
                <Show when={note()?.decisions}><div class="xs"><b class="dim">Decided:</b> {note().decisions}</div></Show>
                <Show when={note()?.failed_attempts}><div class="xs"><b class="dim">Avoid:</b> {note().failed_attempts}</div></Show>
                <Show when={note()?.next_steps}><div class="xs"><b class="dim">Next:</b> {note().next_steps}</div></Show>
              </div>
            </Show>
          }>
            <form class="note-fields" onSubmit={saveNote}>
              <textarea class="textarea" placeholder="Requirements" value={req()} onInput={(e) => setReq(e.currentTarget.value)} />
              <textarea class="textarea" placeholder="Decisions" value={dec()} onInput={(e) => setDec(e.currentTarget.value)} />
              <textarea class="textarea" placeholder="Avoid" value={fail()} onInput={(e) => setFail(e.currentTarget.value)} />
              <textarea class="textarea" placeholder="Next step" value={nextSteps()} onInput={(e) => setNextSteps(e.currentTarget.value)} />
              <div class="row" style={{ "justify-content": "flex-end" }}>
                <Button size="sm" variant="primary" type="submit" busy={noteSaving()}>Save</Button>
              </div>
            </form>
          </Show>
        </div>

        <Show when={(slate()?.procedures ?? []).length > 0}>
          <details class="ctx-section quiet-details">
            <summary class="ctx-section-head" style={{ cursor: "pointer" }}>
              <span class="grow">Procedures ({slate().procedures.length})</span>
              <span class="faint">▾</span>
            </summary>
            <div class="col" style={{ gap: "6px", "margin-top": "6px" }}>
              <For each={slate().procedures}>
                {(p) => (
                  <div class="mem-card">
                    <div class="mem-body xs"><strong>{p.title}</strong></div>
                    <Show when={p.steps}>
                      <div class="xs dim" style={{ "white-space": "pre-wrap" }}>{p.steps}</div>
                    </Show>
                    <div class="mem-meta">
                      <span class="mem-chip mono">v{p.version ?? 1}</span>
                      <Show when={p.support_count != null}>
                        <span class="mem-chip mono">runs={p.support_count}</span>
                      </Show>
                      <Show when={p.verify_cmd}>
                        <span class="mem-key">{p.verify_cmd}</span>
                      </Show>
                    </div>
                  </div>
                )}
              </For>
            </div>
          </details>
        </Show>

        <div class="ctx-section">
          <div class="ctx-section-head">
            <span class="grow">Active ({(slate()?.items ?? []).length})</span>
            <Show when={hasActiveMemory()}>
              <span style={{ "text-transform": "none", "letter-spacing": "normal" }}>
                <Badge tone="secure" title="Loaded into this agent's context automatically on session start">
                  Injected automatically
                </Badge>
              </span>
            </Show>
          </div>
          <Show when={(slate()?.items ?? []).length} fallback={<div class="xs faint">Nothing saved yet.</div>}>
            <For each={slate()?.items ?? []}>
              {(item) => {
                const t = TIER[item.trust_tier] ?? TIER.agent_inferred;
                return (
                  <div class="mem-card hover-actions">
                    <div class="mem-body">{item.content}</div>
                    <div class="mem-meta">
                      <Badge tone={t.tone}>{t.label}</Badge>
                      <Show when={item.fact_key}><span class="mem-key">{item.fact_key}</span></Show>
                      <span class="grow" />
                      <button type="button" class="icon-btn" classList={{ "card-actions": rated()[item.id] !== true, on: rated()[item.id] === true }}
                        title="Helpful: rank memories like this higher" aria-pressed={rated()[item.id] === true} onClick={() => rate(item, true)}>
                        <Icon name="check" size={11} />
                      </button>
                      <button type="button" class="icon-btn" classList={{ "card-actions": rated()[item.id] !== false, on: rated()[item.id] === false }}
                        title="Not helpful here: rank memories like this lower" aria-pressed={rated()[item.id] === false} onClick={() => rate(item, false)}>
                        <Icon name="x" size={11} />
                      </button>
                      <button type="button" class="icon-btn card-actions" title="Delete" onClick={() => forget(item.id)}>
                        <Icon name="trash" size={11} />
                      </button>
                    </div>
                  </div>
                );
              }}
            </For>
          </Show>
        </div>
      </Show>

      <details class="ctx-section quiet-details" open={props.strict || activeGrants().length > 0}>
        <summary class="ctx-section-head" style={{ cursor: "pointer" }}>
          <span class="grow">Shared Access ({activeGrants().length})</span>
          <Button
            size="sm"
            variant="ghost"
            onClick={(e) => {
              e.preventDefault();
              e.stopPropagation();
              setGrantOpen(true);
            }}
          >
            <Icon name="plus" size={11} /> Grant
          </Button>
          <span class="faint">▾</span>
        </summary>
        <div class="access-grant-list" style={{ "margin-top": "6px" }}>
          <Show
            when={activeGrants().length > 0}
            fallback={<div class="xs faint">No external folders or repos shared.</div>}
          >
            <For each={activeGrants()}>
              {(g) => {
                const display = targetDisplay(g);
                const gScopes = parseScopes(g.scopes);
                return (
                  <div class="access-grant-card">
                    <div class="access-grant-top">
                      <span class="access-grant-name grow" title={g.target_path || display}>{display}</span>
                      <Badge>{targetKindLabel(g.target_kind)}</Badge>
                      <button
                        type="button"
                        class="icon-btn"
                        title="Revoke access"
                        aria-label={`Revoke ${display}`}
                        onClick={() => revokeGrant(g.id)}
                      >
                        <Icon name="trash" size={11} />
                      </button>
                    </div>
                    <Show when={g.target_path && g.target_path !== display}>
                      <div class="access-grant-path" title={g.target_path}>{g.target_path}</div>
                    </Show>
                    <div class="access-grant-badges">
                      <For each={gScopes}>
                        {(s) => {
                          const meta = scopeMeta(s);
                          return (
                            <span
                              class={`access-scope-pill ${meta?.caution ? "caution" : ""}`}
                              title={meta?.description}
                            >
                              {s}
                            </span>
                          );
                        }}
                      </For>
                      <span class="mem-chip">{lifetimeLabel(g.lifetime, g.uses_remaining)}</span>
                      <Show when={g.strict_allowed}>
                        <Badge tone="strict">Strict</Badge>
                      </Show>
                    </div>
                  </div>
                );
              }}
            </For>
          </Show>
        </div>
      </details>

      <AccessGrantModal
        open={grantOpen()}
        onClose={() => setGrantOpen(false)}
        sourceRepoId={props.repoId}
        agentId={props.agentId}
        strict={!!props.strict}
        onCreated={() => refetchGrants()}
      />
    </div>
  );
}
