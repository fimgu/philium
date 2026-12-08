import { createMemo, createSignal, For, Show } from 'solid-js';
import { activeRepoId, useStore } from '../lib/store.js';
import { go } from '../lib/nav.js';
import { rpc } from '../lib/rpc.js';
import { Button, Empty, Page, toast } from '../ui/kit.jsx';
import { githubIdentity } from '../lib/github.js';
import { PrReviewer } from './pr-review.jsx';

function BranchReviewBar(props) {
  const [selectedId, setSelectedId] = createSignal('');
  const [busy, setBusy] = createSignal(false);
  const chosen = () => props.agents.find(a => a.id === selectedId()) || props.agents[0];

  async function startBranchReview() {
    const target = chosen();
    if (!target || busy()) return;
    setBusy(true);
    try {
      const brief = `Review branch "${target.branch}" from agent ${target.name} against the repository base. Inspect the diff, run repo tests/checks, and report findings by severity.`;
      const reviewer = await rpc('agents.spawn', {
        role: 'reviewer',
        repo_id: props.repoId,
        base: target.branch,
        brief,
      }, { action: true });
      toast(`Reviewer ${reviewer.name} started on ${target.branch}`, 'secure');
      go('agents', { id: reviewer.id });
    } catch (e) {
      toast(String(e), 'danger');
    } finally {
      setBusy(false);
    }
  }

  return (
    <section aria-label="Branch review">
      <div class="row" style={{ 'flex-wrap': 'wrap', gap: '8px' }}>
        <strong class="small">Agent branch</strong>
        <select
          aria-label="Pick an active agent branch"
          value={chosen()?.id || ''}
          onChange={e => setSelectedId(e.currentTarget.value)}
        >
          <For each={props.agents}>
            {a => <option value={a.id}>{a.name} · {a.branch}</option>}
          </For>
        </select>
        <Button size="sm" variant="primary" busy={busy()} disabled={!chosen()} onClick={startBranchReview}>
          Review with agent
        </Button>
        <Show when={chosen()}>
          {a => (
            <Button
              size="sm"
              variant="ghost"
              onClick={() => go('code', { repo_id: props.repoId, ...(a().worktree_id ? { worktree_id: a().worktree_id } : {}) })}
            >
              Inspect diff
            </Button>
          )}
        </Show>
      </div>
    </section>
  );
}

export default function Review() {
  const store = useStore();
  const workspace = () => store.repos()?.find(r => r.id === activeRepoId());
  const slug = () => githubIdentity(workspace()?.remote_url);
  // Key by stable values, not the repo row object: background refresh is not a switch.
  const key = () => slug() && JSON.stringify([activeRepoId(), slug()]);

  const branchAgents = createMemo(() => {
    const id = workspace()?.id;
    if (!id) return [];
    return (store.agents() ?? []).filter(a => a.repo_id === id && a.branch);
  });

  return (
    <Page title="Review" sub="Pull request and branch review">
      <div class="sheet">
        <Show
          when={workspace()?.id}
          keyed
          fallback={<Empty title="Select a workspace" body="Choose a repository in the sidebar to review a PR or branch." />}
        >
          {id => (
            <>
              <PrReviewer repo={id} />
              <Show when={!key() && !branchAgents().length}>
                <Empty title="No PR remote or agent branch" body="Add a GitHub remote for PR links, or start an agent to review its branch." />
              </Show>
              <Show when={branchAgents().length}>
                <BranchReviewBar repoId={id} agents={branchAgents()} />
              </Show>
            </>
          )}
        </Show>
      </div>
    </Page>
  );
}
