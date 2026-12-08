/** "3 days ago" for a ms timestamp. */
export function relTime(ms, now = Date.now()) {
  const s = Math.max(0, Math.round((now - ms) / 1000));
  const steps = [[60, 'second'], [60, 'minute'], [24, 'hour'], [30, 'day'], [12, 'month']];
  let n = s;
  for (const [size, unit] of steps) {
    if (n < size) return n <= 1 && unit === 'second' ? 'just now' : `${n} ${unit}${n === 1 ? '' : 's'} ago`;
    n = Math.floor(n / size);
  }
  return `${n} year${n === 1 ? '' : 's'} ago`;
}

/** Who wrote a note: the person, or the agent that saved it. */
export function memoryAuthor(m) {
  return m.source === 'you' ? 'you' : (m.author || 'an agent');
}
