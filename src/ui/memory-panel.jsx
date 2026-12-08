import { For, Show, createSignal } from 'solid-js';
import { createResource } from '../lib/resource.js';
import { Button, Card, Field, Input, Select, TextArea, Badge, toast, confirm, createLoadErrors, LoadError } from './kit.jsx';
import { rpc } from '../lib/rpc.js';
import { useVisibleEvent } from '../lib/visibility.js';
import { relTime, memoryAuthor } from '../lib/memory.js';

const KINDS = [
  { value: 'rule', label: 'Rule (agents follow it)' },
  { value: 'convention', label: 'Convention' },
  { value: 'gotcha', label: 'Gotcha' },
  { value: 'howto', label: 'How-to' },
  { value: 'fact', label: 'Fact' },
];

function Editor(props) {
  const m = props.note || {};
  const [kind, setKind] = createSignal(m.kind || 'convention');
  const [title, setTitle] = createSignal(m.title || '');
  const [body, setBody] = createSignal(m.body || '');
  const [files, setFiles] = createSignal((m.files || []).join(', '));
  const [busy, setBusy] = createSignal(false);
  async function save(e) {
    e?.preventDefault();
    if (!title().trim() || busy()) return;
    setBusy(true);
    try {
      await rpc('memory.save', {
        repo_id: props.repo, kind: kind(), title: title(), body: body(),
        files: files().split(',').map((f) => f.trim()).filter(Boolean),
        ...(m.id ? { replaces: m.id } : {}),
      }, { action: true });
      props.onDone?.(true);
    } catch (err) { toast(String(err), 'danger'); } finally { setBusy(false); }
  }
  return (
    <form class="memory-editor" onSubmit={save}>
      <div class="row" style={{ gap: '8px' }}>
        <div style={{ width: '200px' }}><Field label="Kind"><Select value={kind()} onValue={setKind} options={KINDS} /></Field></div>
        <div class="grow"><Field label="Note"><Input value={title()} onValue={setTitle} placeholder="One sentence the next agent should know" maxlength="160" /></Field></div>
      </div>
      <Field label="Detail" hint="Optional."><TextArea rows="2" value={body()} onValue={setBody} maxlength="2000" /></Field>
      <Field label="Files" hint="Repo-relative paths it is about, comma separated. Agents touching them see it first."><Input mono value={files()} onValue={setFiles} placeholder="src/lib/rpc.js, docs/" /></Field>
      <div class="row" style={{ 'justify-content': 'flex-end', gap: '8px' }}>
        <Button size="sm" onClick={() => props.onDone?.(false)}>Cancel</Button>
        <Button size="sm" variant="primary" type="submit" busy={busy()} disabled={!title().trim() || busy()}>{m.id ? 'Save new version' : 'Add note'}</Button>
      </div>
    </form>
  );
}

/** Repo memory on the checkout home: what agents and the person keep for this repo. */
export function MemoryPanel(props) {
  const [q, setQ] = createSignal('');
  const [editing, setEditing] = createSignal(null);
  const [errors, wrap] = createLoadErrors();
  const [notes, { refetch }] = createResource(() => [props.repo, q()], ([repo, query]) =>
    wrap(rpc('memory.list', { repo_id: repo, q: query }, { local: true }), []));
  useVisibleEvent('memory:changed', (p) => { if (!p?.repo_id || p.repo_id === props.repo) refetch(); }, { debounceMs: 200 });

  async function remove(m) {
    if (!(await confirm('Delete this note?', `"${m.title}" and its earlier versions are removed for good. Agents will no longer see it.`, { danger: true, ok: 'Delete' }))) return;
    try { await rpc('memory.delete', { id: m.id }, { action: true }); refetch(); } catch (e) { toast(String(e), 'danger'); }
  }
  const done = (saved) => { setEditing(null); if (saved) refetch(); };

  return (
    <section class="home-sec memory-panel" aria-label="Memory">
      <div class="row" style={{ 'margin-bottom': '8px', gap: '8px' }}>
        <h2 class="grow">Memory <Show when={(notes() || []).length}><small class="faint">({notes().length})</small></Show></h2>
        <Input class="memory-search" value={q()} onValue={setQ} placeholder="Search notes" aria-label="Search memory" />
        <Button size="sm" variant="primary" onClick={() => setEditing({})}>Add note</Button>
      </div>
      <LoadError what="memory" errors={errors()} onRetry={refetch} />
      <Card style={{ padding: 0, overflow: 'hidden' }}>
        <Show when={editing() && !editing().id}><Editor repo={props.repo} onDone={done} /></Show>
        <For each={notes() || []} fallback={
          <p class="small faint" style={{ padding: '14px', margin: 0 }}>
            {q() ? 'No note matches.' : 'No notes yet. Agents save what the next agent should know here, and you can add rules they follow.'}
          </p>}>
          {(m) => (
            <Show when={editing()?.id !== m.id} fallback={<Editor repo={props.repo} note={m} onDone={done} />}>
              <div class="memory-row" data-kind={m.kind} data-source={m.source}>
                <div class="grow">
                  <div class="row" style={{ gap: '6px' }}>
                    <Badge tone={m.kind === 'rule' ? 'strict' : ''}>{m.kind}</Badge>
                    <span class="memory-title">{m.title}</span>
                    <Show when={m.stale}><Badge tone="danger" title="Every file this note is about is gone. Agents no longer see it at start.">stale</Badge></Show>
                  </div>
                  <Show when={m.body}><p class="small" style={{ margin: '2px 0 0' }}>{m.body}</p></Show>
                  <p class="small faint" style={{ margin: '2px 0 0' }}>
                    by {memoryAuthor(m)} · {relTime(m.updated_at)}
                    <Show when={m.uses > 0}> · read {m.uses} {m.uses === 1 ? 'time' : 'times'}</Show>
                    <Show when={(m.files || []).length}> · <span class="mono">{m.files.join(', ')}</span></Show>
                  </p>
                </div>
                <div class="row" style={{ gap: '4px' }}>
                  <Button size="sm" onClick={() => setEditing(m)}>Edit</Button>
                  <Button size="sm" variant="ghost" onClick={() => remove(m)} aria-label={`Delete ${m.title}`}>Delete</Button>
                </div>
              </div>
            </Show>
          )}
        </For>
      </Card>
    </section>
  );
}
