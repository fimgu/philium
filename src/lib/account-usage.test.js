import test from "node:test";
import assert from "node:assert/strict";
import { countdown, tightest, tone } from "./account-usage.js";

const NOW = 1_800_000_000_000;
const s = NOW / 1000;

test("countdown formats days, hours, minutes and seconds", () => {
  assert.equal(countdown(s + 2 * 86400 + 4 * 3600 + 5, NOW), "2d 4h");
  assert.equal(countdown(s + 3 * 3600 + 7 * 60, NOW), "3h 07m");
  assert.equal(countdown(s + 4 * 60 + 9, NOW), "4m 09s");
  assert.equal(countdown(s - 10, NOW), "now");
  assert.equal(countdown(null, NOW), "");
});

test("tones", () => {
  assert.equal(tone(50), "ok");
  assert.equal(tone(70), "warn");
  assert.equal(tone(95), "hot");
});

const acct = (name, windows, extra = {}) => ({ provider_name: name, enabled: true, windows, ...extra });
const w = (name, used_percent, extra = {}) => ({ name, used_percent, resets_at: s + 3600, ...extra });

test("tightest picks the most used window", () => {
  assert.equal(tightest(acct("A", [w("5h", 10), w("7d", 80)])).name, "7d");
  assert.equal(tightest(acct("A", [])), null);
});
