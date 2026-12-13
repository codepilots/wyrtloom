//! Contract for the files agents work on. See `docs/git-and-locks.md`.
//!
//! An agent never touches a file. It is sent contents and replies with changes,
//! which the host checks here and hands to a [`Workspace`] to record on a branch
//! of the card's own. A person merges them.

use crate::check::Checked;
use crate::kanban::{KanbanBoard, KanbanError, Work};
use crate::report::{is_reserved, Merging, Recorder};
use crate::settings::{Settings, Values};
use crate::types::{ActorId, TaskId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use thiserror::Error;

/// Most files a card may be sent, and most it may change in one reply.
pub const MAX_FILES: usize = 20;
/// Most bytes of file contents a card may be sent, and of changes taken back.
pub const MAX_FILE_BYTES: usize = 64 * 1024;
/// Largest file that an agent may read or edit piece by piece.
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// Most lines that one search returns.
pub const MAX_FOUND: usize = 100;
const MAX_PATH_BYTES: usize = 500;
const MAX_SOURCE: usize = 1000;

/// A folder that cards may work on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ProjectEntry")]
pub struct Project {
    pub name: String,
    /// The folder, as an absolute path.
    pub path: String,
    /// The plugin that looks after it. `None` in configs from before there was a choice:
    /// see [`Router`](crate::router::Router).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// What that plugin describes in [`Workspace::project_settings`].
    #[serde(skip_serializing_if = "Values::is_empty")]
    pub settings: Values,
}

/// A project as it is written in a config.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectEntry {
    name: String,
    path: String,
    workspace: Option<String>,
    #[serde(default)]
    settings: Values,
    /// Where Git's setting was before plugins had project settings of their own.
    base: Option<String>,
}

impl From<ProjectEntry> for Project {
    fn from(entry: ProjectEntry) -> Self {
        let ProjectEntry { name, path, workspace, mut settings, base } = entry;
        if let Some(base) = base {
            settings.entry("base").or_insert(base.into());
        }
        Self { name, path, workspace, settings }
    }
}

/// What a person names to make a project of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// An absolute path. Whether there is such a folder is not known yet.
    Folder(String),
    /// Anything that looks like an address, such as `https://…`.
    Address(String),
}

impl Source {
    pub fn parse(text: &str) -> Result<Self, WorkspaceError> {
        let text = text.trim();
        let refused = |why: &str| Err(WorkspaceError::Refused(why.into()));
        if text.is_empty() || text.len() > MAX_SOURCE || text.chars().any(|c| c.is_control() || is_invisible(c)) {
            return refused("name a folder or an address");
        }
        // It would end up in configs and logs.
        let login = text.split_once("://").and_then(|(_, rest)| rest.split(['/', '?', '#']).next()?.rsplit_once('@'));
        if login.is_some_and(|(login, _)| login.contains(':')) {
            return refused("an address must not have a password in it");
        }
        if text.contains("://") || (!text.starts_with('/') && text.contains(':') && text.contains('@')) {
            return Ok(Self::Address(text.into()));
        }
        if !Path::new(text).is_absolute() || text.split('/').any(|step| step == "..") {
            return refused("a folder must be given as a full path without '..'");
        }
        Ok(Self::Folder(text.into()))
    }
}

/// How well a plugin can look after a [`Source`]. The best comes last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    No,
    Possible,
    Best,
}

/// What a plugin says about a [`Source`]. All texts are for people.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub fit: Fit,
    /// What it found, or why it cannot.
    pub says: String,
    /// What it would do at once if it is chosen. A person agrees to exactly this.
    pub will: Vec<String>,
    /// Its suggestions for the project's settings.
    pub settings: Values,
}

impl Offer {
    pub fn no(why: impl Into<String>) -> Self {
        Self { fit: Fit::No, says: why.into(), will: vec![], settings: Values::new() }
    }
}

/// What became of [`Workspace::take_over`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakenOver {
    pub done: Vec<String>,
    /// Files that a person changed meanwhile. They were left as they are.
    pub left: Vec<String>,
}

/// Where one card's work is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub project: String,
    pub card: TaskId,
    /// The card this one is a part of, if that still waits for it. The work then
    /// starts from the parent's branch and is merged into it.
    pub parent: Option<TaskId>,
}

/// One file as it is on a branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileText {
    pub path: String,
    /// `None` if there is no such file yet.
    pub content: Option<String>,
}

/// A file on a branch, without its contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub path: String,
    pub size: usize,
}

/// A line that a search found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    pub path: String,
    /// Counted from 1.
    pub line: usize,
    /// Cut if it is very long.
    pub text: String,
}

/// A whole file to write, or to delete if `content` is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWrite {
    pub path: String,
    pub content: Option<String>,
}

/// What a card's branch would change where it is to be merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changes {
    /// The commit this describes. A merge names it.
    pub commit: String,
    pub files: Vec<String>,
    /// A unified diff. It holds model output, so show it as plain text.
    pub diff: String,
    /// Whether the diff was too long and has been cut.
    pub truncated: bool,
}

/// A file that a card changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangedFile {
    pub path: String,
    /// New and changed lines, first and last, as they are numbered now.
    pub lines: Vec<(u32, u32)>,
    /// Whether it was deleted.
    pub gone: bool,
}

/// Copies of a project that were written out to be checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    pub commit: String,
    /// The commit its changes are compared with.
    pub base: String,
    /// Every file there is now.
    pub files: Vec<String>,
    pub changed: Vec<ChangedFile>,
}

/// Files to add to a merge. It is given what a file holds where the merge goes, and
/// whether other work was merged there since the branch began.
pub type Extra<'a> = &'a dyn Fn(&dyn Fn(&str) -> Option<String>, bool) -> Vec<FileWrite>;

#[derive(Error, Debug, PartialEq, Eq)]
pub enum WorkspaceError {
    #[error("there is no project '{0}' in wyrtloom.toml")]
    NoProject(String),
    #[error("the project '{0}' is switched off: {1}")]
    Off(String, String),
    /// Something the agent, or whoever chose the files, can put right.
    #[error("{0}")]
    Refused(String),
    #[error("it conflicts with other changes in: {0}")]
    Conflict(String),
    #[error("the branch has changed since it was shown")]
    Moved,
    #[error("the project's storage failed: {0}")]
    Storage(String),
}

/// Branches of projects. Implementations must keep people's own branches and
/// working folders as they are, follow no links out of the project, and run none
/// of its code. Every step can be repeated after a crash.
pub trait Workspace: Send + Sync {
    /// The names of the projects there are.
    fn projects(&self) -> Vec<String>;

    /// Work on these projects from now on, or change nothing if any cannot be used.
    fn set_projects(&self, _projects: &[Project]) -> Result<(), WorkspaceError> {
        Err(WorkspaceError::Refused("projects cannot be changed while running".into()))
    }

    /// Settings that each of its projects has.
    fn project_settings(&self) -> Settings {
        Settings { title: "", about: "", fields: vec![] }
    }

    /// Whether it could work on this project now, apart from what others do.
    fn usable(&self, _project: &Project) -> Result<(), WorkspaceError> {
        Ok(())
    }

    /// What it could do with `source`. It only looks, changes nothing, and answers soon.
    fn offer(&self, _source: &Source) -> Offer {
        Offer::no("It cannot be given new projects.")
    }

    /// Do what the offer said, and return the project. Can be repeated after a crash.
    fn create(&self, name: &str, source: &Source, settings: &Values) -> Result<Project, WorkspaceError> {
        match source {
            Source::Folder(path) => {
                Ok(Project { name: name.into(), path: path.clone(), workspace: None, settings: settings.clone() })
            }
            Source::Address(_) => Err(WorkspaceError::Refused("it needs a folder".into())),
        }
    }

    /// Merged work that is not in the person's own folder yet. `None` if there is none,
    /// or if people get it in another way, as with Git.
    fn waiting(&self, _project: &str) -> Result<Option<Changes>, WorkspaceError> {
        Ok(None)
    }

    /// Put merged work, which must still be at `commit`, into the person's own folder. A
    /// person asked for it.
    fn take_over(&self, _project: &str, _commit: &str) -> Result<TakenOver, WorkspaceError> {
        Err(WorkspaceError::Refused("merged work of this project is not taken over like this".into()))
    }

    /// Make sure the card has a branch. With `fresh` it starts over from where it
    /// will be merged; otherwise an existing branch is kept, though
    /// one without changes of its own may be brought up to date.
    fn open(&self, branch: &Branch, fresh: bool) -> Result<(), WorkspaceError>;

    /// The text files at `paths`, with folders expanded, all from one commit.
    /// Refuses more than [`MAX_FILES`] or [`MAX_FILE_BYTES`].
    fn read(&self, branch: &Branch, paths: &[String]) -> Result<Vec<FileText>, WorkspaceError>;

    /// The ordinary files at or below `paths`, in order of their names.
    fn list(&self, branch: &Branch, paths: &[String]) -> Result<Vec<FileInfo>, WorkspaceError>;

    /// The lines of text files at or below `paths` that contain `text`, taken
    /// literally but without regard to case. At most [`MAX_FOUND`], fewer per file.
    fn search(
        &self,
        branch: &Branch,
        paths: &[String],
        text: &str,
    ) -> Result<Vec<Found>, WorkspaceError>;

    /// The text file at `path`, or `None` if there is nothing. Refuses anything else,
    /// and more than [`MAX_TEXT_BYTES`].
    fn text(&self, branch: &Branch, path: &str) -> Result<Option<String>, WorkspaceError>;

    /// Record `writes` on the branch as one step.
    fn commit(
        &self,
        branch: &Branch,
        writes: &[FileWrite],
        message: &str,
    ) -> Result<(), WorkspaceError>;

    /// Make one commit of all on the branch that is not in its target yet. Without it what
    /// an agent wrote and took out again, such as a password, would be merged in the steps
    /// between, where nobody looks. The default is for workspaces that keep no steps.
    fn gather(&self, _branch: &Branch, _message: &str) -> Result<(), WorkspaceError> {
        Ok(())
    }

    /// What merging the branch would change. `None` if nothing.
    fn changes(&self, branch: &Branch) -> Result<Option<Changes>, WorkspaceError>;

    /// Merge the branch, which must still be at `commit`. Merging it again does
    /// nothing.
    fn merge(&self, branch: &Branch, commit: &str, message: &str) -> Result<(), WorkspaceError>;

    /// Like `merge`, with files of the host's own in the same commit.
    fn merge_with(
        &self,
        _branch: &Branch,
        _commit: &str,
        _message: &str,
        _extra: Extra,
    ) -> Result<(), WorkspaceError> {
        Err(WorkspaceError::Refused("this workspace cannot add files to a merge".into()))
    }

    /// Write the project as it is on the branch to the new folder `new`, and as it was
    /// before the branch's changes to the new folder `old`.
    fn export(&self, _branch: &Branch, _new: &Path, _old: &Path) -> Result<Exported, WorkspaceError> {
        Err(WorkspaceError::Refused("this workspace cannot copy a project".into()))
    }

    /// Write the project as it is with all merged work to the new folder `to`.
    fn export_merged(&self, _project: &str, _to: &Path) -> Result<(), WorkspaceError> {
        Err(WorkspaceError::Refused("this workspace cannot copy a project".into()))
    }
}

/// One change in an agent's reply: new content, edits, or deletion.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct FileChange {
    pub path: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub edits: Option<Vec<Edit>>,
    #[serde(default)]
    pub delete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Edit {
    /// Must occur exactly once in the file.
    pub find: String,
    pub replace: String,
}

/// `path` in its one accepted spelling: relative, with no empty, `.` or `..`
/// steps, nothing inside `.git`, and no invisible characters. `.` is the whole
/// project. A slash at the end, as for a folder, is dropped.
pub fn normal_path(path: &str) -> Result<String, &'static str> {
    let path = path.trim();
    if path == "." || path == "./" {
        return Ok(".".into());
    }
    let path = path.strip_prefix("./").unwrap_or(path);
    let path = path.strip_suffix('/').unwrap_or(path);
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return Err("a path is empty or too long");
    }
    if path.contains('\\') || path.chars().any(|c| c.is_control() || is_invisible(c)) {
        return Err("a path has a character that is not allowed");
    }
    for step in path.split('/') {
        if step.is_empty() || step == "." || step == ".." {
            return Err("a path must be relative to the project, without '..'");
        }
        // Git also refuses these, and other spellings that some systems read as `.git`.
        if step.eq_ignore_ascii_case(".git") {
            return Err("a path is inside .git");
        }
    }
    Ok(path.into())
}

/// Whether `outer` is `inner` or a folder that contains it.
pub fn covers(outer: &str, inner: &str) -> bool {
    outer == "."
        || outer == inner
        || inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with('/'))
}

/// Whether two lists of paths have a file in common. Case is ignored, since some
/// file systems do so.
pub fn overlap(a: &[String], b: &[String]) -> bool {
    let lower = |paths: &[String]| paths.iter().map(|p| p.to_lowercase()).collect::<Vec<_>>();
    let (a, b) = (lower(a), lower(b));
    a.iter().any(|x| b.iter().any(|y| covers(x, y) || covers(y, x)))
}

/// Whether a file probably holds something private, going by its name: hidden files, and
/// usual names for keys. Plugins leave these out of what nobody chose file by file.
pub fn seems_private(path: &str) -> bool {
    let key = |name: &str| {
        let name = name.to_lowercase();
        let endings = [".pem", ".key", ".p12", ".pfx", ".kdbx", ".keystore", ".jks", ".ppk"];
        name.starts_with("id_") || endings.iter().any(|e| name.ends_with(e))
    };
    path.split('/').any(|step| step.starts_with('.')) || path.rsplit('/').next().is_some_and(key)
}

/// Characters that a reader would not see, or that change how others are shown.
fn is_invisible(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\t'))
        || matches!(c,
            '\u{00AD}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
            | '\u{FFA0}' | '\u{E0000}'..='\u{E0FFF}')
}

/// Text in which characters that a reader would not see are spelt out.
pub fn mark_invisible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // Part of a line ending, not worth marking.
            '\r' if chars.peek() == Some(&'\n') => out.push(c),
            c if is_invisible(c) => out.push_str(&format!("⟨U+{:04X}⟩", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Turn an agent's changes into whole files, or say why they cannot be made.
/// `now` is what the agent was sent.
pub fn apply(
    changes: &[FileChange],
    work: &Work,
    now: &[FileText],
) -> Result<Vec<FileWrite>, String> {
    if changes.len() > MAX_FILES {
        return Err(format!("the reply changes more than {MAX_FILES} files"));
    }
    let size: usize = changes
        .iter()
        .map(|c| {
            let edits = c.edits.iter().flatten().map(|e| e.find.len() + e.replace.len());
            c.content.as_ref().map_or(0, String::len) + edits.sum::<usize>()
        })
        .sum();
    if size > MAX_FILE_BYTES {
        return Err(format!("the reply has more than {} KiB of changes", MAX_FILE_BYTES / 1024));
    }
    let now: BTreeMap<&str, &str> =
        now.iter().filter_map(|f| Some((f.path.as_str(), f.content.as_deref()?))).collect();
    let mut writes: Vec<FileWrite> = vec![];
    for change in changes {
        let path = normal_path(&change.path)?;
        if path == "." || !work.files.iter().any(|f| covers(f, &path)) {
            return Err(format!("the card may not change {path}"));
        }
        if is_reserved(&path) {
            return Err(format!("{path} is written by Wyrtloom and cannot be changed"));
        }
        if writes.iter().any(|w| w.path == path) {
            return Err(format!("{path} is changed twice in one reply"));
        }
        let current = now.get(path.as_str()).copied();
        let content = match (&change.content, &change.edits, change.delete) {
            (Some(content), None, false) => Some(content.clone()),
            // Finding nothing in a file with nothing in it can only mean this.
            (None, Some(edits), false)
                if current.unwrap_or_default().is_empty()
                    && edits.len() == 1
                    && edits[0].find.is_empty() =>
            {
                Some(edits[0].replace.clone())
            }
            (None, Some(edits), false) => {
                let mut text =
                    current.ok_or_else(|| format!("{path} does not exist, so it has nothing to edit"))?
                        .to_string();
                for edit in edits {
                    // Overlapping finds count too, so `matches` would not do.
                    let first = text.find(&edit.find).filter(|_| !edit.find.is_empty());
                    let first = first
                        .ok_or_else(|| format!("in {path}, the text to find is not there"))?;
                    if text.rfind(&edit.find) != Some(first) {
                        return Err(format!("in {path}, the text to find occurs more than once"));
                    }
                    text.replace_range(first..first + edit.find.len(), &edit.replace);
                }
                Some(text)
            }
            (None, None, true) => {
                current.ok_or_else(|| format!("{path} does not exist, so it cannot be deleted"))?;
                None
            }
            _ => return Err(format!("{path} needs exactly one of content, edits or delete")),
        };
        writes.push(FileWrite { path, content });
    }
    Ok(writes)
}

/// Why changes could not be merged.
#[derive(Error, Debug)]
pub enum MergeError {
    #[error(transparent)]
    Board(#[from] KanbanError),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    /// The check or a plugin found something that a person must accept knowingly.
    #[error("{0}; merging it has to be confirmed")]
    Unconfirmed(String),
}

/// Merge the changes that the open question `question` of card `id` is about, and
/// mark the card done, on behalf of the person `actor`. If a check found it wanting,
/// `confirmed` has to say that the person knows. With a `recorder`, the result of the
/// check is written into the project.
///
/// The merge comes first: if recording it fails, approving again finds it made.
pub fn approve(
    board: &dyn KanbanBoard,
    workspace: &dyn Workspace,
    recorder: Option<&Recorder>,
    id: TaskId,
    question: uuid::Uuid,
    actor: ActorId,
    confirmed: bool,
) -> Result<(), MergeError> {
    let task = board.get(id)?;
    let open = task.question.filter(|q| q.id == question).ok_or(KanbanError::QuestionClosed)?;
    let (Some(proposal), Some(work)) = (open.changes, task.work) else {
        return Err(KanbanError::InvalidAnswer("there are no changes to merge").into());
    };
    // Parts are merged without a question, so this card is not one.
    let branch = Branch { project: work.project, card: id, parent: None };
    let mut message = message(&task.title, id);
    if proposal.needs_confirmation() && !confirmed {
        let held = proposal.answers.iter().filter(|a| a.needs_confirmation()).map(|a| format!("{}: {}", a.listener, a.reason));
        let check = proposal.check.iter().filter(|c| c.needs_confirmation()).map(|c| format!("the check says: {}", c.verdict));
        return Err(MergeError::Unconfirmed(check.chain(held).collect::<Vec<_>>().join("; ")));
    }
    let held: Vec<_> = proposal.answers.iter().filter(|a| a.needs_confirmation()).map(|a| a.listener.as_str()).collect();
    if !held.is_empty() {
        message.push_str(&format!("Wyrtloom-Merged-Despite: {}\n", held.join(", ")));
    }
    let Some(check) = &proposal.check else {
        workspace.merge(&branch, &proposal.commit, &message)?;
        return Ok(board.accept_changes(id, question, actor)?);
    };
    message.push_str(&format!("Wyrtloom-Check: {}\n", check.summary()));
    match recorder {
        // Only what was checked may be recorded as checked.
        Some(recorder) if check.commit == proposal.commit => {
            record(workspace, recorder, check, &branch, &task.title, &actor, &message)?
        }
        _ => workspace.merge(&branch, &proposal.commit, &message)?,
    }
    Ok(board.accept_changes(id, question, actor)?)
}

fn record(
    workspace: &dyn Workspace,
    recorder: &Recorder,
    check: &Checked,
    branch: &Branch,
    title: &str,
    actor: &ActorId,
    message: &str,
) -> Result<(), WorkspaceError> {
    let card = branch.card.to_string();
    let by = actor.strip_prefix("human:").unwrap_or(actor);
    workspace.merge_with(branch, &check.commit, message, &|read, moved| {
        let merging = Merging { project: &branch.project, card: &card, title, by, moved };
        recorder.files(check, &merging, read)
    })
}

/// The commit message for a card. It names no person: the board knows who, and
/// the project may be public.
pub fn message(title: &str, id: TaskId) -> String {
    let title: String = title.chars().filter(|c| !is_invisible(*c) && *c != '\n').collect();
    format!("{}\n\nWyrtloom card {id}\n", title.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(files: &[&str]) -> Work {
        Work {
            project: "p".into(),
            files: files.iter().map(|f| f.to_string()).collect(),
            reads: vec![],
        }
    }

    fn text(path: &str, content: &str) -> FileText {
        FileText { path: path.into(), content: Some(content.into()) }
    }

    fn change(json: &str) -> FileChange {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn paths_have_one_spelling_and_stay_inside() {
        for (given, normal) in
            [("src/a.rs", "src/a.rs"), ("./src/", "src"), (" a ", "a"), (".", "."), (".gitignore", ".gitignore")]
        {
            assert_eq!(normal_path(given).unwrap(), normal);
        }
        for bad in [
            "", "/etc/passwd", "../x", "a/../b", "a//b", "a/./b", ".git", ".git/config", "a/.GIT/x",
            "a\\b", "a\nb", "a\u{202E}b", "a\0b", "..",
        ] {
            assert!(normal_path(bad).is_err(), "{bad:?}");
        }
        assert!(normal_path(&"a".repeat(501)).is_err());
    }

    #[test]
    fn locks_overlap_by_folder_and_ignore_case() {
        let o = |a: &str, b: &str| {
            let (a, b) = (vec![a.to_string()], vec![b.to_string()]);
            assert_eq!(overlap(&a, &b), overlap(&b, &a));
            overlap(&a, &b)
        };
        assert!(o("src", "src/a"));
        assert!(o("SRC/A", "src/a"));
        assert!(o(".", "src/a"));
        assert!(!o("src", "src2/a"));
        assert!(!o("src/a", "src/b"));
        assert!(!overlap(&[], &["a".into()]));
    }

    #[test]
    fn private_files_are_known_by_their_names() {
        for private in [".env", "a/.git/config", ".ssh/x", "certs/server.PEM", "id_rsa", "a/id_ed25519.pub"] {
            assert!(seems_private(private), "{private}");
        }
        for open in ["a", "src/env.rs", "keys.md", "grid_x", "a.b/c"] {
            assert!(!seems_private(open), "{open}");
        }
    }

    #[test]
    fn changes_are_applied_only_inside_the_files_given() {
        let now = [text("src/a", "one two"), text("other", "x")];
        let ok = |json: &str| apply(&[change(json)], &work(&["src"]), &now);
        assert_eq!(
            ok(r#"{"path":"src/a","edits":[{"find":"one","replace":"1"},{"find":"two","replace":"2"}]}"#),
            Ok(vec![FileWrite { path: "src/a".into(), content: Some("1 2".into()) }])
        );
        assert!(ok(r#"{"path":"src/new","content":"n"}"#).is_ok());
        assert_eq!(
            ok(r#"{"path":"src/a","delete":true}"#).unwrap()[0].content,
            None
        );
        for bad in [
            r#"{"path":"other","content":"n"}"#,
            r#"{"path":"src/../other","content":"n"}"#,
            r#"{"path":"SRC/a","content":"n"}"#,
            r#"{"path":"src/a"}"#,
            r#"{"path":"src/a","content":"n","delete":true}"#,
            r#"{"path":"src/b","delete":true}"#,
            r#"{"path":"src/b","edits":[]}"#,
            r#"{"path":"src/a","edits":[{"find":"three","replace":""}]}"#,
            r#"{"path":"src/a","edits":[{"find":"","replace":"x"}]}"#,
            r#"{"path":"src/a","edits":[{"find":"o","replace":"x"}]}"#,
        ] {
            assert!(ok(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_find_that_overlaps_itself_is_ambiguous() {
        let c = change(r#"{"path":"a","edits":[{"find":"aa","replace":"b"}]}"#);
        assert!(apply(&[c], &work(&["a"]), &[text("a", "aaa")]).is_err());
    }

    #[test]
    fn replies_are_limited() {
        let big = FileChange {
            path: "a".into(),
            content: Some("x".repeat(MAX_FILE_BYTES + 1)),
            ..Default::default()
        };
        let first = r#"{"path":"a","edits":[{"find":"","replace":"new"}]}"#;
        for now in [vec![], vec![text("a", "")]] {
            let writes = apply(&[change(first)], &work(&["a"]), &now).unwrap();
            assert_eq!(writes[0].content.as_deref(), Some("new"));
        }
        assert!(apply(&[change(first)], &work(&["a"]), &[text("a", "old")]).is_err());
        assert!(apply(&[big], &work(&["."]), &[]).is_err());
        let c = |path: String| FileChange { path, content: Some("x".into()), ..Default::default() };
        assert!(apply(&[c("a".into()), c("./a".into())], &work(&["."]), &[]).is_err());
        let many: Vec<_> = (0..=MAX_FILES).map(|i| c(i.to_string())).collect();
        assert!(apply(&many, &work(&["."]), &[]).is_err());
    }

    #[test]
    fn hidden_characters_are_spelt_out() {
        assert_eq!(mark_invisible("a\u{202E}b\tc\r\nd\re"), "a⟨U+202E⟩b\tc\r\nd⟨U+000D⟩e");
        assert_eq!(message("a\nb\u{200B}", uuid::Uuid::nil()).lines().next(), Some("ab"));
    }
}
