// The `owner/name` a GitHub remote points at, lowercased, or null.
export function githubIdentity(remote) {
  if (typeof remote !== 'string') return null;
  const match = /^(?:https:\/\/github\.com\/|git@github\.com:|ssh:\/\/git@github\.com\/)([\w.-]+\/[\w.-]+?)\/?$/i.exec(remote);
  const slug = match?.[1].replace(/\.git$/i, '').toLowerCase();
  return slug && slug.split('/').every(x => x && x !== '.' && x !== '..') ? slug : null;
}
