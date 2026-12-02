import { createResource as solidResource } from "solid-js";

/**
 * Solid's createResource, except that a refresh keeps showing what was loaded instead of
 * falling back to "Loading". Screens then update in place. The first load still suspends,
 * and so does a change of source (another agent, repo or file): old data would belong to
 * something else.
 */
export function createResource(...args) {
  const keyed = typeof args[1] === "function";
  const source = keyed ? args[0] : true;
  const fetcher = keyed ? args[1] : args[0];
  const current = () => (typeof source === "function" ? source() : source);
  let wanted;
  let loaded;
  let hasLoaded = false;
  const wrapped = (key, info) => {
    wanted = key;
    const done = (v) => {
      if (wanted === key) {
        loaded = key;
        hasLoaded = true;
      }
      return v;
    };
    const r = fetcher(key, info);
    return r && typeof r.then === "function" ? r.then(done) : done(r);
  };
  const [res, actions] = keyed ? solidResource(source, wrapped, args[2]) : solidResource(wrapped, args[1]);
  const read = () => {
    const s = res.state;
    if (s === "ready") return res();
    if (s === "refreshing" && hasLoaded && current() === loaded) return res.latest;
    return res();
  };
  Object.defineProperties(read, {
    state: { get: () => res.state },
    error: { get: () => res.error },
    loading: { get: () => res.loading },
    latest: { get: () => res.latest },
  });
  return [read, actions];
}
