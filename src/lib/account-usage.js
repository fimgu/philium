// Live account usage (usage.accounts), shown on Providers.
// One poller for the whole app: refresh on demand and every 60s while a
// subscribed screen is visible. The backend caches for 20s and keeps the last
// good result marked stale, so a failed refresh never blanks the cards.
import { createSignal } from "solid-js";
import { rpc } from "./rpc.js";

const [data, setData] = createSignal(null);
let inflight = null;

export function refreshAccountUsage(force = false) {
  if (inflight && !force) return inflight;
  inflight = rpc("usage.accounts", { force })
    .then(setData)
    .catch(() => {}) // The pill keeps its last value; each account carries its own error.
    .finally(() => {
      inflight = null;
    });
  return inflight;
}

/** Usage for one provider id, or undefined. */
export const usageFor = (id) => data()?.accounts?.find((a) => a.provider_id === id);

/** "2d 4h", "3h 12m", "4m 09s", "now". `at` is unix seconds. */
export function countdown(at, nowMs) {
  if (!at) return "";
  let s = Math.max(0, Math.round(at - nowMs / 1000));
  if (s === 0) return "now";
  const d = Math.floor(s / 86400);
  s -= d * 86400;
  const h = Math.floor(s / 3600);
  s -= h * 3600;
  const m = Math.floor(s / 60);
  s -= m * 60;
  if (d) return `${d}d ${h}h`;
  if (h) return `${h}h ${String(m).padStart(2, "0")}m`;
  return `${m}m ${String(s).padStart(2, "0")}s`;
}

/** ok / warn / hot tone for a percentage used. */
export const tone = (pct) => (pct >= 90 ? "hot" : pct >= 70 ? "warn" : "ok");

/** Most constrained window, shown by the pill. */
export function tightest(account) {
  const ws = account?.windows ?? [];
  return ws.reduce((a, w) => (!a || w.used_percent > a.used_percent ? w : a), null);
}
