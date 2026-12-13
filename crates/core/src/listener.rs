//! Contract for plugins that listen: `wyrtloom.listener`. A plugin is called with a
//! message and a [`Host`], which does for it what a person has agreed to and nothing else.
//!
//! **No listener calls a model.** One that needs a model's judgement answers a checkpoint
//! with [`Answer::Ask`], and the host runs a card.

use crate::kanban::TaskState;
use crate::messages::{Message, MessageStore};
use crate::types::{TaskId, Timestamp};
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;

#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[error("{0}")]
pub struct ListenError(pub String);

impl From<String> for ListenError {
    fn from(why: String) -> Self {
        Self(why)
    }
}

impl From<&str> for ListenError {
    fn from(why: &str) -> Self {
        Self(why.into())
    }
}

/// An answer to a checkpoint. Reasons and advice are plain text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Pass,
    /// Not good, but a person may merge it with one click. With `advice` the agent may
    /// try to better it first. Leave it out if the agent can do nothing about it.
    Concern { reason: String, advice: Option<String> },
    /// The same, but merging it needs a second yes.
    Object { reason: String, advice: Option<String> },
    /// It has nothing to say about work like this.
    NotMine,
    /// Ask a model, by a card. See [`Listener::judge`].
    Ask(NewCard),
}

/// A card that a plugin wants.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewCard {
    pub title: String,
    /// All that its agent is told.
    pub prompt: String,
    /// Files it may change and files it may see, within those of the card it is about.
    /// One that answers a checkpoint can only see files.
    pub files: Vec<String>,
    pub reads: Vec<String>,
    /// One of the host's providers. `None`: the same as the card it is about.
    pub provider: Option<String>,
}

/// A card, as plugins see it. All texts may be a model's.
#[derive(Debug, Clone, PartialEq)]
pub struct CardInfo {
    pub id: TaskId,
    pub title: String,
    pub state: TaskState,
    pub prompt: Option<String>,
    pub result: Option<String>,
    pub project: Option<String>,
    pub files: Vec<String>,
    /// Why it is blocked, if it is.
    pub blocked: Option<String>,
    /// Whether it waits for other cards, and not for a person.
    pub waits_for_cards: bool,
    /// When it last changed.
    pub since: Timestamp,
}

/// What an agent changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkInfo {
    pub files: Vec<String>,
    /// A unified diff.
    pub diff: String,
    /// Whether the diff is too long and has been cut.
    pub truncated: bool,
}

/// A line that an agent added, with its number in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    pub path: String,
    pub line: u32,
    pub text: String,
}

impl WorkInfo {
    /// The new lines in the diff. If it is [`truncated`](Self::truncated), some are missing.
    pub fn added(&self) -> Vec<Added> {
        let (mut path, mut line, mut left, mut found) = (None, 0, (0, 0), vec![]);
        for text in self.diff.lines() {
            // Inside a hunk the counts say how long it is, so a line that looks like a
            // header is still a line of the file.
            if left != (0, 0) {
                match text.as_bytes().first() {
                    Some(b'+') => {
                        if let Some(path) = &path {
                            found.push(Added { path: String::clone(path), line, text: text[1..].into() });
                        }
                        (line, left.1) = (line + 1, left.1 - 1.min(left.1));
                    }
                    Some(b'-') => left.0 -= 1.min(left.0),
                    Some(b'\\') => {}
                    _ => (line, left) = (line + 1, (left.0 - 1.min(left.0), left.1 - 1.min(left.1))),
                }
            } else if let Some(name) = text.strip_prefix("+++ ") {
                // Git puts names with unusual characters in quotes.
                let name = name.trim_end_matches('\t').trim_matches('"');
                path = name.strip_prefix("b/").map(String::from);
            } else if let Some((old, new)) = hunk(text) {
                (line, left) = (new.0, (old.1, new.1));
            }
        }
        found
    }
}

type Range = (u32, u32);

/// The line ranges in `@@ -1,2 +3,4 @@`.
fn hunk(text: &str) -> Option<(Range, Range)> {
    let mut parts = text.strip_prefix("@@ ")?.split(' ');
    let mut range = |sign| {
        let text = parts.next()?.strip_prefix(sign)?;
        let (from, count) = text.split_once(',').unwrap_or((text, "1"));
        Some((from.parse().ok()?, count.parse().ok()?))
    };
    Some((range('-')?, range('+')?))
}

/// How the tests of a project went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tested {
    pub passed: u32,
    /// The names of those that fail.
    pub failed: Vec<String>,
}

/// What the host does for a plugin. An error is a sentence for people: the plugin was not
/// allowed to, or it did not work.
pub trait Host: Send + Sync {
    /// Publish on a topic that the plugin declared. `data` must have exactly its fields.
    fn publish(&self, topic: &str, data: Value) -> Result<(), String>;

    /// Needs [`Right::Cards`](crate::messages::Right), as does `cards`.
    fn card(&self, id: TaskId) -> Result<CardInfo, String>;

    fn cards(&self, states: &[TaskState]) -> Result<Vec<CardInfo>, String>;

    /// What the card's agent has changed and nobody has merged. Needs `Right::Work`, as
    /// does `text`.
    fn work(&self, card: TaskId) -> Result<WorkInfo, String>;

    /// A text file as the card's agent left it. `None` if there is none.
    fn text(&self, card: TaskId, path: &str) -> Result<Option<String>, String>;

    /// Run the project's tests on its merged work. May take minutes. `None` if there is
    /// nothing that can test it. Needs `Right::Tests`.
    fn test(&self, project: &str) -> Result<Option<Tested>, String>;

    /// Put a card on the board that follows from the card the current message is about.
    /// Only while dealing with a message: if that comes again, the card does not. Needs
    /// `Right::Propose`.
    fn propose(&self, card: NewCard) -> Result<TaskId, String>;

    /// Wait this long, for [`Listener::start`]. `false` if the program is about to end.
    fn wait(&self, time: Duration) -> bool;
}

/// A plugin that listens or publishes. Every method may be called on any thread.
pub trait Listener: Send + Sync {
    /// Called once when the host starts, on a thread of its own. For a plugin that
    /// publishes by itself.
    fn start(&self, _host: &dyn Host) {}

    /// An announcement that the plugin listens for. It can come more than once. An error
    /// brings it again later, so return one only if that may help.
    fn hear(&self, _message: &Message, _host: &dyn Host) -> Result<(), ListenError> {
        Ok(())
    }

    /// A checkpoint that the plugin answers. `stop` says that nobody waits any more.
    fn answer(&self, _gate: &Message, _host: &dyn Host, _stop: &dyn Fn() -> bool) -> Result<Answer, ListenError> {
        Ok(Answer::NotMine)
    }

    /// The final answer after [`Answer::Ask`], from what the card's agent said. That text
    /// is a model's: take it for data, and expect anything. Asking again is not possible.
    fn judge(&self, _gate: &Message, _said: &str, _host: &dyn Host) -> Result<Answer, ListenError> {
        Err("it cannot use what the card said".into())
    }
}

/// A [`MessageStore`] that a listener's board must have.
pub(crate) fn store(board: &dyn crate::kanban::KanbanBoard) -> Result<&dyn MessageStore, String> {
    board.messages().ok_or_else(|| "this board keeps no messages".into())
}

/// For the tests of plugins.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// A host that holds what a test gives it and records what a plugin does.
    #[derive(Default)]
    pub struct FakeHost {
        pub cards: Vec<CardInfo>,
        pub work: WorkInfo,
        pub texts: BTreeMap<String, String>,
        /// What `test` says.
        pub tested: Option<Tested>,
        pub published: Mutex<Vec<(String, Value)>>,
        pub proposed: Mutex<Vec<NewCard>>,
        /// How often `wait` returns at once before it says that the program ends.
        pub waits: Mutex<Vec<Duration>>,
        pub wait_until: usize,
    }

    impl FakeHost {
        /// With work in which each file is new.
        pub fn with_files(files: &[(&str, &str)]) -> Self {
            let diff = files.iter().map(|(path, text)| {
                let added: String = text.lines().map(|l| format!("+{l}\n")).collect();
                format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n{added}", text.lines().count())
            });
            Self {
                work: WorkInfo { files: files.iter().map(|f| f.0.into()).collect(), diff: diff.collect(), truncated: false },
                texts: files.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect(),
                ..Default::default()
            }
        }

        pub fn published(&self) -> Vec<(String, Value)> {
            self.published.lock().unwrap().clone()
        }

        pub fn proposed(&self) -> Vec<NewCard> {
            self.proposed.lock().unwrap().clone()
        }
    }

    impl Host for FakeHost {
        fn publish(&self, topic: &str, data: Value) -> Result<(), String> {
            self.published.lock().unwrap().push((topic.into(), data));
            Ok(())
        }
        fn card(&self, id: TaskId) -> Result<CardInfo, String> {
            self.cards.iter().find(|c| c.id == id).cloned().ok_or_else(|| "there is no such card".into())
        }
        fn cards(&self, states: &[TaskState]) -> Result<Vec<CardInfo>, String> {
            Ok(self.cards.iter().filter(|c| states.contains(&c.state)).cloned().collect())
        }
        fn work(&self, _: TaskId) -> Result<WorkInfo, String> {
            Ok(self.work.clone())
        }
        fn text(&self, _: TaskId, path: &str) -> Result<Option<String>, String> {
            Ok(self.texts.get(path).cloned())
        }
        fn test(&self, _: &str) -> Result<Option<Tested>, String> {
            Ok(self.tested.clone())
        }
        fn propose(&self, card: NewCard) -> Result<TaskId, String> {
            self.proposed.lock().unwrap().push(card);
            Ok(TaskId::new_v4())
        }
        fn wait(&self, time: Duration) -> bool {
            let mut waits = self.waits.lock().unwrap();
            waits.push(time);
            waits.len() <= self.wait_until
        }
    }

    /// A card in this state, with nothing else to it.
    pub fn card(title: &str, state: TaskState) -> CardInfo {
        CardInfo {
            id: TaskId::new_v4(),
            title: title.into(),
            state,
            prompt: None,
            result: None,
            project: Some("shop".into()),
            files: vec![".".into()],
            blocked: None,
            waits_for_cards: false,
            since: Timestamp::now(),
        }
    }

    /// A message as a plugin gets it.
    pub fn message(topic: &str, data: Value) -> Message {
        Message {
            id: TaskId::new_v4(),
            topic: topic.into(),
            version: (1, 0),
            source: "test".into(),
            at: Timestamp::now(),
            cause: None,
            hops: 0,
            data: data.as_object().cloned().unwrap_or_default(),
        }
    }

    /// The checkpoint for finished work on this card.
    pub fn finished(card: TaskId) -> Message {
        Message::work_finished(card, "shop", &"0a".repeat(20))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn added_lines_are_found_with_their_numbers() {
        let diff = "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@ fn\n one\n-two\n+TWO\n three\n\
                    @@ -10 +10,2 @@\n ten\n+++ b/not-a-header\n\\ No newline at end of file\n\
                    --- a/gone\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n--- /dev/null\n+++ b/new file\t\n@@ -0,0 +1 @@\n+hi\n";
        let found = WorkInfo { diff: diff.into(), ..Default::default() }.added();
        let found: Vec<_> = found.iter().map(|a| (a.path.as_str(), a.line, a.text.as_str())).collect();
        assert_eq!(found, [("x", 2, "TWO"), ("x", 11, "++ b/not-a-header"), ("new file", 1, "hi")]);
    }
}
