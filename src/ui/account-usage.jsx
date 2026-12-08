import { Show } from "solid-js";
import { useClock } from "../lib/visibility.js";
import { countdown, tone, tightest } from "../lib/account-usage.js";
import "../styles/account-usage.css";

/** Compact pill for Providers cards: tightest window plus live countdown. */
export function AccountUsagePill(props) {
  const now = useClock(1000);
  const w = () => tightest(props.account);
  return (
    <Show when={props.account}>
      <Show
        when={w()}
        fallback={
          <Show when={props.account.error || props.account.key_status}>
            <span class={`au-pill ${props.account.error ? "hot" : "ok"}`} title={props.account.error || ""}>
              {props.account.error ? "Usage unavailable" : `Key ${props.account.key_status}`}
            </span>
          </Show>
        }
      >
        <span
          class={`au-pill ${tone(w().used_percent)}`}
          title={props.account.windows.map((x) => `${x.name}: ${Math.round(x.used_percent)}% used`).join("\n")}
        >
          <span class="au-pill-bar"><span style={{ width: `${Math.min(100, w().used_percent)}%` }} /></span>
          {w().name} {Math.round(w().used_percent)}%
          <Show when={w().resets_at}><span class="faint">· {countdown(w().resets_at, now())}</span></Show>
          <Show when={props.account.stale}><span class="faint">· stale</span></Show>
        </span>
      </Show>
    </Show>
  );
}
