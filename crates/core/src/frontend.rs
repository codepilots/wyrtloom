//! Contract for a frontend: a plugin that presents the core's state to people
//! and records what they ask for. See `docs/runtime.md`.
//!
//! A frontend is handed everything it may touch. It opens none of the core's
//! storage itself, and is given no LLM provider, so it cannot run an agent: it
//! asks for a run with [`KanbanBoard::request_run`].

use crate::kanban::KanbanBoard;
use crate::logger::{CallLog, CallLogger, LogError};
use crate::report::Recorder;
use crate::settings::SettingsStore;
use crate::skill_source::NamedSource;
use crate::skill_watch::SkillChecks;
use crate::skills::SkillStore;
use crate::types::TaskId;
use crate::router::Router;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;

/// Read-only access to the call log, so a frontend cannot add entries.
pub trait CallHistory: Send + Sync {
    fn calls(&self) -> Result<Vec<CallLog>, LogError>;

    /// The calls made for one task, oldest first, with what the model replied.
    fn calls_for(&self, task: TaskId) -> Result<Vec<CallLog>, LogError>;
}

/// The only way to turn a logger into a [`CallHistory`]. The logger is private,
/// so holders of the view cannot get back to `record`.
pub struct ReadOnlyLog(Arc<dyn CallLogger>);

impl ReadOnlyLog {
    pub fn new(logger: Arc<dyn CallLogger>) -> Self {
        Self(logger)
    }
}

impl CallHistory for ReadOnlyLog {
    fn calls(&self) -> Result<Vec<CallLog>, LogError> {
        self.0.all_logs()
    }

    fn calls_for(&self, task: TaskId) -> Result<Vec<CallLog>, LogError> {
        self.0.calls_for(task)
    }
}

/// A provider and model, for people to choose from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInfo {
    /// For [`KanbanBoard::choose_provider`]. `None` for the usual one.
    pub id: Option<String>,
    pub name: String,
    pub model: String,
    /// Whether it is an agent that can run commands on the host's computer.
    pub runs_commands: bool,
    /// Whether it is an agent with skills of its own, which is given none.
    #[serde(default)]
    pub own_skills: bool,
}

/// What the host lends to a frontend.
#[derive(Clone)]
pub struct CoreHandles {
    pub board: Arc<dyn KanbanBoard>,
    pub calls: Arc<dyn CallHistory>,
    /// For showing and merging agents' changes. `None` if there are no projects.
    pub workspace: Option<Arc<Router>>,
    /// Writes the result of a check into the project when a card is merged. `None` if
    /// checks are off.
    pub recorder: Option<Arc<Recorder>>,
    /// For showing and changing settings. `None` if the host has none to offer.
    pub settings: Option<Arc<dyn SettingsStore>>,
    /// For looking after skills. `None` if the host keeps none.
    pub skills: Option<Arc<dyn SkillStore>>,
    /// What checks them. `None` if nothing does.
    pub skill_checks: Option<Arc<dyn SkillChecks>>,
    /// Where skills can be looked for on the web. Empty if nowhere.
    pub skill_sources: Vec<NamedSource>,
    /// The providers a card may run with. The first is the usual one.
    pub providers: Vec<ProviderInfo>,
    /// The `wyrtloom.toml` the host was started with.
    pub config_path: String,
}

#[derive(Error, Debug)]
#[error("frontend failed: {0}")]
pub struct FrontendError(pub String);

pub trait Frontend: Send + Sync {
    /// Serve until something fails. Blocks the calling thread, which must not be
    /// inside an async runtime; an implementation may start its own.
    fn serve(&self, core: CoreHandles) -> Result<(), FrontendError>;
}
