//! Contract for what carries announcements from a [`MessageStore`](crate::messages::MessageStore)
//! to the plugins that listen. It decides nothing about who may listen or publish: the
//! [`Hub`](crate::hub::Hub) has done that. See `docs/plugin-messages.md`.

use crate::messages::Message;
use std::sync::Arc;
use thiserror::Error;

#[derive(Error, Debug, PartialEq, Eq)]
pub enum BusError {
    #[error("the message could not be kept: {0}")]
    Store(String),
    #[error("'{0}' listens already")]
    Twice(String),
}

/// What is called with each message. An error means: try again later.
pub type Hear = Arc<dyn Fn(&Message) -> Result<(), String> + Send + Sync>;

pub struct Subscription {
    /// Names the listener, also after a restart.
    pub name: String,
    pub topics: Vec<String>,
    pub hear: Hear,
}

/// How a listener is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub name: String,
    /// Why the last message could not be dealt with. `None` if it could.
    pub failing: Option<String>,
    /// Messages given up on since the start.
    pub skipped: u64,
}

/// Implementations must:
///
/// - keep a message before `publish` returns, and deliver it even if the program stops
///   in between,
/// - give each listener its messages in order, at least once, and go on after a restart
///   where it was. A new listener begins with what happens from then on,
/// - keep listeners apart: one that is slow, fails or panics holds up no other, and
/// - give up on a message after a few attempts, and say so in [`status`](Self::status).
pub trait MessageBus: Send + Sync {
    fn publish(&self, message: &Message) -> Result<(), BusError>;

    /// Deliver to this listener from now on, on a thread of its own.
    fn subscribe(&self, subscription: Subscription) -> Result<(), BusError>;

    fn status(&self) -> Vec<Status>;
}
