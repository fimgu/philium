// Catch a transcript view up with everything after the last event it shows. Live batches that
// arrive while the screen is hidden are coalesced away (see useVisibleEvent), so a view that
// becomes visible again must refetch instead of replaying the last batch.
export async function catchUpEvents({ id, events, setEvents, merge, stillCurrent, fetch, onMerged = () => {} }) {
  const pageSize = 5000;
  // Pages are bounded so a backend that keeps reporting has_more cannot spin forever.
  for (let page = 0; page < 100; page++) {
    const after = events().at(-1)?.seq ?? 0;
    let result;
    try {
      result = await fetch("agents.events", { id, after, limit: pageSize, page: true }, { local: true, fresh: true });
    } catch {
      return;
    }
    const evs = Array.isArray(result) ? result : result?.events;
    if (!stillCurrent() || !Array.isArray(evs) || !evs.length) return;
    setEvents((cur) => {
      const next = merge(cur, evs);
      onMerged(next);
      return next;
    });
    if (!(result?.has_more ?? evs.length === pageSize)) return;
  }
}
