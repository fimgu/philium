import { Show } from 'solid-js';
import { activeRepoId, useStore } from '../lib/store.js';
import { Empty, Page } from '../ui/kit.jsx';
import { githubIdentity } from '../lib/github.js';
import { PrReviewer } from './pr-review.jsx';

export default function Review() {
  const store = useStore();
  const workspace = () => store.repos()?.find(r => r.id === activeRepoId());
  const hasRemote = () => Boolean(githubIdentity(workspace()?.remote_url));

  return (
    <Page title="Review" sub="Start, watch, decide, post">
      <div class="sheet">
        <Show
          when={workspace()?.id}
          keyed
          fallback={<Empty title="Select a workspace" body="Choose a repository in the sidebar to review its pull requests." />}
        >
          {id => (
            <Show
              when={hasRemote()}
              fallback={<Empty title="No GitHub remote" body="Add a GitHub remote to this repository to review its pull requests." />}
            >
              <PrReviewer repo={id} />
            </Show>
          )}
        </Show>
      </div>
    </Page>
  );
}
