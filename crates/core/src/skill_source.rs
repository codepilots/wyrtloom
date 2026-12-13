//! Contract for plugins that find skills on the web: `wyrtloom.skill_source`. See
//! `docs/skills.md`.
//!
//! A source only looks and downloads. Everything it returns was written by strangers. The
//! [store](crate::skills::SkillStore) holds it to its limits, and it waits for a yes like any
//! other text.

use crate::skills::{Bundle, SkillError, SkillStore, UsedSkill};
use crate::types::ActorId;
use crate::workspace::mark_invisible;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;

/// Longest search, in characters, and most skills that one finds.
pub const MAX_SEARCH: usize = 200;
pub const MAX_FOUND: usize = 20;

/// A skill that a source knows of.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineSkill {
    /// For [`SkillSource::fetch`].
    pub id: String,
    pub name: String,
    pub description: String,
    /// Who published it.
    pub by: String,
    /// Its page for people.
    pub address: String,
    /// What the source says about it, such as how often it was downloaded.
    pub about: String,
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    #[error("there is no such skill")]
    NotFound,
    /// For the person who asked.
    #[error("{0}")]
    Refused(String),
    #[error("the source cannot be used now: {0}")]
    Unavailable(String),
}

/// Whoever calls it checks that the person may: what is searched for leaves this computer.
/// It may take long, so not where others wait.
pub trait SkillSource: Send + Sync {
    /// At most `limit`, the best first.
    fn search(&self, text: &str, limit: usize) -> Result<Vec<OnlineSkill>, SourceError>;

    /// All files of the newest version, with where exactly they are from.
    fn fetch(&self, id: &str) -> Result<Bundle, SourceError>;
}

/// A source as the host knows it.
#[derive(Clone)]
pub struct NamedSource {
    /// Of the plugin.
    pub name: String,
    /// For people.
    pub title: String,
    pub source: Arc<dyn SkillSource>,
}

impl NamedSource {
    /// What fits `text`, with characters spelt out that a reader would not see.
    pub fn search(&self, text: &str) -> Result<Vec<OnlineSkill>, SourceError> {
        let text = text.trim();
        if text.is_empty() || text.chars().count() > MAX_SEARCH {
            return Err(SourceError::Refused(format!("a search has 1 to {MAX_SEARCH} characters")));
        }
        let mut found = self.source.search(text, MAX_FOUND)?;
        found.truncate(MAX_FOUND);
        // Their pages become links.
        found.iter_mut().filter(|s| !s.address.starts_with("https://")).for_each(|s| s.address.clear());
        for text in found.iter_mut().flat_map(|s| [&mut s.name, &mut s.description, &mut s.by, &mut s.about]) {
            *text = mark_invisible(&text.chars().take(1500).collect::<String>());
        }
        Ok(found)
    }

    /// Download a skill and have the store keep it. It then waits for a yes.
    pub fn take_in(&self, store: &dyn SkillStore, id: &str, by: ActorId) -> Result<UsedSkill, SkillError> {
        let mut bundle = self.source.fetch(id).map_err(|e| match e {
            SourceError::NotFound => SkillError::NotFound,
            e => SkillError::Refused(e.to_string()),
        })?;
        // Not for the plugin to say, as updates are known by it.
        (bundle.origin.source, bundle.origin.id) = (self.name.clone(), id.into());
        store.take_bundle(bundle, by)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Says;

    impl SkillSource for Says {
        fn search(&self, _: &str, limit: usize) -> Result<Vec<OnlineSkill>, SourceError> {
            let bad = OnlineSkill { name: "a\u{200B}".into(), address: "javascript:alert(1)".into(), ..Default::default() };
            let good = OnlineSkill { address: "https://x.test/a".into(), ..Default::default() };
            Ok([bad, good].into_iter().cycle().take(limit + 5).collect())
        }
        fn fetch(&self, _: &str) -> Result<Bundle, SourceError> {
            Err(SourceError::NotFound)
        }
    }

    #[test]
    fn what_a_source_says_is_made_fit_to_show() {
        let source = NamedSource { name: "s".into(), title: "S".into(), source: Arc::new(Says) };
        let found = source.search(" pdf ").unwrap();
        assert_eq!(found.len(), MAX_FOUND);
        assert_eq!((found[0].name.as_str(), found[0].address.as_str()), ("a⟨U+200B⟩", ""));
        assert_eq!(found[1].address, "https://x.test/a");
        assert!(source.search(" ").is_err() && source.search(&"x".repeat(MAX_SEARCH + 1)).is_err());
    }
}
