//! How cards went, and with which skills: facts that a board notes when a run ends. They
//! hold no text of the card. See `docs/skills.md`.
//!
//! Runs without a skill are noted as well. Otherwise every skill would look useful.

use crate::check::Verdict;
use crate::skills::UsedSkill;
use crate::types::{TaskId, Timestamp};
use serde::{Deserialize, Serialize};

/// What was counted over all of a run, however often it went on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    /// LLM calls of the card's agent.
    #[serde(default)]
    pub calls: u32,
    /// How often its finished work was sent back by checks or plugins.
    #[serde(default)]
    pub sent_back: u32,
    /// How often a person told it something.
    #[serde(default)]
    pub guided: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// A person merged its changes.
    Merged,
    /// The same, though a check or a plugin advised against it.
    MergedDespite,
    /// Done without changes to merge, so nobody has judged it.
    Finished,
    Skipped,
    /// A person threw its changes away.
    Rejected,
    /// A person had the card start over.
    Anew,
    /// The same, but there was no answer of the agent to judge, for example for want of credit.
    Broken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Judgement {
    Good,
    /// It took a person's help.
    Mixed,
    Bad,
    /// It says nothing about the work.
    Unknown,
}

/// One run of a card, from its start to its end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub card: TaskId,
    pub project: Option<String>,
    pub ending: Ending,
    pub at: Timestamp,
    /// Skills it was given at the start.
    pub given: Vec<UsedSkill>,
    /// Whether a plugin picked those, and not a person.
    #[serde(default)]
    pub picked: bool,
    /// Skills its agent opened by itself.
    pub opened: Vec<UsedSkill>,
    /// Skills its agent was shown, whether it opened them or not.
    pub offered: Vec<UsedSkill>,
    pub tally: Tally,
    /// What the check said of the changes a person decided on.
    pub check: Option<Verdict>,
}

impl RunRecord {
    pub fn judgement(&self) -> Judgement {
        match self.ending {
            Ending::Merged if self.tally.guided == 0 => Judgement::Good,
            Ending::Merged => Judgement::Mixed,
            Ending::MergedDespite | Ending::Skipped | Ending::Rejected | Ending::Anew => Judgement::Bad,
            Ending::Finished | Ending::Broken => Judgement::Unknown,
        }
    }

    /// The version of the skill `name` that its agent had.
    pub fn version_of(&self, name: &str) -> Option<&str> {
        self.given.iter().chain(&self.opened).find(|s| s.name == name).map(|s| s.checksum.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub good: u32,
    pub mixed: u32,
    pub bad: u32,
    pub unknown: u32,
}

impl Counts {
    fn add(&mut self, judgement: Judgement) {
        *match judgement {
            Judgement::Good => &mut self.good,
            Judgement::Mixed => &mut self.mixed,
            Judgement::Bad => &mut self.bad,
            Judgement::Unknown => &mut self.unknown,
        } += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionRecord {
    pub checksum: String,
    pub runs: Counts,
}

/// How runs went with each version of a skill, and without any.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SkillRecord {
    /// By checksum, the one used last first.
    pub versions: Vec<VersionRecord>,
    /// Runs that it was offered for, to the agent or a picker, and not used in.
    pub passed_over: u32,
    /// Runs without any skill, to compare with.
    pub without: Counts,
}

/// Sum up `runs`, which are newest first, for the skill `name`.
pub fn of_skill(runs: &[RunRecord], name: &str) -> SkillRecord {
    let mut out = SkillRecord::default();
    for run in runs {
        if let Some(checksum) = run.version_of(name) {
            let at = out.versions.iter().position(|v| v.checksum == checksum).unwrap_or_else(|| {
                out.versions.push(VersionRecord { checksum: checksum.into(), runs: Counts::default() });
                out.versions.len() - 1
            });
            out.versions[at].runs.add(run.judgement());
            continue;
        }
        if run.offered.iter().any(|s| s.name == name) {
            out.passed_over += 1;
        }
        if run.given.is_empty() && run.opened.is_empty() {
            out.without.add(run.judgement());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(name: &str, checksum: &str) -> UsedSkill {
        UsedSkill { name: name.into(), checksum: checksum.into() }
    }

    fn run(ending: Ending, guided: u32, opened: &[UsedSkill]) -> RunRecord {
        RunRecord {
            card: uuid::Uuid::new_v4(),
            project: None,
            ending,
            at: Timestamp::now(),
            given: vec![],
            picked: false,
            opened: opened.to_vec(),
            offered: vec![used("a", "2")],
            tally: Tally { guided, ..Default::default() },
            check: None,
        }
    }

    #[test]
    fn versions_are_counted_apart_and_runs_without_any_skill_too() {
        let runs = [
            run(Ending::Merged, 0, &[used("a", "2")]),
            run(Ending::Merged, 1, &[used("a", "2")]),
            run(Ending::Anew, 0, &[used("a", "1")]),
            run(Ending::Merged, 0, &[used("b", "9")]),
            run(Ending::Skipped, 0, &[]),
            run(Ending::Broken, 0, &[]),
        ];
        let of = of_skill(&runs, "a");
        let counts = |good, mixed, bad, unknown| Counts { good, mixed, bad, unknown };
        let version = |checksum: &str, runs| VersionRecord { checksum: checksum.into(), runs };
        assert_eq!(of.versions, [version("2", counts(1, 1, 0, 0)), version("1", counts(0, 0, 1, 0))]);
        assert_eq!((of.passed_over, of.without), (3, counts(0, 0, 1, 1)));
    }
}
