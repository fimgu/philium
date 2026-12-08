import test from "node:test";
import assert from "node:assert/strict";
import { setupSteps, setupComplete, setupVisible } from "./setup-steps.js";

const done = {
  providers: [{ id: "p" }], repos: [{ id: "r" }],
  github: { installed: true, signed_in: true }, notifications: false, skills: 0, mcp: 0,
};

test("a fresh install shows every step as not done", () => {
  const rows = setupSteps({ providers: [], repos: [], github: { installed: false }, notifications: false, skills: 0, mcp: 0 });
  assert.equal(rows.length, 5);
  assert.ok(rows.every((r) => !r.done));
  assert.ok(setupVisible(rows));
  assert.match(rows.find((r) => r.id === "github").detail, /PATH/);
});

test("hides once required steps are done, even with optional ones open", () => {
  const rows = setupSteps(done);
  assert.ok(setupComplete(rows));
  assert.ok(!setupVisible(rows));
  assert.ok(rows.filter((r) => r.optional).every((r) => !r.done));
});

test("stays hidden while required state is still loading", () => {
  assert.ok(!setupVisible(setupSteps({ ...done, providers: undefined, repos: [] })));
});

test("installed-but-signed-out GitHub reads calmly", () => {
  const rows = setupSteps({ ...done, github: { installed: true, signed_in: false } });
  assert.match(rows.find((r) => r.id === "github").detail, /Installed/);
  assert.ok(setupVisible(rows));
});

test("optional rows reflect notifications and extensions", () => {
  const rows = setupSteps({ ...done, notifications: true, skills: 2, mcp: 1 });
  for (const id of ["notifications", "extensions"]) assert.ok(rows.find((r) => r.id === id).done, id);
});
