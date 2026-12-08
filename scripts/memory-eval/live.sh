#!/usr/bin/env bash
# Live check of repo memory with a real model (the signed-in `claude` CLI).
# Philium's MCP server runs from a test harness on a throwaway database with this checkout
# registered. Agent "wren" does a small task and may save what it learned. Agent "newt" then
# gets the start-up index Philium would build for its task and answers a question that needs it.
# Prints both transcripts' tool calls, the saved notes and newt's answer. Cleans up on exit.
set -euo pipefail
cd "$(dirname "$0")/../.."
OUT=$(mktemp -d "${TMPDIR:-/tmp}/philium-live-memory.XXXXXX")
HARNESS=""
cleanup() { touch "$OUT/stop" 2>/dev/null || true; [ -n "$HARNESS" ] && wait "$HARNESS" 2>/dev/null || true; [ -n "${KEEP:-}" ] && echo "kept $OUT" || rm -rf "$OUT"; }
trap cleanup EXIT

(cd src-tauri && PHILIUM_LIVE_MEMORY="$OUT" cargo test -q --bin philium live_memory_harness -- --ignored --exact memory_live_tests::live_memory_harness >"$OUT/harness.log" 2>&1) &
HARNESS=$!
for _ in $(seq 1 1200); do [ -f "$OUT/ready" ] && break; sleep 0.5; done
[ -f "$OUT/ready" ] || { cat "$OUT/harness.log"; exit 1; }
LINE=$(cat "$OUT/prompt-line.txt")
TOOLS=(Read Grep Glob "Bash(node --test:*)" "Bash(find:*)" "Bash(ls:*)" mcp__philium__memory_search mcp__philium__memory_get mcp__philium__memory_save)

agent() { # name, system prompt extra, task
  # Load MCP tools up front, as HAL does, instead of behind ToolSearch.
  # and switch off the CLI's own auto memory so only Philium's memory is in play.
  ENABLE_TOOL_SEARCH=false CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 timeout 300 claude -p "$3" --settings '{"autoMemoryEnabled":false}' --strict-mcp-config --mcp-config "$OUT/$1.json" --append-system-prompt "$2" \
    --allowedTools "${TOOLS[@]}" --max-turns 25 --output-format stream-json --verbose >"$OUT/$1.jsonl" 2>"$OUT/$1.err" || true
}
calls() { jq -r 'select(.type=="assistant") | .message.content[]? | select(.type=="tool_use") | "  \(.name) \(.input|tostring|.[0:220])"' "$OUT/$1.jsonl"; }

echo "== wren: discovers how to run the JS unit tests"
agent wren "You are agent wren working in this repo through Philium.
$LINE" "Work out the exact command that runs only the JavaScript unit tests under src/lib (not the Rust tests, not the browser render tests in scripts/render), run it once to confirm it works, and report it in one line. Do not edit files."
calls wren

TASK="Explain how to run the src/lib JavaScript unit tests in this repo."
printf '%s' "$TASK" >"$OUT/phase2"
for _ in $(seq 1 120); do [ -f "$OUT/indexed" ] && break; sleep 0.5; done
INDEX=$(cat "$OUT/newt-index.md")
echo "== newt's start-up index"; printf '%s\n' "${INDEX:-  (empty: wren saved nothing)}"

echo "== newt: must answer without rediscovering"
agent newt "You are agent newt working in this repo through Philium.
$LINE
$INDEX" "$TASK Answer in one line with the exact command. Do not run commands or read files unless memory has nothing."
calls newt
echo "== newt's answer"; jq -r 'select(.type=="result") | .result' "$OUT/newt.jsonl"
echo "== cost"; jq -r 'select(.type=="result") | "  \(.num_turns) turns, $\(.total_cost_usd)"' "$OUT/wren.jsonl" "$OUT/newt.jsonl"

touch "$OUT/stop"; wait "$HARNESS" || true; HARNESS=""
echo "== notes in memory (memory_save events: $(cat "$OUT/done" 2>/dev/null))"; jq -c '.[] | {kind,title,files,keys,author,uses}' "$OUT/memories.json"
