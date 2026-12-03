// Settings → Native E2E: the person registers runners and the test workspace, and approves it.
// Agents have no tool for any of this; secrets go to the local vault and are never shown again.
import { createSignal, onMount, Show, For } from "solid-js";
import { Button, Field, Input, TextArea, Badge, confirm, toast } from "../ui/kit.jsx";
import { rpc } from "../lib/rpc.js";

const blankBackend = () => ({ host: "", port: "", admin_user: "", admin_password: "", adaptive_host: "" });

/** Philium's own throwaway test VMs for one OS: in use, preparing, or why not available. */
function VmRow(p) {
  const v = () => p.vm || {};
  return (
    <>
      <div class="ws-kv"><span>{p.label} <Show when={p.tag}><code>{p.tag}</code></Show></span>
        <div class="ws-row">
          <Badge tone={v().available ? (v().preparing ? "accent" : "secure") : "strict"}>
            {v().available ? (v().preparing ? p.busy : `${(v().vms || []).filter((x) => x.kind === "lease").length}/${v().size?.max_running} in use`) : "Unavailable"}
          </Badge>
          <Show when={v().available && !v().preparing}>
            <Button size="sm" onClick={() => rpc(p.method).then((r) => toast(r.ready ? "VM image is ready" : r.detail)).then(p.load)}>Prepare image now</Button>
          </Show>
        </div>
      </div>
      <Show when={v().preparing || v().detail || v().last_error}>
        <p class="ws-muted small">{v().preparing ? `Now: ${v().preparing}` : v().detail || v().last_error}</p>
      </Show>
    </>
  );
}

export function NativeE2ESection() {
  const [st, setSt] = createSignal(null);
  const [err, setErr] = createSignal("");
  const [runner, setRunner] = createSignal({ name: "", base_url: "", token: "" });
  const [ws, setWs] = createSignal({ name: "", url: "", service_token: "", desktop_contexts: "", test_user_email: "" });
  const [pg, setPg] = createSignal(blankBackend());
  const [my, setMy] = createSignal(blankBackend());
  const load = async () => {
    try { setSt(await rpc("native.status")); setErr(""); } catch (e) { setErr(String(e?.message || e)); }
  };
  onMount(load);
  const upd = (sig, set, k) => (v) => set({ ...sig(), [k]: v });
  const backend = (b) => (b.host.trim() ? { ...b, port: Number(b.port) || b.port, adaptive_host: b.adaptive_host || undefined } : undefined);

  const addRunner = async () => {
    await rpc("native.runner_register", runner());
    setRunner({ name: "", base_url: "", token: "" });
    toast("Runner registered");
    await load();
  };
  const addWorkspace = async () => {
    await rpc("native.workspace_register", { ...ws(), backends: { postgres: backend(pg()), mysql: backend(my()) } });
    setWs({ name: "", url: "", service_token: "", desktop_contexts: "", test_user_email: "" });
    setPg(blankBackend()); setMy(blankBackend());
    toast("Workspace saved. Approve it to let agents create fixtures.");
    await load();
  };
  const approve = async (w) => {
    if (!(await confirm("Approve test workspace", `Agents may create and delete test databases, resources, authorizations and sessions in ${w.url}. Only approve a workspace used for testing.`, { ok: "Approve" }))) return;
    await rpc("native.workspace_approve", { id: w.id });
    await load();
  };
  const remove = async (kind, id, label) => {
    if (!(await confirm(`Remove ${label}`, "Its stored secrets are deleted from the vault.", { danger: true, ok: "Remove" }))) return;
    await rpc(`native.${kind}_remove`, { id });
    await load();
  };

  const backendFields = (label, sig, set) => (
    <details>
      <summary>{label} admin connection (optional)</summary>
      <div class="ws-row">
        <Field label="Host"><Input mono value={sig().host} onValue={upd(sig, set, "host")} /></Field>
        <Field label="Port"><Input mono value={sig().port} onValue={upd(sig, set, "port")} /></Field>
        <Field label="Admin user"><Input mono value={sig().admin_user} onValue={upd(sig, set, "admin_user")} /></Field>
        <Field label="Admin password"><Input mono type="password" autocomplete="off" value={sig().admin_password} onValue={upd(sig, set, "admin_password")} /></Field>
      </div>
      <Field label="Host as Adaptive sees it" hint="Leave empty if the same."><Input mono value={sig().adaptive_host} onValue={upd(sig, set, "adaptive_host")} /></Field>
    </details>
  );

  return (
    <section class="ws-section">
      <h2>Native desktop testing</h2>
      <p class="ws-muted small">Dedicated macOS and Windows test machines that agents lease one at a time. Setup steps are in docs/NATIVE-E2E.md.</p>
      <Show when={err()}><p class="ws-alert" role="alert">{err()}</p></Show>
      <Show when={st()}>
        <Show when={st().missing?.length} fallback={<p><Badge tone="secure">Ready</Badge></p>}>
          <ul class="ws-muted"><For each={st().missing}>{(m) => <li>{m}</li>}</For></ul>
        </Show>
        <VmRow label="macOS test VMs on this Mac" vm={st().macos_vms} tag={st().macos_vms?.base?.release} method="native.vm_prepare" busy="Preparing image" load={load} />
        <VmRow label="Windows test VMs on this Mac" vm={st().windows_vms} method="native.win_vm_prepare" busy="Installing Windows (once, about an hour)" load={load} />
        <For each={st().runners}>
          {(r) => (
            <div class="ws-kv"><span>{r.name} <code>{r.os}/{r.arch}</code></span>
              <div class="ws-row">
                <Badge tone={r.live?.reachable ? (r.live?.gui?.session ? "secure" : "accent") : "strict"}>{r.live?.reachable ? (r.live?.busy ? "Leased" : r.live?.gui?.session ? "Idle" : "No GUI session") : "Unreachable"}</Badge>
                <Show when={r.lease}><Button size="sm" onClick={() => rpc("native.lease_release", { id: r.lease.id }).then(load)}>Release lease</Button></Show>
                <Button size="sm" onClick={() => remove("runner", r.name, r.name)}>Remove</Button>
              </div>
            </div>
          )}
        </For>
        <For each={st().workspaces}>
          {(w) => (
            <div class="ws-kv"><span>{w.name} <code>{w.url}</code></span>
              <div class="ws-row">
                <Badge tone={w.approved ? "secure" : "accent"}>{w.approved ? "Approved" : "Not approved"}</Badge>
                <Show when={!w.approved}><Button size="sm" variant="primary" onClick={() => approve(w)}>Approve</Button></Show>
                <Button size="sm" onClick={() => remove("workspace", w.id, w.name)}>Remove</Button>
              </div>
            </div>
          )}
        </For>
      </Show>
      <details>
        <summary>Add a runner</summary>
        <div class="ws-row">
          <Field label="Name"><Input mono value={runner().name} onValue={upd(runner, setRunner, "name")} placeholder="mac-1" /></Field>
          <Field label="Address" hint="https, or http over an SSH tunnel or private network."><Input mono value={runner().base_url} onValue={upd(runner, setRunner, "base_url")} placeholder="http://127.0.0.1:7381" /></Field>
        </div>
        <Field label="Token" hint="Printed once by `node runner.mjs init`. Stored in the local vault."><Input mono type="password" autocomplete="off" value={runner().token} onValue={upd(runner, setRunner, "token")} /></Field>
        <Button variant="primary" disabled={!runner().name || !runner().base_url || !runner().token} onClick={addRunner}>Check and add</Button>
      </details>
      <details>
        <summary>Add the test workspace</summary>
        <div class="ws-row">
          <Field label="Name"><Input mono value={ws().name} onValue={upd(ws, setWs, "name")} placeholder="adaptive-test" /></Field>
          <Field label="Workspace URL"><Input mono value={ws().url} onValue={upd(ws, setWs, "url")} placeholder="https://your-test-workspace" /></Field>
          <Field label="Test user email"><Input mono value={ws().test_user_email} onValue={upd(ws, setWs, "test_user_email")} /></Field>
        </div>
        <Field label="Service token" hint="A workspace admin token for the Terraform API. Test workspace only."><Input mono type="password" autocomplete="off" value={ws().service_token} onValue={upd(ws, setWs, "service_token")} /></Field>
        <Field label="Desktop sign-in" hint="Contents of ~/.adaptive/token for the test user, from a machine signed in to the test workspace."><TextArea mono rows="3" value={ws().desktop_contexts} onValue={upd(ws, setWs, "desktop_contexts")} /></Field>
        {backendFields("PostgreSQL", pg, setPg)}
        {backendFields("MySQL", my, setMy)}
        <Button variant="primary" disabled={!ws().name || !ws().url || !ws().service_token || !ws().desktop_contexts || !ws().test_user_email} onClick={addWorkspace}>Save</Button>
      </details>
    </section>
  );
}
