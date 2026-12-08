//! Who changed what in a shared checkout (issue #5, item 33). HAL reports each file an agent
//! writes (`file.changed`); Philium records the agent's name against the checkout and file, so
//! the tree's combined diff can be shown per agent. Edits made from a shell (a person's or an
//! agent's `sed`) carry no author and are shown unattributed.

use crate::Ctx;
use serde_json::{json, Value};

fn key(owner: &str, file: &str) -> String {
    format!("edit.author.{owner}.{file}")
}

/// Record that `name` changed `file` in `owner`'s checkout. Several agents may touch one file:
/// each is listed once, in the order they first changed it.
pub fn record(ctx: &Ctx, owner: &str, resource: &str, name: &str) {
    let Some(file) = crate::locks::file_key(resource) else { return };
    let k = key(owner, &file);
    let mut names: Vec<String> = ctx.db.kv_get(&k).map(|v| v.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()).unwrap_or_default();
    if !names.iter().any(|n| n == name) {
        names.push(name.to_string());
        ctx.or_log(ctx.db.kv_set(&k, &names.join(",")));
    }
}

/// Forget a checkout's authors once it is gone.
pub fn forget(ctx: &Ctx, owner: &str) {
    ctx.or_log(ctx.db.exec("DELETE FROM kv WHERE k LIKE ?1 ESCAPE '\\'", [format!("{}%", key(owner, "").replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))]));
}

/// Split a unified patch into its files: `(path, chunk)` in patch order.
pub fn split_patch(patch: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in patch.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let path = rest.trim_end().rsplit_once(" b/").map(|(_, b)| b.to_string()).unwrap_or_else(|| rest.trim_end().to_string());
            out.push((path, String::new()));
        }
        match out.last_mut() {
            Some((_, chunk)) => chunk.push_str(line),
            None => out.push((String::new(), line.to_string())),
        }
    }
    out
}

/// Group a checkout's patch by author: one group per agent (or set of agents) with its files
/// and their patch, in the order they first appear. Unrecorded files form the `None` group.
pub fn group(ctx: &Ctx, owner: &str, patch: &str) -> Vec<Value> {
    let mut groups: Vec<(Option<String>, Vec<String>, String)> = Vec::new();
    for (file, chunk) in split_patch(patch) {
        let by = crate::locks::file_key(&file).and_then(|f| ctx.db.kv_get(&key(owner, &f))).filter(|v| !v.is_empty());
        match groups.iter_mut().find(|g| g.0 == by) {
            Some(g) => {
                g.1.push(file);
                g.2.push_str(&chunk);
            }
            None => groups.push((by, vec![file], chunk)),
        }
    }
    groups.into_iter().map(|(by, files, patch)| {
        let agents: Vec<&str> = by.as_deref().map(|b| b.split(',').collect()).unwrap_or_default();
        json!({ "agents": agents, "files": files, "patch": patch })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_diff_is_labelled_per_agent() {
        let ctx = crate::Ctx::test();
        record(&ctx, "root", "a.txt", "alpha");
        record(&ctx, "root", "./b.txt", "beta");
        record(&ctx, "root", "b.txt", "alpha");
        record(&ctx, "root", "b.txt", "beta");
        record(&ctx, "other", "c.txt", "gamma");
        let patch = "diff --git a/a.txt b/a.txt\n+a\ndiff --git a/b.txt b/b.txt\n+b\ndiff --git a/c.txt b/c.txt\n+c\ndiff --git a/d.txt b/d.txt\n+d\n";
        let g = group(&ctx, "root", patch);
        assert_eq!(g.len(), 3, "{g:?}");
        assert_eq!(g[0]["agents"], json!(["alpha"]));
        assert_eq!(g[0]["files"], json!(["a.txt"]));
        assert_eq!(g[1]["agents"], json!(["beta", "alpha"]));
        assert_eq!(g[1]["patch"], "diff --git a/b.txt b/b.txt\n+b\n");
        // Another tree's author and a shell edit are not credited to anyone here.
        assert_eq!(g[2]["agents"], json!([]));
        assert_eq!(g[2]["files"], json!(["c.txt", "d.txt"]));
        forget(&ctx, "root");
        assert_eq!(group(&ctx, "root", patch).len(), 1);
        assert!(ctx.db.kv_get("edit.author.other.c.txt").is_some());
    }
}
