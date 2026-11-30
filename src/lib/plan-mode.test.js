import test from "node:test";
import assert from "node:assert/strict";
import { planLabel, approveLabel } from "./plan-mode.js";

test("plan label shows only while locked and names the pending revision", () => {
  assert.equal(planLabel(undefined), null);
  assert.equal(planLabel({ locked: false, revision: 3 }), null);
  assert.equal(planLabel({ locked: true, revision: 0 }), "Planning");
  assert.equal(planLabel({ locked: true, revision: 2 }), "Plan pending · rev 2");
});

test("approve names the revision being approved", () => {
  assert.equal(approveLabel({ locked: true, revision: 0 }), "Exit plan");
  assert.equal(approveLabel({ locked: true, revision: 4 }), "Approve rev 4");
});
