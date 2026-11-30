// Plan mode state from `agents.plan_get`: `{locked, revision}`. While locked, every message is a
// read-only plan turn and bumps the revision; approval must name the revision the person read.

export function planLabel(st) {
  if (!st?.locked) return null;
  const rev = Number(st.revision) || 0;
  return rev ? `Plan pending · rev ${rev}` : "Planning";
}

// Approving before any plan turn simply leaves plan mode.
export function approveLabel(st) {
  return Number(st?.revision) ? `Approve rev ${st.revision}` : "Exit plan";
}
