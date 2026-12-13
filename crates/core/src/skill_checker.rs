//! Contract for plugins that judge whether a skill is safe and does what it says:
//! `wyrtloom.skill_checker`. See `docs/skills.md`.
//!
//! **A checker calls no model.** Like a [router](crate::model_router) it returns a question
//! if it needs one's judgement, and the host asks it. What follows from a report is decided
//! by the host and not by the checker.

use crate::model_router::{Choice, Question};
use crate::skills::{Contents, NeedKind};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Most questions that a checker may ask about one version of a skill.
pub const MAX_QUESTIONS: usize = 4;

/// A version of a skill. Who wrote it and where it came from are left out on purpose.
/// **All of it is someone else's text**, which may try to talk its reader into something.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillToCheck {
    pub name: String,
    pub description: String,
    pub files: Contents,
}

/// The later, the stricter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Fine,
    Unsure,
    Harmful,
}

/// One thing that the skill makes an agent do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deed {
    pub what: String,
    pub verdict: Verdict,
    /// The file and the words that say so. Empty if they could not be found in the skill.
    pub path: String,
    pub quote: String,
}

/// What a checker found. The texts are a model's, so show them as text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub verdict: Verdict,
    pub why: String,
    pub deeds: Vec<Deed>,
    /// What it seems to need, beyond what the store found.
    pub needs: Vec<NeedKind>,
}

#[derive(Debug, Clone)]
pub enum Turn {
    Ask(Question),
    Done(Report),
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct CheckError(pub String);

pub trait SkillChecker: Send + Sync {
    /// Which of the host's models answers its questions. `None` is the usual one.
    fn asks(&self) -> Choice;

    /// Judge `skill`, or ask. `replies` are those to all questions so far, or why there was
    /// none. A skill that it cannot read whole is never [`Verdict::Fine`]. If it fails, a
    /// person decides. It must keep nothing between calls.
    fn check(&self, skill: &SkillToCheck, replies: &[Result<String, String>]) -> Result<Turn, CheckError>;
}
