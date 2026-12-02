import test from "node:test";
import assert from "node:assert/strict";
import { createRoot, createSignal } from "solid-js";
import { isServer } from "solid-js/web";
import { createResource } from "./resource.js";

const tick = () => new Promise((r) => setTimeout(r, 5));

// Resources only load in Solid's browser build: run with `node --conditions=browser --test`.
test("a refresh keeps the loaded value until the new one arrives", { skip: isServer }, async () => {
  let n = 0;
  const [key, setKey] = createSignal("a");
  const [res, { refetch }] = createRoot(() => createResource(key, async (k) => `${k}${++n}`));
  await tick();
  assert.equal(res(), "a1");
  refetch();
  assert.equal(res.state, "refreshing");
  assert.equal(res(), "a1", "refresh shows the last value");
  await tick();
  assert.equal(res(), "a2");
  setKey("b");
  await tick();
  assert.equal(res(), "b3");
});
