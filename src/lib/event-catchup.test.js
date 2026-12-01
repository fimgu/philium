import test from "node:test";
import assert from "node:assert/strict";

// Fake Tauri: listen() registers a callback id, and emit() below calls it like the backend would.
const callbacks = new Map();
let nextCb = 1;
const handlers = new Map();
globalThis.window = {
  __TAURI_INTERNALS__: {
    transformCallback: (fn) => { const id = nextCb++; callbacks.set(id, fn); return id; },
    invoke: async (cmd, args) => {
      if (cmd === "plugin:event|listen") { handlers.set(args.event, callbacks.get(args.handler)); return 1; }
      return null;
    },
  },
  addEventListener() {}, removeEventListener() {},
};
const docListeners = {};
globalThis.document = { hidden: false, addEventListener: (t, fn) => { docListeners[t] = fn; }, removeEventListener() {} };
const setHidden = (h) => { globalThis.document.hidden = h; docListeners.visibilitychange?.(); };
const emit = (event, payload) => handlers.get(event)?.({ event, payload });
const flush = async () => { for (let i = 0; i < 5; i++) await new Promise((r) => setImmediate(r)); };

const { createRoot, createSignal } = await import("solid-js/dist/solid.js");
const { catchUpEvents } = await import("./event-catchup.js");
// Plain `node --test` (CI) resolves "solid-js" to the server build, where effects never re-run.
// Load visibility.js against the browser build, like the other reactive tests here.
const { readFileSync, writeFileSync, rmSync } = await import("node:fs");
const solidUrl = new URL("../../node_modules/solid-js/dist/solid.js", import.meta.url).href;
const rpcUrl = new URL("./rpc.js", import.meta.url).href;
const visSrc = readFileSync(new URL("./visibility.js", import.meta.url), "utf8")
  .replace(/from "solid-js"/g, `from "${solidUrl}"`)
  .replace(/from "\.\/rpc\.js"/g, `from "${rpcUrl}"`);
const visTmp = new URL("./.visibility.browser.test-tmp.mjs", import.meta.url);
writeFileSync(visTmp, visSrc);
const { useVisibleEvent } = await import(visTmp.href).finally(() => rmSync(visTmp, { force: true }));

const merge = (cur, evs) => [...cur, ...evs.filter((e) => !cur.some((c) => c.seq === e.seq))].sort((a, b) => a.seq - b.seq);
const ev = (seq) => ({ seq, type: "tool.finished" });

test("catch-up fetches everything after the last shown event, across pages", async () => {
  const backend = Array.from({ length: 12 }, (_, i) => ev(i + 1));
  const [events, setEvents] = createSignal([ev(1), ev(2)]);
  const calls = [];
  const fetch = async (_m, { after }) => {
    calls.push(after);
    const rest = backend.filter((e) => e.seq > after);
    return { events: rest.slice(0, 4), has_more: rest.length > 4 };
  };
  await catchUpEvents({ id: "a", events, setEvents, merge, stillCurrent: () => true, fetch });
  assert.deepEqual(events().map((e) => e.seq), backend.map((e) => e.seq));
  assert.deepEqual(calls, [2, 6, 10]);
});

test("catch-up drops results for a view that switched agents meanwhile", async () => {
  const [events, setEvents] = createSignal([ev(1)]);
  await catchUpEvents({ id: "a", events, setEvents, merge, stillCurrent: () => false, fetch: async () => ({ events: [ev(2)] }) });
  assert.deepEqual(events().map((e) => e.seq), [1]);
});

test("catch-up survives a failed request", async () => {
  const [events, setEvents] = createSignal([ev(1)]);
  await catchUpEvents({ id: "a", events, setEvents, merge, stillCurrent: () => true, fetch: async () => { throw new Error("down"); } });
  assert.deepEqual(events().map((e) => e.seq), [1]);
});

test("hidden screen: onResume runs once on becoming visible, batches sent while hidden are not replayed", async () => {
  const seen = [];
  let resumed = 0;
  createRoot(() => useVisibleEvent("t:test", (p) => seen.push(p.n), { onResume: () => resumed++ }));
  await flush();
  emit("t:test", { n: 1 });
  assert.deepEqual(seen, [1]);
  setHidden(true);
  emit("t:test", { n: 2 });
  emit("t:test", { n: 3 });
  setHidden(false);
  await flush();
  assert.deepEqual(seen, [1], "hidden batches must not be replayed as if they were the only ones");
  assert.equal(resumed, 1);
  emit("t:test", { n: 4 });
  assert.deepEqual(seen, [1, 4]);
});
