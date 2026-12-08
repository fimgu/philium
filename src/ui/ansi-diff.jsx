// Read-only ANSI data using the same xterm renderer as live terminals.
import { createEffect, on, onMount, onCleanup } from "solid-js";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { safeAnsi } from "../lib/ansi-diff.js";

export function AnsiDiff(props) {
  let el, term, observer;
  const write = () => {
    if (!term) return;
    // A live update keeps the reader's place; a new diff starts at the top.
    const y = props.keepScroll ? term.buffer.active.viewportY : 0;
    term.reset();
    term.write(safeAnsi(props.text).replace(/\r?\n/g, "\r\n"), () => (y ? term?.scrollToLine(y) : term?.scrollToTop()));
  };
  onMount(() => {
    term = new Terminal({ disableStdin: true, cursorBlink: false, cursorInactiveStyle: "none", fontSize: 12,
      scrollback: 100000, cols: 120, rows: 24, theme: { background: "#0e1015", foreground: "#d9dee6" } });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(el);
    observer = new ResizeObserver(() => { try { fit.fit(); } catch {} });
    observer.observe(el);
    write();
  });
  createEffect(on(() => props.text, write, { defer: true }));
  onCleanup(() => { observer?.disconnect(); term?.dispose(); term = null; });
  return <div ref={el} aria-label="Read-only Delta diff" style={props.fitLines
    // Sized to its content (up to a cap) when stacked with others, e.g. per-agent groups.
    ? { height: `${Math.min(480, Math.max(48, (props.text ?? "").split("\n").length * 17 + 8))}px`, overflow: "hidden" }
    : { flex: 1, "min-height": "240px", overflow: "hidden" }} />;
}
