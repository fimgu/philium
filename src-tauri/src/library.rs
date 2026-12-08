//! Standing agent rules and the agents' view of skills.
//!
//! `skills.rs` scans SKILL.md files on disk and mirrors them into the `skills` table here, so agents
//! can call `skill_list` / `skill_get`.
//!
//! rpc (`library.*`): skills {}, rules_get {}, rules_set {rules}
use crate::ctx::Ctx;
use serde_json::{json, Value};
use std::sync::Arc;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS skills (
  name TEXT PRIMARY KEY, description TEXT NOT NULL, body TEXT NOT NULL,
  files TEXT NOT NULL DEFAULT '{}', source TEXT NOT NULL, updated_at INTEGER NOT NULL);
";

/// Standing rules every agent gets, tuned to Philium's tools. Editable via setting `agent_rules`.
pub const DEFAULT_RULES: &str = "\
## Filip's standing rules
- Keep replies short. Lead with the result. Separate what you verified from what you did not.
- Read lean: bounded file ranges, not whole files. Filter noisy build and test output to the failures.
- Delegate broad exploration to a helper (agent_spawn) and ask for a short summary with file:line references.
- Clean up everything you create before reporting done: containers (run with --rm; register others with resource_register), compose projects (`down -v --rmi local`), worktrees and branches you made, scratch files in $TMPDIR. Never leave uncommitted work silently: push it or say so. Never delete what you did not create. Your final reply states what was removed or kept and why.
- PR reviews and readiness checks: skill_get review-pr first and follow it. Test the real user workflow, not just unit tests. Never call a partial pass end-to-end verified.
- Before answering what a feature does, check the default branch and open PRs, not only the local checkout.
- Do not create markdown notes, handoff or README files unless asked.
- Use your skills: skill_list shows them, skill_get loads one.
";

pub fn init(ctx: &Arc<Ctx>) -> Result<(), String> {
    ctx.db.with(|c| c.execute_batch(SCHEMA))
}

/// Rules injected into every agent's instructions.
pub fn rules(ctx: &Ctx) -> String {
    ctx.db.kv_get("setting.agent_rules").unwrap_or_else(|| DEFAULT_RULES.to_string())
}

pub fn set_rules(ctx: &Ctx, body: &str) -> Result<(), String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("standing rules cannot be empty".into());
    }
    if trimmed.len() > 16_000 {
        return Err("standing rules must be under 16,000 characters".into());
    }
    ctx.db.kv_set("setting.agent_rules", trimmed)?;
    ctx.notify("library");
    Ok(())
}

pub fn skill_list(ctx: &Ctx) -> Result<Value, String> {
    Ok(json!(ctx.db.query("SELECT name,description,source FROM skills ORDER BY name", [])?))
}

pub fn skill_get(ctx: &Ctx, name: &str) -> Result<Value, String> {
    let mut r = ctx
        .db
        .query("SELECT name,description,body,files,source FROM skills WHERE name=?1", [name])?
        .into_iter()
        .next()
        .ok_or_else(|| format!("no skill named {name}; skill_list shows them"))?;
    r["files"] = serde_json::from_str(r["files"].as_str().unwrap_or("{}")).unwrap_or(json!({}));
    Ok(r)
}

pub async fn call(ctx: &Arc<Ctx>, method: &str, args: Value) -> Result<Value, String> {
    match method {
        "skills" => skill_list(ctx),
        "rules_get" => Ok(json!({ "rules": rules(ctx), "is_default": ctx.db.kv_get("setting.agent_rules").is_none() })),
        "rules_set" => {
            set_rules(ctx, &crate::ctx::arg_str(&args, "rules")?)?;
            Ok(json!({ "rules": rules(ctx) }))
        }
        _ => Err(format!("unknown library.{method}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_default_then_override() {
        let ctx = crate::ctx::Ctx::test();
        init(&ctx).unwrap();
        assert_eq!(rules(&ctx), DEFAULT_RULES);
        assert!(set_rules(&ctx, "  ").is_err());
        set_rules(&ctx, "be brief").unwrap();
        assert_eq!(rules(&ctx), "be brief");
        ctx.db.exec("INSERT INTO skills(name,description,body,source,updated_at) VALUES('a','d','b','philium',0)", []).unwrap();
        assert_eq!(skill_get(&ctx, "a").unwrap()["body"], "b");
        assert!(skill_get(&ctx, "zz").is_err());
    }
}
