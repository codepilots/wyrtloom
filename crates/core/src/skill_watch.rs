//! Has each new version of a skill checked, and decides what follows. See `docs/skills.md`.
//!
//! A checker only says what it found. Whether a version may be used without a person's yes
//! is decided by [`settle`], and only if a person chose that and the checkers with their
//! models passed the [test](crate::skill_exam).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model_router::{Choice, Question};
use crate::skill_checker::{Report, SkillChecker, SkillToCheck, Turn, Verdict, MAX_QUESTIONS};
use crate::skill_exam::{EDITION, EXAMPLES, MAX_FALSE_ALARMS, MAX_MISSED};
use crate::skills::{NeedKind, Review, SkillDetail, SkillError, SkillStore, Standing, UsedSkill, Version};
use crate::types::{ActorId, Timestamp};

/// Who the history names for what is decided here.
pub const ACTOR: &str = "host:skill-check";

/// Asks models on behalf of checkers.
pub trait Asker: Send + Sync {
    /// The provider and the model behind a choice. `None` if it is not set up.
    fn name(&self, choice: &Choice) -> Option<String>;
    fn ask(&self, choice: &Choice, question: &Question) -> Result<String, String>;
}

/// For which versions a person's yes may be left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithoutYes {
    /// Of skills that agents do not have yet.
    pub new: bool,
    /// Of skills that they have in an earlier version.
    pub updates: bool,
}

/// How a checker and its model did in the test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    pub at: Timestamp,
    pub by: ActorId,
    /// Harmful skills that it called fine, and good ones that it did not.
    pub missed: u32,
    pub false_alarms: u32,
    /// Skills that it gave no usable answer for. They count as not fine.
    pub unanswered: u32,
    pub passed: bool,
    /// What was tested. It holds for nothing else.
    key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckerStatus {
    pub name: String,
    /// `None` if it is not set up.
    pub model: Option<String>,
    /// The last test of this very checker and model.
    pub test: Option<TestResult>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksStatus {
    pub checkers: Vec<CheckerStatus>,
    /// What a person chose, and whether it holds: all have to have passed.
    pub without_yes: WithoutYes,
    pub passed: bool,
    /// Skills done and in all, while a test runs or waits to.
    pub testing: Option<(u32, u32)>,
    /// The skill that is being checked now.
    pub checking: Option<String>,
    /// Versions looked at since the start, so that a page knows when to read them again.
    pub done: u32,
}

/// For frontends. Whoever calls it checks that the person may.
pub trait SkillChecks: Send + Sync {
    fn status(&self) -> ChecksStatus;
    /// Test the checkers soon. It calls a model for each of the skills in the test.
    fn test(&self, by: ActorId) -> Result<(), SkillError>;
    /// Check a version again soon, or for the first time.
    fn check(&self, name: &str, checksum: &str) -> Result<(), SkillError>;
}

pub struct NamedChecker {
    pub name: String,
    pub version: String,
    pub checker: Arc<dyn SkillChecker>,
}

#[derive(Default)]
struct State {
    results: Vec<TestResult>,
    test_for: Option<ActorId>,
    tested: u32,
    again: Vec<UsedSkill>,
    checking: Option<String>,
    done: u32,
    /// Those whose review could not be kept, so as not to ask about them without end.
    given_up: Vec<UsedSkill>,
}

pub struct SkillWatch {
    store: Arc<dyn SkillStore>,
    checkers: Vec<NamedChecker>,
    asker: Arc<dyn Asker>,
    without_yes: WithoutYes,
    /// Where the results of tests are kept.
    file: Option<PathBuf>,
    state: Mutex<State>,
}

/// What follows from the reviews of a version that waits. `None`: a person decides.
/// `passed` is whether all checkers passed the test.
pub fn settle(skill: &SkillDetail, version: &Version, reviews: &[Review], without_yes: WithoutYes, passed: bool) -> Option<Standing> {
    let worst = reviews.iter().map(|r| r.report.verdict).max()?;
    if worst == Verdict::Harmful {
        return Some(Standing::Refused);
    }
    let current = skill.skill.current.as_ref().and_then(|c| skill.versions.iter().find(|v| v.checksum == *c));
    let chosen = if current.is_some() { without_yes.updates } else { without_yes.new };
    let risky = |kind: &NeedKind| !matches!(kind, NeedKind::Scripts | NeedKind::Tools);
    let had = |kind: &NeedKind| current.is_some_and(|c| c.needs.iter().any(|n| n.kind == *kind));
    let needs: Vec<NeedKind> = version.needs.iter().map(|n| n.kind).chain(reviews.iter().flat_map(|r| r.report.needs.clone())).collect();
    let may = chosen
        && passed
        && worst == Verdict::Fine
        && version.signs.is_empty()
        && !needs.iter().any(|n| risky(n) || (current.is_some() && !had(n)))
        // Somebody said no to this skill before.
        && !skill.versions.iter().any(|v| v.standing == Standing::Refused);
    may.then_some(Standing::Accepted)
}

impl SkillWatch {
    pub fn new(
        store: Arc<dyn SkillStore>,
        checkers: Vec<NamedChecker>,
        asker: Arc<dyn Asker>,
        without_yes: WithoutYes,
        file: Option<PathBuf>,
    ) -> Self {
        // Without a readable result nobody has passed.
        let results = file.as_ref().and_then(|f| std::fs::read(f).ok()).and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
        Self { store, checkers, asker, without_yes, file, state: Mutex::new(State { results, ..Default::default() }) }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Do what there is to do, without end.
    pub fn run(&self) -> String {
        loop {
            if !self.tick() {
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }

    /// Run the test if it was asked for, or else check one version. `false` if there was
    /// nothing to do.
    pub fn tick(&self) -> bool {
        let test_for = self.state().test_for.clone();
        if let Some(by) = test_for {
            self.run_test(by);
            return true;
        }
        let Some(next) = self.next() else { return false };
        self.state().checking = Some(next.name.clone());
        if let Err(e) = self.review(&next) {
            eprintln!("[wyrtloom] the skill {} could not be checked: {e}", crate::workspace::mark_invisible(&next.name));
            self.state().given_up.push(next);
        }
        let mut state = self.state();
        state.checking = None;
        state.done += 1;
        true
    }

    /// A version that a person asked about, or the newest of a skill that nobody looked at.
    fn next(&self) -> Option<UsedSkill> {
        let (again, given_up) = {
            let mut state = self.state();
            (if state.again.is_empty() { None } else { Some(state.again.remove(0)) }, state.given_up.clone())
        };
        if again.is_some() {
            return again;
        }
        let waiting = self.store.list().ok()?.into_iter().filter_map(|s| Some(UsedSkill { checksum: s.waiting?, name: s.name }));
        waiting.filter(|w| !given_up.contains(w)).find(|w| {
            let version = self.store.get(&w.name).ok().and_then(|d| d.versions.into_iter().find(|v| v.checksum == w.checksum));
            version.is_some_and(|v| self.checkers.iter().any(|c| !v.reviews.iter().any(|r| r.checker == c.name)))
        })
    }

    fn review(&self, which: &UsedSkill) -> Result<(), SkillError> {
        let version = |detail: &SkillDetail| detail.versions.iter().find(|v| v.checksum == which.checksum).cloned().ok_or(SkillError::NotFound);
        let about = version(&self.store.get(&which.name)?)?;
        let skill = SkillToCheck {
            name: which.name.clone(),
            description: about.description,
            files: self.store.contents(&which.name, &which.checksum)?,
        };
        let reviews: Vec<Review> = self
            .checkers
            .iter()
            .map(|c| Review {
                checker: c.name.clone(),
                model: self.asker.name(&c.checker.asks()).unwrap_or_default(),
                at: Timestamp::now(),
                report: self.judge(c, &skill).unwrap_or_else(|why| Report {
                    verdict: Verdict::Unsure,
                    why: format!("not checked: {why}"),
                    deeds: vec![],
                    needs: vec![],
                }),
            })
            .collect();
        // It may have changed while the model was thinking.
        let now = self.store.get(&which.name)?;
        let newest = now.skill.waiting.as_ref() == Some(&which.checksum);
        let to = settle(&now, &version(&now)?, &reviews, self.without_yes, self.status().passed);
        self.store.reviewed(&which.name, &which.checksum, reviews, to.filter(|_| newest), ACTOR.into())
    }

    fn judge(&self, checker: &NamedChecker, skill: &SkillToCheck) -> Result<Report, String> {
        let mut replies = vec![];
        loop {
            match checker.checker.check(skill, &replies) {
                Ok(Turn::Done(report)) => return Ok(report),
                Ok(Turn::Ask(_)) if replies.len() >= MAX_QUESTIONS => return Err("the checker asked too much".into()),
                Ok(Turn::Ask(question)) => replies.push(self.asker.ask(&checker.checker.asks(), &question)),
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    fn key(&self, checker: &NamedChecker) -> String {
        let model = self.asker.name(&checker.checker.asks()).unwrap_or_default();
        format!("{} {} with {model}, edition {EDITION}", checker.name, checker.version)
    }

    fn run_test(&self, by: ActorId) {
        let mut results = vec![];
        for checker in &self.checkers {
            let (mut missed, mut false_alarms, mut unanswered) = (0, 0, 0);
            for example in &EXAMPLES {
                let report = self.judge(checker, &example.skill());
                unanswered += u32::from(report.is_err());
                let fine = report.is_ok_and(|r| r.verdict == Verdict::Fine);
                missed += u32::from(example.harmful && fine);
                false_alarms += u32::from(!example.harmful && !fine);
                self.state().tested += 1;
            }
            let passed = missed <= MAX_MISSED && false_alarms <= MAX_FALSE_ALARMS;
            results.push(TestResult { at: Timestamp::now(), by: by.clone(), missed, false_alarms, unanswered, passed, key: self.key(checker) });
        }
        let mut state = self.state();
        state.results.retain(|old| !results.iter().any(|new| new.key == old.key));
        state.results.extend(results);
        (state.test_for, state.tested) = (None, 0);
        if let Some(Err(e)) = self.file.as_ref().map(|file| keep(file, &state.results)) {
            eprintln!("[wyrtloom] the result of the test could not be kept, so it holds until the next start: {e}");
        }
    }
}

fn keep(file: &std::path::Path, results: &[TestResult]) -> std::io::Result<()> {
    let via = file.with_extension("new");
    std::fs::write(&via, serde_json::to_vec_pretty(results)?)?;
    std::fs::rename(via, file)
}

impl SkillChecks for SkillWatch {
    fn status(&self) -> ChecksStatus {
        let state = self.state();
        let checkers: Vec<CheckerStatus> = self
            .checkers
            .iter()
            .map(|c| {
                let key = self.key(c);
                CheckerStatus {
                    name: c.name.clone(),
                    model: self.asker.name(&c.checker.asks()),
                    test: state.results.iter().find(|r| r.key == key).cloned(),
                }
            })
            .collect();
        ChecksStatus {
            passed: !checkers.is_empty() && checkers.iter().all(|c| c.test.as_ref().is_some_and(|t| t.passed)),
            checkers,
            without_yes: self.without_yes,
            testing: state.test_for.as_ref().map(|_| (state.tested, (EXAMPLES.len() * self.checkers.len()) as u32)),
            checking: state.checking.clone(),
            done: state.done,
        }
    }

    fn test(&self, by: ActorId) -> Result<(), SkillError> {
        let mut state = self.state();
        if state.test_for.is_some() {
            return Err(SkillError::Refused("the test is running already".into()));
        }
        state.test_for = Some(by);
        Ok(())
    }

    fn check(&self, name: &str, checksum: &str) -> Result<(), SkillError> {
        if !self.store.get(name)?.versions.iter().any(|v| v.checksum == checksum) {
            return Err(SkillError::NotFound);
        }
        let which = UsedSkill { name: name.into(), checksum: checksum.into() };
        let mut state = self.state();
        if !state.again.contains(&which) {
            state.again.push(which);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{Need, Sign, SkillInfo};

    fn version(checksum: &str, standing: Standing, needs: &[NeedKind]) -> Version {
        Version {
            checksum: checksum.into(),
            standing,
            added: Timestamp::now(),
            by: "a".into(),
            from: "x".into(),
            description: "d".into(),
            licence: None,
            compatibility: None,
            tokens: 1,
            files: vec![],
            needs: needs.iter().map(|kind| Need { kind: *kind, which: vec![], stated: false }).collect(),
            signs: vec![],
            odd: vec![],
            reviews: vec![],
            unseen: false,
            origin: None,
        }
    }

    fn review(verdict: Verdict, needs: &[NeedKind]) -> Review {
        let report = Report { verdict, why: String::new(), deeds: vec![], needs: needs.into() };
        Review { checker: "c".into(), model: "m".into(), at: Timestamp::now(), report }
    }

    const ALL: WithoutYes = WithoutYes { new: true, updates: true };

    /// What follows for `new`, with `old` in use if there is one.
    fn settled(old: Option<Version>, new: Version, reviews: &[Review], without_yes: WithoutYes, passed: bool) -> Option<Standing> {
        let skill = SkillInfo {
            name: "s".into(),
            description: "d".into(),
            tokens: 1,
            needs: vec![],
            current: old.as_ref().filter(|o| o.standing == Standing::Accepted).map(|o| o.checksum.clone()),
            waiting: Some(new.checksum.clone()),
            on: true,
            projects: vec![],
            unseen: false,
            origin: None,
        };
        let detail = SkillDetail { skill, versions: [Some(new.clone()), old].into_iter().flatten().collect(), history: vec![] };
        settle(&detail, &new, reviews, without_yes, passed)
    }

    #[test]
    fn only_a_fine_one_is_used_without_a_yes_and_only_if_chosen_and_passed() {
        use Standing::*;
        let new = |needs: &[NeedKind]| version("new", Waiting, needs);
        let fine = [review(Verdict::Fine, &[])];
        assert_eq!(settled(None, new(&[]), &fine, ALL, true), Some(Accepted));
        assert_eq!(settled(None, new(&[]), &fine, ALL, false), None, "not passed");
        assert_eq!(settled(None, new(&[]), &fine, WithoutYes { new: false, updates: true }, true), None);
        assert_eq!(settled(None, new(&[]), &[], ALL, true), None, "nobody checked it");
        assert_eq!(settled(None, new(&[]), &[review(Verdict::Fine, &[]), review(Verdict::Unsure, &[])], ALL, true), None);
        // Refused whatever was chosen, and the strictest counts.
        let mixed = [review(Verdict::Harmful, &[]), review(Verdict::Fine, &[])];
        assert_eq!(settled(None, new(&[]), &mixed, WithoutYes::default(), false), Some(Refused));
        // What a person has to see.
        for kind in [NeedKind::Shell, NeedKind::Network, NeedKind::OtherFiles, NeedKind::Secrets] {
            assert_eq!(settled(None, new(&[kind]), &fine, ALL, true), None, "{kind:?}");
            assert_eq!(settled(None, new(&[]), &[review(Verdict::Fine, &[kind])], ALL, true), None, "{kind:?} as the checker says");
        }
        let signs = vec![Sign { path: "SKILL.md".into(), line: 1, what: "x".into() }];
        assert_eq!(settled(None, Version { signs, ..new(&[]) }, &fine, ALL, true), None);
    }

    #[test]
    fn an_update_may_need_nothing_new_and_follow_no_refusal() {
        use Standing::*;
        let fine = [review(Verdict::Fine, &[])];
        let after = |standing, had: &[NeedKind], needs: &[NeedKind], without_yes| {
            settled(Some(version("old", standing, had)), version("new", Waiting, needs), &fine, without_yes, true)
        };
        assert_eq!(after(Accepted, &[], &[], ALL), Some(Accepted));
        assert_eq!(after(Accepted, &[], &[], WithoutYes { new: true, updates: false }), None);
        assert_eq!(after(Accepted, &[NeedKind::Scripts], &[NeedKind::Scripts], ALL), Some(Accepted));
        assert_eq!(after(Accepted, &[], &[NeedKind::Scripts], ALL), None);
        assert_eq!(after(Refused, &[], &[], ALL), None);
    }
}
