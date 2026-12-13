//! Contract for plugins that pick skills for a card: `wyrtloom.skill_picker`.
//! See `docs/skills.md`.
//!
//! **A picker calls no model.** Like a [router](crate::model_router) it returns a question
//! if it needs one's judgement, and the host asks it.

use crate::model_router::{Choice, Question};
use crate::skills::SkillHit;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Most skills that the host searches out for a picker to choose from.
pub const MAX_OFFERED: usize = 8;

/// Most skills that may be picked for a card.
pub const MAX_PICKED: usize = 2;

/// Most questions that a picker may ask about one card.
pub const MAX_QUESTIONS: usize = 2;

/// A card that nobody chose skills for. The texts are a person's or another agent's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardToEquip {
    pub title: String,
    pub prompt: String,
    /// The files it may change.
    pub files: Vec<String>,
}

/// The names of the skills that fit, the best first, and why in plain words. Often none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillPick {
    pub skills: Vec<String>,
    pub why: String,
}

#[derive(Debug, Clone)]
pub enum Turn {
    Ask(Question),
    Pick(SkillPick),
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct PickError(pub String);

pub trait SkillPicker: Send + Sync {
    /// Which of the host's models answers its questions. `None` is the one that runs the
    /// card, which reads the card anyway.
    fn asks(&self) -> Choice;

    /// Pick from `hits`, or ask. They are skills in use that share words with the card, the
    /// best first, and never empty. `replies` are those to all questions so far, or why there
    /// was none. If it fails, the card runs without a pick. It must keep nothing between calls.
    fn pick(&self, card: &CardToEquip, hits: &[SkillHit], replies: &[Result<String, String>]) -> Result<Turn, PickError>;
}
