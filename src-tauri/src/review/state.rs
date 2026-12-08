//! Review states and the one function that moves a review between them.
//!
//! Every write to `pr_reviews.state` goes through [`apply`]. It reads the current state,
//! refuses a move that is not in [`allowed`], and writes the new state guarded by the old one,
//! so two racing callers can never both win. A scan test keeps raw state writes out.

use rusqlite::{params, OptionalExtension};

use crate::db::{now, Db};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Waiting for a running slot (at most two reviews run at once).
    Queued,
    Running,
    /// Blocked on the person: a required item, or the token budget.
    NeedsYou,
    /// Finished and kept in the app; not posted (observe mode or the person's own PR).
    Observed,
    /// Being posted to GitHub right now.
    Posting,
    Posted,
    Failed,
    /// A newer head or account took over.
    Superseded,
    /// The person stopped it.
    Stopped,
    /// The person is finished with it; its agents are gone.
    Done,
}

pub const ALL: [State; 10] = [
    State::Queued,
    State::Running,
    State::NeedsYou,
    State::Observed,
    State::Posting,
    State::Posted,
    State::Failed,
    State::Superseded,
    State::Stopped,
    State::Done,
];

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Running => "running",
            State::NeedsYou => "needs_you",
            State::Observed => "observed",
            State::Posting => "posting",
            State::Posted => "posted",
            State::Failed => "failed",
            State::Superseded => "superseded",
            State::Stopped => "stopped",
            State::Done => "done",
        }
    }
    pub fn parse(s: &str) -> Option<State> {
        ALL.into_iter().find(|x| x.as_str() == s)
    }
    /// Agents may still be working on it.
    pub fn is_live(self) -> bool {
        matches!(self, State::Queued | State::Running | State::NeedsYou)
    }
}

/// Every move a review can make. Anything else is refused.
pub fn allowed(from: State, to: State) -> bool {
    use State::*;
    match (from, to) {
        (Queued, Running | Failed | Superseded | Stopped | Done) => true,
        (Running, NeedsYou | Observed | Posting | Failed | Superseded | Stopped | Done) => true,
        (NeedsYou, Running | Failed | Superseded | Stopped | Done) => true,
        (Observed, Posting | Superseded | Done) => true,
        // Posting either lands, fails, or (a last guard refused it) goes back where it came from.
        (Posting, Posted | Failed | Running | Observed) => true,
        (Posted | Failed | Superseded | Stopped, Done) => true,
        _ => false,
    }
}

/// Other columns written with the move, in the same statement.
#[derive(Default)]
pub struct Change<'a> {
    pub verdict: Option<&'a str>,
    pub error: Option<&'a str>,
    pub lead: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub would_post: Option<&'a str>,
    pub posted_url: Option<&'a str>,
    pub mode: Option<&'a str>,
}

pub fn get(db: &Db, id: &str) -> Result<Option<State>, String> {
    let s: Option<String> = db.with(|c| c.query_row("SELECT state FROM pr_reviews WHERE id=?1", [id], |r| r.get(0)).optional())?;
    Ok(s.as_deref().and_then(State::parse))
}

/// Move review `id` to `to`. With `only_from`, the review must currently be in one of those
/// states. Returns the state it left. A finished state stamps `finished` once.
pub fn apply(db: &Db, id: &str, only_from: Option<&[State]>, to: State, ch: Change) -> Result<State, String> {
    let from = get(db, id)?.ok_or("Unknown review")?;
    if only_from.is_some_and(|f| !f.contains(&from)) {
        return Err(format!(
            "This review is no longer {} (it was published, superseded, or stopped meanwhile); nothing was changed.",
            only_from.unwrap_or_default().iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" or ")
        ));
    }
    if !allowed(from, to) {
        return Err(format!("A {} review cannot become {}", from.as_str(), to.as_str()));
    }
    let finishes = !to.is_live() && to != State::Posting;
    let n = db.exec(
        "UPDATE pr_reviews SET state=?1,
           verdict=COALESCE(?2,verdict), error=COALESCE(?3,error), lead=COALESCE(?4,lead),
           summary=COALESCE(?5,summary), would_post=COALESCE(?6,would_post),
           posted_url=COALESCE(?7,posted_url), mode=COALESCE(?8,mode),
           finished=CASE WHEN ?9 THEN COALESCE(finished,?10) ELSE finished END
         WHERE id=?11 AND state=?12",
        params![to.as_str(), ch.verdict, ch.error, ch.lead, ch.summary, ch.would_post, ch.posted_url, ch.mode, finishes, now(), id, from.as_str()],
    )?;
    if n != 1 {
        return Err(format!("This review changed while moving it to {}; nothing was changed.", to.as_str()));
    }
    Ok(from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review(db: &Db, state: State) {
        db.exec("DELETE FROM pr_reviews", []).unwrap();
        db.exec(
            "INSERT INTO pr_reviews(id,repo,origin,pr,base,head,state,started) VALUES('rv','r','o/r',1,'b','h',?1,1)",
            [state.as_str()],
        )
        .unwrap();
    }

    /// Every (from, to) pair: allowed moves land and stamp what they should, the rest are
    /// refused and leave the review as it was.
    #[test]
    fn every_move() {
        let db = Db::memory();
        let mut landed = 0;
        for from in ALL {
            for to in ALL {
                review(&db, from);
                let r = apply(&db, "rv", None, to, Change { verdict: Some("v"), ..Default::default() });
                let now = get(&db, "rv").unwrap().unwrap();
                if allowed(from, to) {
                    assert_eq!(r, Ok(from), "{from:?} -> {to:?}");
                    assert_eq!(now, to);
                    let row = &db.query("SELECT verdict,finished FROM pr_reviews WHERE id='rv'", []).unwrap()[0];
                    assert_eq!(row["verdict"], "v");
                    assert_eq!(row["finished"].is_null(), to.is_live() || to == State::Posting, "{from:?} -> {to:?} finished");
                    landed += 1;
                } else {
                    assert!(r.is_err(), "{from:?} -> {to:?} must be refused");
                    assert_eq!(now, from, "a refused move changes nothing");
                }
            }
        }
        assert_eq!(landed, 28, "the allowed table changed: update this count deliberately");
        assert!(!allowed(State::Done, State::Running), "done is final");
    }

    #[test]
    fn only_from_guards_a_race() {
        let db = Db::memory();
        review(&db, State::Observed);
        apply(&db, "rv", Some(&[State::Observed]), State::Posting, Change::default()).unwrap();
        let second = apply(&db, "rv", Some(&[State::Observed]), State::Posting, Change::default());
        assert!(second.unwrap_err().contains("no longer observed"), "a second publish is refused");
        assert!(apply(&db, "missing", None, State::Done, Change::default()).is_err());
    }

    /// No raw `pr_reviews` state writes outside this module.
    #[test]
    fn state_writes_live_only_here() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut bad = Vec::new();
        let mut stack = vec![root];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let name = p.file_name().unwrap().to_string_lossy().to_string();
                if !name.ends_with(".rs") || name == "state.rs" || name.ends_with("_tests.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&p).unwrap();
                let body = text.split("#[cfg(test)]").next().unwrap();
                for (i, line) in body.lines().enumerate() {
                    if line.contains("UPDATE pr_reviews") && line.contains("state=") {
                        bad.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "review state written outside review/state.rs: {bad:?}");
    }
}
