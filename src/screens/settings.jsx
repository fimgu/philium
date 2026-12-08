import { createSignal, createMemo, onMount, onCleanup, Show, For } from "solid-js";
import { Page, Button, Field, Input, TextArea, Select, Toggle, Segmented, Badge, VirtualList, ModelPicker, confirm, toast, cleanError, LoadError } from "../ui/kit.jsx";
import { rpc, fmt } from "../lib/rpc.js";
import { Icon } from "../ui/icons.jsx";
import { useStore } from "../lib/store.js";
import { go } from "../lib/nav.js";
import { useVisibleEvent } from "../lib/visibility.js";
import "../styles/workspace.css";
import { Storage } from "./storage.jsx";
import { McpServersSection } from "./mcp-servers.jsx";
import { HelperModelsSection } from "./helper-models.jsx";
import { Cleanup } from "./cleanup.jsx";
import { useUpdate, UpdateControls } from "../ui/update.jsx";

function StandingRulesSection() {
  const [draft, setDraft] = createSignal("");
  const [isDefault, setIsDefault] = createSignal(true);
  const [saving, setSaving] = createSignal(false);
  const [loadError, setLoadError] = createSignal("");
  const load = () => rpc("library.rules_get", {}, { local: true })
    .then((r) => { setLoadError(""); setDraft(r?.rules ?? ""); setIsDefault(!!r?.is_default); })
    .catch((e) => setLoadError(cleanError(e)));
  onMount(load);
  async function save(e) {
    e.preventDefault();
    setSaving(true);
    try { await rpc("library.rules_set", { rules: draft() }); toast("Rules saved", "secure"); load(); }
    catch (err) { toast(String(err), "danger"); }
    finally { setSaving(false); }
  }
  return (
    <section class="ws-section">
      <h2>Standing rules</h2>
      <p class="xs dim">Added to every Standard agent's instructions.{isDefault() ? " Showing the built-in default." : ""}</p>
      <LoadError what="the rules" errors={loadError() ? { rules: loadError() } : {}} onRetry={load} />
      <form class="col" style={{ gap: "8px" }} onSubmit={save}>
        <TextArea rows={8} value={draft()} onValue={setDraft} class="mono" />
        <div class="row" style={{ "justify-content": "flex-end" }}>
          <Button size="sm" variant="primary" type="submit" busy={saving()} disabled={!!loadError()}>Save rules</Button>
        </div>
      </form>
    </section>
  );
}

function StrictSandboxSection(props) {
  const [sbStatus, setSbStatus] = createSignal(null);
  const [allowInput, setAllowInput] = createSignal("");
  const [isCustom, setIsCustom] = createSignal(false);
  const [egress, setEgress] = createSignal([]);
  const [showEgress, setShowEgress] = createSignal(false);
  const [sbBusy, setSbBusy] = createSignal(false);
  const [sbErr, setSbErr] = createSignal("");

  async function loadSandbox() {
    setSbErr("");
    try {
      const [st, al] = await Promise.all([
        rpc("sandbox.status", {}, { local: true }),
        rpc("sandbox.allowlist_get", {}, { local: true }),
      ]);
      setSbStatus(st);
      setAllowInput((al?.hosts ?? st?.allow_hosts ?? []).join(", "));
      setIsCustom(Boolean(al?.custom));
    } catch (e) {
      setSbErr(String(e));
    }
  }

  async function loadEgress() {
    setSbBusy(true);
    setSbErr("");
    try {
      const rows = await rpc("sandbox.egress", { limit: 100 }, { local: true });
      setEgress(rows ?? []);
      setShowEgress(true);
    } catch (e) {
      setSbErr(String(e));
    } finally {
      setSbBusy(false);
    }
  }
  // Keep an open egress log current as agents connect out.
  useVisibleEvent("sandbox:egress", () => showEgress() && !sbBusy() && rpc("sandbox.egress", { limit: 100 }, { local: true }).then((r) => setEgress(r ?? [])).catch(() => {}), { debounceMs: 1000 });

  async function saveAllowlist() {
    setSbBusy(true);
    setSbErr("");
    try {
      const r = await rpc("sandbox.allowlist_set", { hosts: allowInput() }, { local: true });
      setAllowInput((r?.hosts ?? []).join(", "));
      await loadSandbox();
      toast("Strict egress allowlist saved", "good");
    } catch (e) {
      setSbErr(String(e));
      toast(String(e), "danger");
    } finally {
      setSbBusy(false);
    }
  }

  onMount(loadSandbox);

  // Runs real probes inside a throwaway sandbox: blocked secrets, blocked direct egress, allowed host via proxy.
  const [selfTest, setSelfTest] = createSignal(null);
  async function runSelfTest() {
    setSbErr("");
    try {
      setSelfTest(await rpc("sandbox.test_profile", {}, { local: true }));
    } catch (e) {
      setSelfTest(null);
      setSbErr(String(e));
    }
  }

  return (
    <section class="ws-section">
      <details onToggle={(e) => e.currentTarget.open && loadSandbox()}>
        <summary class="ws-row" style={{ cursor: "pointer" }}>
          <strong>Strict Sandbox &amp; Egress Allowlist</strong>
          <Show when={sbStatus()}>
            {(st) => (
              <div class="ws-actions">
                <Badge tone={st().available ? "secure" : "danger"}>
                  {st().available ? `OS sandbox active (${st().platform})` : "Sandbox unavailable"}
                </Badge>
                <Badge tone="secure">{st().allowed_total ?? 0} allowed</Badge>
                <Badge tone={(st().denied_total ?? 0) > 0 ? "strict" : "secure"}>
                  {st().denied_total ?? 0} blocked
                </Badge>
              </div>
            )}
          </Show>
        </summary>
        <div class="col" style={{ gap: "14px", "margin-top": "14px" }}>
          <p class="ws-muted" title="Agents on untrusted providers run in an OS sandbox and can only reach listed hosts via Philium's loopback proxy.">
            Outbound hosts allowed for Strict agents through the loopback egress proxy.
          </p>
          <Show when={sbErr()}>
            <div class="ws-alert" role="alert">{sbErr()}</div>
          </Show>
          <Show when={sbStatus()?.error}>
            <div class="ws-alert" role="alert">{sbStatus().error}</div>
          </Show>
          <Field
            label={`Allowed outbound hosts${isCustom() ? " (custom)" : " (defaults)"}`}
            hint="Comma- or newline-separated hostnames (e.g. registry.npmjs.org, pypi.org, crates.io, github.com)."
          >
            <div class="ws-row">
              <Input
                mono
                value={allowInput()}
                onValue={setAllowInput}
                placeholder="registry.npmjs.org, pypi.org, crates.io, github.com"
                aria-label="Allowed outbound hosts"
              />
              <Button busy={sbBusy() || props.busy} onClick={saveAllowlist}>Save allowlist</Button>
            </div>
          </Field>
          <div class="ws-row">
            <span class="xs faint">
              <Show when={sbStatus()?.egress_url}>Loopback proxy: <code>{sbStatus().egress_url}</code></Show>
            </span>
            <div class="ws-actions">
              <Button size="sm" title="Check the sandbox actually blocks secrets and direct egress on this machine" onClick={runSelfTest}>Run self-test</Button>
              <Button size="sm" busy={sbBusy()} onClick={loadEgress}>
                {showEgress() ? "Refresh egress log" : "Inspect egress log"}
              </Button>
              <Show when={showEgress()}>
                <Button size="sm" variant="ghost" onClick={() => setShowEgress(false)}>Hide log</Button>
              </Show>
            </div>
          </div>
          <Show when={selfTest()}>
            {(t) => (
              <div class="col" style={{ gap: "6px" }} role="status">
                <div><Badge tone={t().ok ? "secure" : "danger"}>{t().ok ? "Self-test passed" : "Self-test failed"}</Badge></div>
                <For each={t().probes ?? []}>
                  {(p) => (
                    <div class="ws-row xs">
                      <Badge tone={p.ok ? "secure" : "danger"}>{p.ok ? "Pass" : "Fail"}</Badge>
                      <span class="grow">{p.name}</span>
                      <span class="faint">{p.detail}</span>
                    </div>
                  )}
                </For>
              </div>
            )}
          </Show>
          <Show when={showEgress()}>
            <Show
              when={egress().length}
              fallback={<p class="ws-muted">No strict egress connections recorded yet.</p>}
            >
              <div class="ws-ledger-list">
                <VirtualList items={egress()} rowHeight={64}>
                  {(r) => (
                    <article class="ws-ledger">
                      <div class="ws-row">
                        <strong>
                          {r.host}:{r.port} · {r.agent || "strict-agent"}
                        </strong>
                        <Badge tone={r.allowed ? "secure" : "danger"}>
                          {r.allowed ? "Allowed" : "Denied"}
                        </Badge>
                      </div>
                      <small>
                        {fmt.ago(r.ts)} · {fmt.bytes(r.bytes ?? 0)}
                      </small>
                    </article>
                  )}
                </VirtualList>
              </div>
            </Show>
          </Show>
        </div>
      </details>
    </section>
  );
}

function PlaybooksSection(props) {
  const [items, setItems] = createSignal([]);
  const [selectedJob, setSelectedJob] = createSignal("commit");
  const [currentPb, setCurrentPb] = createSignal(null);
  const [draftBody, setDraftBody] = createSignal("");
  const [pbBusy, setPbBusy] = createSignal(false);
  const [pbErr, setPbErr] = createSignal("");

  async function loadPlaybooks() {
    setPbErr("");
    try {
      const list = (await rpc("playbooks.list", {}, { local: true })) ?? [];
      setItems(list);
      const hit = list.find((p) => p.job === selectedJob()) || list[0];
      if (hit) {
        setSelectedJob(hit.job);
        setCurrentPb(hit);
        setDraftBody(hit.body ?? "");
      }
    } catch (e) {
      setPbErr(String(e));
    }
  }

  async function pickJob(job) {
    setSelectedJob(job);
    setPbErr("");
    try {
      const p = await rpc("playbooks.get", { job }, { local: true });
      setCurrentPb(p);
      setDraftBody(p?.body ?? "");
    } catch (e) {
      setPbErr(String(e));
    }
  }

  async function savePlaybook() {
    const job = selectedJob();
    if (!job || job === "review_pr") return;
    setPbBusy(true);
    setPbErr("");
    try {
      const updated = await rpc("playbooks.set", { job, body: draftBody() }, { local: true });
      setCurrentPb(updated);
      setDraftBody(updated?.body ?? draftBody());
      await loadPlaybooks();
      toast(`Playbook '${job}' saved`, "good");
    } catch (e) {
      setPbErr(String(e));
      toast(String(e), "danger");
    } finally {
      setPbBusy(false);
    }
  }

  async function resetPlaybook() {
    const job = selectedJob();
    if (!job || job === "review_pr") return;
    const custom = !["commit", "open_pr", "test_pr", "docs", "release", "teardown"].includes(job);
    if (!(await confirm(custom ? `Delete playbook '${job}'?` : `Reset playbook '${job}'?`, custom ? "Tasks that use it will lose their checklist." : "Restores the built-in default steps and checks for this job.", { ok: custom ? "Delete" : "Reset to default", danger: custom }))) return;
    setPbBusy(true);
    setPbErr("");
    try {
      const reset = await rpc("playbooks.reset", { job }, { local: true });
      if (custom) {
        setSelectedJob("commit");
        await loadPlaybooks();
        toast(`Playbook '${job}' deleted`, "good");
        return;
      }
      setCurrentPb(reset);
      setDraftBody(reset?.body ?? "");
      await loadPlaybooks();
      toast(`Playbook '${job}' reset to default`, "good");
    } catch (e) {
      setPbErr(String(e));
      toast(String(e), "danger");
    } finally {
      setPbBusy(false);
    }
  }

  const [creating, setCreating] = createSignal(false);
  const [newName, setNewName] = createSignal("");
  const BUILTIN = ["commit", "open_pr", "test_pr", "review_pr", "docs", "release", "teardown"];
  const template = (job) => `---\njob: ${job}\nchecks: [no_coauthor, no_secrets]\n---\n# ${job.replace(/_/g, " ")}\n1. First step.\n2. Second step.\n`;
  const slug = (s) => s.trim().toLowerCase().replace(/[^a-z0-9]+/g, "_").replace(/^_+|_+$/g, "").replace(/^[^a-z]+/, "");
  function startNew() {
    setCreating(true);
    setNewName("");
    setPbErr("");
    setCurrentPb({ job: "", source: "user", checks: [] });
    setDraftBody(template("my_playbook"));
  }
  function cancelNew() {
    setCreating(false);
    setPbErr("");
    pickJob(selectedJob());
  }
  async function createPlaybook() {
    const job = slug(newName());
    if (!job) { setPbErr("Give the playbook a name."); return; }
    if (items().some((p) => p.job === job)) { setPbErr(`A playbook named '${job}' already exists.`); return; }
    const body = draftBody().replace(/^job:.*$/m, `job: ${job}`);
    setPbBusy(true);
    setPbErr("");
    try {
      await rpc("playbooks.set", { job, body }, { local: true });
      setCreating(false);
      setSelectedJob(job);
      await loadPlaybooks();
      toast(`Playbook '${job}' created`, "good");
    } catch (e) {
      setPbErr(String(e));
    } finally {
      setPbBusy(false);
    }
  }
  const isCustom = () => !BUILTIN.includes(selectedJob());
  const lines = () => Math.min(28, Math.max(10, draftBody().split("\n").length + 1));

  return (
    <section class="ws-section">
      <details onToggle={(e) => e.currentTarget.open && !items().length && loadPlaybooks()}>
        <summary class="ws-row" style={{ cursor: "pointer" }}>
          <strong>Job Playbooks</strong>
          <span class="xs faint">Checklists agents follow for commits, PRs, releases and your own jobs</span>
        </summary>
        <div class="col" style={{ gap: "16px", "margin-top": "16px" }}>
          <Show when={pbErr()}>
            <div class="ws-alert" role="alert">{pbErr()}</div>
          </Show>
          <div class="pb-toolbar">
            <Show
              when={creating()}
              fallback={
                <Field label="Playbook">
                  <Select
                    value={selectedJob()}
                    options={
                      items().length
                        ? items().map((p) => ({ value: p.job, label: `${p.job.replace(/_/g, " ")}${p.source === "builtin" ? "" : p.source === "repo" ? " · from repo" : BUILTIN.includes(p.job) ? " · edited" : " · custom"}` }))
                        : BUILTIN.map((j) => ({ value: j, label: j.replace(/_/g, " ") }))
                    }
                    onValue={pickJob}
                  />
                </Field>
              }
            >
              <Field label="New playbook name" hint={newName().trim() ? `Saved as '${slug(newName()) || "?"}'` : "Lowercase letters, digits and underscores."}>
                <Input value={newName()} onValue={setNewName} placeholder="e.g. deploy_staging" autofocus />
              </Field>
            </Show>
            <Show when={!creating()} fallback={<Button onClick={cancelNew}>Cancel</Button>}>
              <Button onClick={startNew}><Icon name="plus" size={12} /> New playbook</Button>
            </Show>
          </div>
          <Show when={currentPb()}>
            {(pb) => (
              <>
                <Show when={!creating()}>
                  <div class="ws-actions">
                    <Badge tone={pb().source === "user" ? "strict" : "secure"}>{pb().source === "user" ? (isCustom() ? "Custom" : "Edited by you") : pb().source === "repo" ? "From repository" : "Built in"}</Badge>
                    <Show when={(pb().checks ?? []).length}>
                      <Badge>Checks: {pb().checks.join(", ")}</Badge>
                    </Show>
                  </div>
                </Show>
                <Show when={pb().job === "review_pr"}>
                  <p class="ws-muted">
                    The bundled review policy is locked (SHA-256: <code>{(pb().policy_sha256 ?? "").slice(0, 16)}…</code>) and cannot be overridden.
                  </p>
                </Show>
                <Field
                  label="Steps"
                  hint="The header names the job and its checks, then one numbered line per step. Agents follow the steps and run the checks before finishing a task."
                >
                  <TextArea
                    rows={lines()}
                    value={draftBody()}
                    onValue={setDraftBody}
                    disabled={pb().job === "review_pr" || pbBusy() || props.busy}
                    class="mono"
                  />
                </Field>
                <Show when={pb().job !== "review_pr"}>
                  <div class="ws-actions">
                    <Show
                      when={creating()}
                      fallback={<Button variant="primary" busy={pbBusy() || props.busy} onClick={savePlaybook}>Save playbook</Button>}
                    >
                      <Button variant="primary" busy={pbBusy() || props.busy} disabled={!slug(newName())} onClick={createPlaybook}>Create playbook</Button>
                    </Show>
                    <Show when={!creating() && pb().source === "user"}>
                      <Button busy={pbBusy() || props.busy} onClick={resetPlaybook}>
                        {isCustom() ? "Delete playbook" : "Reset to built-in"}
                      </Button>
                    </Show>
                  </div>
                </Show>
              </>
            )}
          </Show>
        </div>
      </details>
    </section>
  );
}

export default function Settings() {
  const store = useStore();
  const status = () => store.status() ?? {};
  const models = () => store.models() ?? [];
  const model = () => store.defaultModel() || "";
  const [settings, setSettings] = createSignal({});
  const [section, setSection] = createSignal("all");
  const [storageTick, setStorageTick] = createSignal(0);
  const [busy, setBusy] = createSignal(false), [error, setError] = createSignal(""), [loaded, setLoaded] = createSignal(false);
  const value = (key, fallback) => settings()[key] ?? fallback;

  async function refresh(manual = false) {
    if (manual) setStorageTick((t) => t + 1);
    try {
      const [s] = await Promise.all([
        rpc("app.settings_get"),
        store.refetchStatus(),
        store.refetchModels(),
        store.refetchDefault(),
      ]);
      setSettings(s ?? {});
      setError("");
    } catch (e) {
      setError(String(e));
    } finally {
      setLoaded(true);
    }
  }
  async function act(fn) {
    if (busy()) return;
    setBusy(true);
    setError("");
    try {
      await fn();
    } catch (e) {
      setError(String(e));
      toast(String(e), "danger");
    } finally {
      setBusy(false);
    }
  }
  function save(key, val) {
    act(async () => {
      await rpc("app.settings_set", { key, value: val });
      setSettings((s) => ({ ...s, [key]: String(val) }));
      toast("Setting saved", "good");
    });
  }
  function hours(key, val) {
    const n = Number(val);
    if (!Number.isInteger(n) || n < 1 || n > 8760) {
      setError("Hours must be an integer between 1 and 8760.");
      return;
    }
    save(key, n);
  }
  onMount(() => refresh(false));
  useVisibleEvent(
    "settings",
    () => rpc("app.settings_get", {}, { local: true }).then((s) => setSettings(s ?? {})).catch(() => {}),
    { debounceMs: 150 },
  );
  const showSec = (id) => section() === "all" || section() === id;
  const NAV = [
    ["all", "All settings"],
    ["general", "General"],
    ["models", "Models & Helpers"],
    ["security", "Security & Sandbox"],
    ["tools", "Playbooks & MCP"],
    ["storage", "Storage & Cleanup"],
    ["about", "About"],
  ];
  return <Page title="Settings" sub="Workspace defaults, features, and cleanup policy" actions={<Button busy={busy()} onClick={() => refresh(true)}>Refresh</Button>}>
    <Show when={error()}><div class="ws-alert" role="alert">{error()}</div></Show>
    <Show when={loaded()} fallback={<p>Loading settings…</p>}>
      <div class="ws-settings-shell">
        <nav class="ws-settings-nav" aria-label="Settings sections">
          <For each={NAV}>
            {([id, label]) => (
              <button type="button" class={`nav-item ${section() === id ? "on" : ""}`} onClick={() => setSection(id)}>
                {label}
              </button>
            )}
          </For>
        </nav>
        <div class="ws-settings">
          <Show when={showSec("general")}>
            <section class="ws-section">
              <h2>General</h2>
              <Field inline label="Philium folder" hint={<>Managed repos and agent worktrees live in <code class="ws-path" style={{ display: "inline" }}>{status().root ?? "Unavailable"}</code></>}>
                <Button disabled={!status().root} onClick={() => act(() => rpc("workspace.open_in", { path: status().root, app: "finder" }))}>Open folder</Button>
              </Field>
              <Field inline label="Default model" hint="Used for new agents when you don't pick one.">
                <ModelPicker
                  value={model()}
                  models={models()}
                  providers={store.providers() ?? []}
                  allowUntrusted={true}
                  disabled={busy()}
                  placeholder="Choose a model"
                  onValue={v => act(async () => { await rpc("providers.set_default", { ref: v }); await store.refetchDefault(); toast(`Default model: ${v}`, "good"); })}
                />
              </Field>
              <Show when={!models().length}><p class="ws-muted">No models available. Add a provider first.</p></Show>
              <h3 class="ws-sub">Interface</h3>
              <Field inline label="Notifications" hint="Get a system notification when an agent finishes, hits a problem or needs your approval while Philium is in the background. Shows only the agent name.">
                <Toggle
                  on={value("notifications", "false") === "true"}
                  disabled={busy()}
                  label="Notify me in the background"
                  onChange={(v) => save("notifications", v ? "true" : "false")}
                />
              </Field>
              <h3 class="ws-sub">Agent load</h3>
              <Field inline label="Agent priority" hint="Agents, and every build or test they start, run below your own apps so the Mac stays responsive. Applies to newly started agents and shells.">
                <select aria-label="Agent priority" value={value("agents.nice", "10")} disabled={busy()} onChange={(e) => save("agents.nice", e.currentTarget.value)}>
                  <option value="0">Same as your apps</option>
                  <option value="5">Slightly lower</option>
                  <option value="10">Lower (default)</option>
                  <option value="20">Lowest</option>
                </select>
              </Field>
              <h3 class="ws-sub">Agent builds (Go projects)</h3>
              <Field inline label="Parallel Go builds" hint="Only matters for repos written in Go. Limits how many agents can compile at once so your Mac stays responsive. Auto picks a safe number for this machine.">
                <select aria-label="Parallel Go builds" value={value("build.slots", "")} disabled={busy()} onChange={(e) => save("build.slots", e.currentTarget.value)}>
                  <option value="">Auto</option>
                  <For each={[1, 2, 3, 4, 5, 6, 7, 8]}>{(n) => <option value={n}>{n} at a time</option>}</For>
                </select>
              </Field>
              <Field inline label="Share Go build cache between agents" hint="Only matters for Go repos. Each agent works in its own copy of the repo, so builds normally start cold. This lets agents reuse each other's compiled output (Go's -trimpath). Tests keep real file paths when a test file uses runtime.Caller. Applies to newly started agents.">
                <Toggle on={value("build.go_trimpath", "true") === "true"} disabled={busy()} label="Share Go build cache" onChange={(v) => save("build.go_trimpath", v ? "true" : "false")} />
              </Field>
            </section>
            <StandingRulesSection />
          </Show>
          <Show when={showSec("models")}>
            <HelperModelsSection repos={store.repos() ?? []} models={models()} parentModel={model()} busy={busy()} />
            <section class="ws-section">
              <h2>Agent budget</h2>
              <Field label="Tokens per agent tree" hint="An agent and all its helpers share one budget. Past it, the whole tree stops and waits for you. 0 turns budgets off.">
                <Input type="number" min="0" step="100000" value={value("tree_budget_tokens", "5000000")} onChange={e => {
                  const n = Number(e.currentTarget.value);
                  if (!Number.isInteger(n) || n < 0) { setError("The budget must be a whole number of tokens."); return; }
                  save("tree_budget_tokens", n);
                }} />
              </Field>
            </section>
          </Show>
          <Show when={showSec("security")}>
            <StrictSandboxSection busy={busy()} />
          </Show>
          <Show when={showSec("tools")}>
            <PlaybooksSection busy={busy()} />
            <McpServersSection repos={store.repos() ?? []} />
          </Show>
          <Show when={showSec("storage")}>
            <Storage refreshTick={storageTick()} />
            <section class="ws-section">
              <h2>Teardown</h2>
              <Field label="Cleanup mode" hint="Unsaved or unmerged work always requires confirmation." title="Ask is the default. Auto removes eligible idle resources without prompting, except unsaved or unmerged work.">
                <Segmented value={value("teardown.mode", "ask")} options={[{ value: "ask", label: "Ask" }, { value: "auto", label: "Auto" }]} onChange={v => save("teardown.mode", v)} />
              </Field>
              <div class="ws-row">
                <Field label="Idle timeout (hours)" hint="Flag idle agent resources after this period.">
                  <Input type="number" min="1" max="8760" value={value("teardown.idle_hours", "4")} onChange={e => hours("teardown.idle_hours", e.currentTarget.value)} />
                </Field>
                <Field label="Failed worktree retention (hours)" hint="Keep failed or stopped worktrees for inspection.">
                  <Input type="number" min="1" max="8760" value={value("teardown.failed_hours", "24")} onChange={e => hours("teardown.failed_hours", e.currentTarget.value)} />
                </Field>
              </div>
              <p class="ws-muted" title="Containers survive app quit. Review worktrees stay until accepted or discarded. Cleanup deletes resources permanently; agent scratch space is removed with its owner.">
                Containers survive app quit; cleanup removes resources permanently.
              </p>
            </section>
            <Cleanup />
          </Show>
          <Show when={showSec("about")}>
            <section class="ws-section"><h2>About</h2>
              <div class="ws-kv"><span>Version</span><div class="ws-row update-row"><UpdateControls update={useUpdate()} version={status().version} showCheck /></div></div>
              <div class="ws-kv"><span>Desk runtime</span><Badge tone={status().desk?.ok ? "secure" : "strict"}>{status().desk?.ok ? "Running" : "Unavailable"}</Badge></div>
              <Show when={status().desk?.error}><p class="ws-alert">{status().desk.error}</p></Show>
              <div class="ws-kv"><span>Gateway</span><code class="ws-path">{status().gateway || "Not running"}</code></div>
              <div class="ws-kv"><span>Application data</span><code class="ws-path" title={status().data_dir}>{status().data_dir || "Unavailable"}</code></div>
            </section>
          </Show>
        </div>
      </div>
    </Show>
  </Page>;
}
