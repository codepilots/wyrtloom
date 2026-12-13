//! Contract for plugins that pick a model for a card: `wyrtloom.model_router`.
//! See `docs/routing.md`.
//!
//! **A router calls no model.** If it needs one's judgement it returns a question, and the
//! host asks it and calls the router again with the reply.

use crate::provider::Message;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// What cards name as their provider to have one picked.
pub const AUTO: &str = "auto";

/// Most questions that a router may ask about one card.
pub const MAX_QUESTIONS: usize = 3;

/// One of the host's providers. `None` is the usual one.
pub type Choice = Option<String>;

/// A card that needs a model. The texts are a person's or another agent's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardToRoute {
    pub title: String,
    pub prompt: String,
    /// The files it may change.
    pub files: Vec<String>,
    /// Whether its work is tested before it can be merged.
    pub checked: bool,
}

/// What to ask the model that [`ModelRouter::asks`] names.
#[derive(Debug, Clone)]
pub struct Question {
    pub messages: Vec<Message>,
    /// The shape of the reply, as the text of a JSON Schema.
    pub schema: String,
    pub max_output_tokens: u32,
}

/// The model that was picked, and why in plain words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    pub choice: Choice,
    pub why: String,
}

#[derive(Debug, Clone)]
pub enum Turn {
    Ask(Question),
    Pick(Pick),
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct RouteError(pub String);

pub trait ModelRouter: Send + Sync {
    /// All that it may pick. The host starts only if it has every one of them and none can
    /// run commands, and refuses any other pick.
    fn picks(&self) -> Vec<Choice>;

    /// Which model answers its questions. `None` if it asks none.
    fn asks(&self) -> Option<Choice>;

    /// Pick a model for `card`, or ask. `replies` are those to all questions so far, or why
    /// there was none. It must keep nothing between calls: a card may be stopped at any time.
    fn route(&self, card: &CardToRoute, replies: &[Result<String, String>]) -> Result<Turn, RouteError>;
}
