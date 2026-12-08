//! Retrieval eval for repo memory over the fixed corpus in `scripts/memory-eval/corpus.json`.
//!
//! Metrics (answerable = keyword, paraphrase, file, update queries):
//! - recall@5: an expected note is in the top 5. MRR: 1 / rank of the first expected note.
//! - abstention: unanswerable and other-repo queries return nothing.
//! - update: the current note is found and the replaced one never is.
//! The fused mode is compared with lexical-only, files-only and no-gate ablations. Run with
//! `PHILIUM_MEMORY_EVAL_OUT=<file>` to write the scorecard as Markdown.

use super::*;
use std::collections::HashMap;

#[derive(Default, Clone)]
struct Score {
    answerable: usize,
    hit5: usize,
    rr: f64,
    by_type: HashMap<String, (usize, usize)>,
    abstain_total: usize,
    abstained: usize,
    update_total: usize,
    update_ok: usize,
    returned: usize,
    queries: usize,
    misses: Vec<String>,
}

fn load(with_keys: bool) -> (Db, Value, HashMap<String, String>) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/memory-eval/corpus.json");
    let corpus: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let db = Db::memory();
    for r in ["main", "other"] {
        db.exec("INSERT INTO repos(id,name,path,added_at) VALUES(?1,?1,'/nonexistent/'||?1,0)", [r]).unwrap();
    }
    let mut ids = HashMap::new();
    let put = |set: &str, repo: &str, ids: &mut HashMap<String, String>| {
        for n in corpus[set].as_array().unwrap() {
            let by = if n["by"] == "you" { Source::You } else { Source::Agent("eval".into()) };
            let note = Note {
                kind: n["kind"].as_str().unwrap().into(),
                title: n["title"].as_str().unwrap().into(),
                body: n["body"].as_str().unwrap_or("").into(),
                files: files_of(n),
                keys: if with_keys { n["keys"].as_str().unwrap_or("").into() } else { String::new() },
                topic: n["topic"].as_str().map(str::to_string),
                replaces: None,
            };
            let r = save(&db, repo, note, &by).unwrap_or_else(|e| panic!("{}: {e}", n["key"]));
            ids.insert(r["id"].as_str().unwrap().to_string(), n["key"].as_str().unwrap().to_string());
        }
    };
    put("notes", "main", &mut ids);
    put("updates", "main", &mut ids);
    put("other_repo", "other", &mut ids);
    (db, corpus, ids)
}

fn run(db: &Db, corpus: &Value, ids: &HashMap<String, String>, mode: Mode, set: &str) -> Score {
    let mut s = Score::default();
    for q in corpus[set].as_array().unwrap() {
        let ty = q["type"].as_str().unwrap().to_string();
        let files = files_of(q);
        let hits = search_with(db, "main", q["q"].as_str().unwrap(), &files, 5, mode).unwrap();
        let keys: Vec<&str> = hits.iter().map(|h| ids[&h.id].as_str()).collect();
        let expect: Vec<&str> = q["expect"].as_array().unwrap().iter().map(|e| e.as_str().unwrap()).collect();
        s.queries += 1;
        s.returned += keys.len();
        if expect.is_empty() {
            s.abstain_total += 1;
            if keys.is_empty() {
                s.abstained += 1;
            } else {
                s.misses.push(format!("{ty} \"{}\" returned {:?}", q["q"].as_str().unwrap(), keys));
            }
            continue;
        }
        s.answerable += 1;
        let rank = keys.iter().position(|k| expect.contains(k));
        let e = s.by_type.entry(ty.clone()).or_default();
        e.0 += 1;
        if let Some(r) = rank {
            s.hit5 += 1;
            s.rr += 1.0 / (r as f64 + 1.0);
            e.1 += 1;
        } else {
            s.misses.push(format!("{ty} \"{}\" wanted {:?}, got {:?}", q["q"].as_str().unwrap(), expect, keys));
        }
        if ty == "update" {
            s.update_total += 1;
            let forbid: Vec<&str> = q["forbid"].as_array().unwrap().iter().map(|e| e.as_str().unwrap()).collect();
            if rank == Some(0) && !keys.iter().any(|k| forbid.contains(k)) {
                s.update_ok += 1;
            }
        }
    }
    s
}

fn pct(a: usize, b: usize) -> f64 {
    if b == 0 { 0.0 } else { 100.0 * a as f64 / b as f64 }
}

#[test]
fn memory_eval_scorecard() {
    let (db, corpus, ids) = load(true);
    let (bare, _, bare_ids) = load(false);
    let modes = [("fused (shipped)", Mode::Fused), ("lexical only", Mode::LexicalOnly), ("files only", Mode::FilesOnly), ("fused, no abstention gate", Mode::NoGate)];
    let mut scores: Vec<(&str, Score)> = modes.iter().map(|(n, m)| (*n, run(&db, &corpus, &ids, *m, "queries"))).collect();
    scores.push(("fused, no write-time keys", run(&bare, &corpus, &bare_ids, Mode::Fused, "queries")));
    let held = run(&db, &corpus, &ids, Mode::Fused, "held_out");
    let held_bare = run(&bare, &corpus, &bare_ids, Mode::Fused, "held_out");

    // Token cost: the agent index vs pasting every current note.
    let index_text = index(&db, "main", None, "fix the review watcher error display", INDEX_BUDGET).unwrap().unwrap();
    let full: usize = db
        .query("SELECT title, body, files FROM memories WHERE repo_id='main' AND status='active'", [])
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap().len() + r["body"].as_str().unwrap().len() + r["files"].as_str().unwrap().len() + 8)
        .sum();

    let mut md = String::from("# Repo memory eval\n\nGenerated by `memory_eval_scorecard` (src-tauri/src/memory_eval_tests.rs) over `corpus.json`.\n\n");
    md.push_str(&format!(
        "Corpus: {} notes in the repo ({} replaced), {} in another repo, {} queries, {} held-out queries written after the notes' keys were fixed.\n\n",
        corpus["notes"].as_array().unwrap().len(),
        corpus["updates"].as_array().unwrap().len(),
        corpus["other_repo"].as_array().unwrap().len(),
        corpus["queries"].as_array().unwrap().len(),
        corpus["held_out"].as_array().unwrap().len()
    ));
    md.push_str("| mode | recall@5 | MRR | keyword | paraphrase | file | update correct | abstention | avg results |\n|---|---|---|---|---|---|---|---|---|\n");
    for (n, s) in &scores {
        let t = |k: &str| s.by_type.get(k).map(|(a, b)| format!("{:.0}%", pct(*b, *a))).unwrap_or_default();
        md.push_str(&format!(
            "| {n} | {:.1}% | {:.3} | {} | {} | {} | {}/{} | {:.0}% | {:.1} |\n",
            pct(s.hit5, s.answerable),
            s.rr / s.answerable as f64,
            t("keyword"),
            t("paraphrase"),
            t("file"),
            s.update_ok,
            s.update_total,
            pct(s.abstained, s.abstain_total),
            s.returned as f64 / s.queries as f64
        ));
    }
    for (n, h) in [("fused (shipped)", &held), ("fused, no write-time keys", &held_bare)] {
        md.push_str(&format!(
            "\nHeld-out, {n}: recall@5 {:.1}%, MRR {:.3}, abstention {}/{}.",
            pct(h.hit5, h.answerable),
            h.rr / h.answerable as f64,
            h.abstained,
            h.abstain_total
        ));
    }
    md.push_str("\n");
    md.push_str(&format!(
        "\nAgent start-up index: {} tokens (budget {}), vs {} tokens to paste every current note.\n",
        index_text.len() / 4,
        INDEX_BUDGET,
        full / 4
    ));
    md.push_str("\nMisses of the shipped mode:\n");
    for m in scores[0].1.misses.iter().chain(held.misses.iter()) {
        md.push_str(&format!("- {m}\n"));
    }
    if scores[0].1.misses.is_empty() && held.misses.is_empty() {
        md.push_str("- none\n");
    }
    println!("{md}");
    if let Ok(out) = std::env::var("PHILIUM_MEMORY_EVAL_OUT") {
        std::fs::write(out, &md).unwrap();
    }

    let f = &scores[0].1;
    assert!(pct(f.hit5, f.answerable) >= 90.0, "recall@5 regressed:\n{md}");
    assert!(pct(f.abstained, f.abstain_total) >= 90.0, "abstention regressed:\n{md}");
    assert_eq!(f.update_ok, f.update_total, "a replaced note surfaced:\n{md}");
    assert!(f.rr / f.answerable as f64 >= 0.75, "MRR regressed:\n{md}");
    // Each signal must earn its place: fused beats either alone on recall.
    assert!(f.hit5 > scores[1].1.hit5 && f.hit5 > scores[2].1.hit5, "fusion no better than one signal:\n{md}");
    // Write-time keys must help, and hold up on queries they were not written for.
    assert!(f.hit5 > scores[4].1.hit5, "keys do not help:\n{md}");
    assert!(pct(held.hit5, held.answerable) >= 80.0 && held.abstained == held.abstain_total, "held-out regressed:\n{md}");
    // The gate must buy abstention without costing recall.
    assert!(f.abstained > scores[3].1.abstained && f.hit5 + 2 >= scores[3].1.hit5, "gate not worth it:\n{md}");
}
