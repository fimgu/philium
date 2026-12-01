import test from "node:test";
import assert from "node:assert/strict";
import { currentStep, turnElapsed, fmtDuration } from "./agent-progress.js";

test("current step describes running tool in plain English", () => {
  const s = currentStep({ state: "running" }, { phase: "working", current_tool: { tool: "mcp_philium_shell_run", arguments: { description: "Run tests" } }, tools_running: 1 });
  assert.equal(s, "Shell: Run tests");
});
test("waiting and idle states", () => {
  assert.equal(currentStep({ state: "waiting" }, null), "Waiting for your approval");
  assert.equal(currentStep({ state: "running" }, { phase: "thinking" }), "Thinking");
  assert.equal(currentStep({ state: "idle" }, { phase: "idle" }), "Idle");
});
test("elapsed", () => {
  assert.equal(fmtDuration(65_000), "1m 05s");
  assert.equal(turnElapsed({ phase: "idle", turn_started_at: 0, turn_ended_at: 3_000 }), "");
  assert.equal(turnElapsed({ phase: "idle", turn_started_at: 1, turn_ended_at: 3_001 }), "3s");
  assert.equal(turnElapsed({ phase: "working", turn_started_at: 1000 }, 7_200_000), "1h 59m");
});
test("plan view: intent, phase dots, current item and count", async () => {
  const { planView } = await import("./agent-progress.js");
  assert.equal(planView(null), null);
  assert.equal(planView({ phases: [] }), null, "no intent, no plan");
  const v = planView({ intent: "Fix login", done: 1, total: 3, current: { phase: "Fix", text: "Patch handler", status: "active" },
    phases: [{ name: "Find", state: "done", done: 1, total: 1 }, { name: "Fix", state: "active", done: 0, total: 2 }] });
  assert.deepEqual(v.dots.map((d) => d.state), ["done", "active"]);
  assert.equal(v.current, "Patch handler");
  assert.equal(v.count, "1/3");
  assert.equal(planView({ intent: "x", done: 0, total: 1, current: { text: "Need creds", status: "blocked" }, phases: [] }).current, "Blocked: Need creds");
  assert.equal(planView({ intent: "x", done: 2, total: 2, current: null, phases: [] }).current, "All steps done");
});
