//! Contract for checking a project's tests, and the rules that judge the result.
//! See `docs/checks.md`.
//!
//! A [`Checker`] knows one language and only measures. The verdict, the advice to the
//! agent and the record are made here, so that they mean the same for every language.

use crate::inspect::{Inspected, Needed};
use crate::types::Timestamp;
use crate::workspace::{mark_invisible, Branch, Exported, Workspace, WorkspaceError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Lines of code, counted from 1.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Place {
    pub path: String,
    pub first: u32,
    pub last: u32,
}

impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.first == self.last {
            true => write!(f, "{}:{}", self.path, self.first),
            false => write!(f, "{}:{}-{}", self.path, self.first, self.last),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub test: String,
    pub why: String,
    /// Whether it failed before the change too.
    #[serde(default)]
    pub before: bool,
}

/// A small fault that was planted and that no test noticed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    pub path: String,
    pub line: u32,
    pub was: String,
    pub now: String,
}

/// A call that is often misused. Not proof of harm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Risk {
    pub path: String,
    pub line: u32,
    pub what: String,
}

/// What a checker found. What it did not or cannot measure is left at its default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Measured {
    /// The programs it used, with their versions.
    pub tools: Vec<String>,
    pub passed: u32,
    pub failed: Vec<Failure>,
    pub skipped: Vec<String>,
    /// Tests that passed before the change.
    pub passed_before: Option<u32>,
    /// Those of them that are gone or skipped now.
    pub lost: Vec<String>,
    /// Tests that did not come out the same twice.
    pub unsteady: Vec<String>,
    pub new_tests: u32,
    /// How many of the new tests fail without the change.
    pub new_tests_need_change: Option<u32>,
    /// New or changed tests that check nothing.
    pub unchecked: Vec<String>,
    /// Changed statements.
    pub lines: u32,
    pub lines_run: u32,
    pub not_run: Vec<Place>,
    /// Ways through changed code that no test takes.
    pub branches: Vec<String>,
    /// Faults planted, and how many of them a test noticed.
    pub faults: u32,
    pub caught: u32,
    pub missed: Vec<Fault>,
    /// Faults that were not tried, for lack of time or because of the limit.
    pub faults_left_out: u32,
    /// Percent of the whole project that tests run, now and before.
    pub coverage: Option<u32>,
    pub coverage_before: Option<u32>,
    pub risky: Vec<Risk>,
    pub warnings: Vec<String>,
    pub seconds: u32,
}

impl Measured {
    /// Both, for a project in two languages.
    fn and(mut self, other: Measured) -> Measured {
        let both = |a: Option<u32>, b: Option<u32>| a.zip(b).map(|(a, b)| a + b);
        // Nothing is known about them if there are none.
        self.new_tests_need_change = match (self.new_tests, other.new_tests) {
            (0, _) => other.new_tests_need_change,
            (_, 0) => self.new_tests_need_change,
            _ => both(self.new_tests_need_change, other.new_tests_need_change),
        };
        self.passed_before = both(self.passed_before, other.passed_before);
        // A percentage of one language says nothing about the whole project.
        (self.coverage, self.coverage_before) = (None, None);
        self.tools.extend(other.tools);
        self.failed.extend(other.failed);
        self.skipped.extend(other.skipped);
        self.lost.extend(other.lost);
        self.unsteady.extend(other.unsteady);
        self.unchecked.extend(other.unchecked);
        self.not_run.extend(other.not_run);
        self.branches.extend(other.branches);
        self.missed.extend(other.missed);
        self.risky.extend(other.risky);
        self.warnings.extend(other.warnings);
        self.passed += other.passed;
        self.new_tests += other.new_tests;
        self.lines += other.lines;
        self.lines_run += other.lines_run;
        self.faults += other.faults;
        self.caught += other.caught;
        self.faults_left_out += other.faults_left_out;
        self.seconds += other.seconds;
        self
    }

    /// Faults to show: one per line and few per file, as more are not read.
    pub fn shown_faults(&self) -> Vec<&Fault> {
        const PER_FILE: usize = 7;
        let mut shown: Vec<&Fault> = vec![];
        for f in &self.missed {
            let same_file = shown.iter().filter(|s| s.path == f.path);
            if same_file.clone().all(|s| s.line != f.line) && same_file.count() < PER_FILE {
                shown.push(f);
            }
        }
        shown
    }
}

/// How much to measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Only whether the tests pass.
    Tests,
    Full,
}

/// A check to make. The folders are throwaway copies.
pub struct Job<'a> {
    pub project: &'a str,
    /// The project with the change, and as it was before.
    pub new: &'a Path,
    pub old: &'a Path,
    pub exported: &'a Exported,
    pub depth: Depth,
    pub max_minutes: u32,
    pub max_faults: u32,
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum CheckError {
    #[error("there are no tests")]
    NoTests,
    /// Why nothing could be measured. Never a pass.
    #[error("{0}")]
    Impossible(String),
    #[error("stopped")]
    Stopped,
}

/// Runs and measures the tests of projects in one language. It runs code that an agent
/// wrote, so it must do so only where that code can reach nothing, or refuse.
pub trait Checker: Send + Sync {
    fn language(&self) -> &str;

    /// Whether it can check a project with these files.
    fn finds(&self, files: &[String]) -> bool;

    /// Whether it can measure this file. Others are reported as not measured.
    fn measures(&self, path: &str) -> bool;

    /// `stop` becomes true when nobody waits for the result any more.
    fn run(&self, job: &Job, stop: &dyn Fn() -> bool) -> Result<Measured, CheckError>;

    /// Run a program that the agent wrote, with the project in the folder `at` as its
    /// working folder, and return what it printed. Nothing it changes is kept. The folder
    /// that holds `at` may be written to.
    fn try_out(
        &self,
        _project: &str,
        _at: &Path,
        _program: &str,
        _stop: &dyn Fn() -> bool,
    ) -> Result<String, CheckError> {
        Err(CheckError::Impossible("programs cannot be run for this kind of project".into()))
    }

    /// Fetch what the project in the folder `at` needs to run its tests, and say what was
    /// done. The only step that uses the network. A person starts it, never an agent.
    fn prepare(&self, project: &str, at: &Path) -> Result<String, CheckError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Good,
    Weak,
    Failing,
    /// Never to be shown as a pass.
    NotChecked,
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Verdict::Good => "Good",
            Verdict::Weak => "Weak",
            Verdict::Failing => "Failing",
            Verdict::NotChecked => "Not checked",
        })
    }
}

/// Why the agent left something as it is, in its own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Explained {
    pub path: String,
    pub line: u32,
    pub why: String,
    /// The text of that line, as line numbers move.
    pub text: String,
}

/// A check of one commit. All texts may be a model's or a test's, so show them as plain
/// text. Characters that would not be seen are already spelt out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checked {
    /// What was checked, and what it was compared with.
    pub commit: String,
    pub base: String,
    pub verdict: Verdict,
    /// Whether work may be merged without it if nothing could be measured.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// Why it is not Good.
    pub reasons: Vec<String>,
    /// `None` if nothing could be measured.
    pub measured: Option<Measured>,
    /// Changed files that no checker can measure.
    pub unmeasured: Vec<String>,
    /// What a model made of changed code that no test runs.
    pub inspected: Vec<Inspected>,
    /// Code that should have been inspected and was not, and why.
    pub uninspected: Vec<Place>,
    pub uninspected_why: Option<String>,
    pub explained: Vec<Explained>,
    pub at: Timestamp,
}

impl Checked {
    /// Whether a person has to say twice that they want to merge this.
    pub fn needs_confirmation(&self) -> bool {
        self.verdict == Verdict::Failing
            || (self.verdict == Verdict::NotChecked && !self.optional)
            || self.inspected.iter().any(Inspected::is_alarming)
    }

    fn explains(&self, path: &str, first: u32, last: u32) -> bool {
        self.explained.iter().any(|e| e.path == path && (first..=last).contains(&e.line))
    }

    /// What the agent should do about it. `None` if nothing. A part of a larger card is
    /// only held to its tests passing.
    /// It should take up about `room` bytes at most.
    pub fn advice(&self, part: bool, min_lines: u32, room: usize) -> Option<String> {
        let mut todo = vec![];
        let Some(m) = &self.measured else {
            if part || !self.reasons.iter().any(|r| *r == CheckError::NoTests.to_string()) {
                return None;
            }
            return Some("- There are no tests. Add tests for your change.".into());
        };
        // Every failure gets its share, and some is left for what else there is to do.
        let share = room * 3 / 4 / m.failed.len().clamp(1, 5);
        for f in m.failed.iter().take(5) {
            let before = if f.before { " (it failed before your change too)" } else { "" };
            todo.push(format!("- The test {} fails{before}:\n{}", f.test, shorten(&f.why, share)));
        }
        if m.failed.len() > 5 {
            todo.push(format!("- {} more tests fail.", m.failed.len() - 5));
        }
        for t in m.lost.iter().take(10) {
            todo.push(format!("- The test {t} passed before and is now gone or skipped. Bring it back."));
        }
        if part {
            return (!todo.is_empty()).then(|| todo.join("\n"));
        }
        for t in m.unchecked.iter().take(10) {
            todo.push(format!("- The test {t} checks nothing, so it cannot fail. Check its result."));
        }
        let unneeded = |p: &Place| {
            self.inspected.iter().find(|i| i.place == *p && (i.needed == Needed::No || i.is_alarming()))
        };
        for p in m.not_run.iter().chain(&self.unmeasured_places()).take(10) {
            match unneeded(p) {
                _ if self.explains(&p.path, p.first, p.last) => {}
                Some(i) => todo.push(format!(
                    "- {p}: a second look found this code {}: {}. Remove it, or explain why it has to stay.",
                    if i.is_alarming() { "could do harm" } else { "not needed for the task" },
                    i.why.trim_end_matches('.')
                )),
                None if m.not_run.contains(p) && m.lines_run * 100 < m.lines * min_lines => {
                    todo.push(format!("- {p}: no test runs this. Test it, or remove it if it is not needed."))
                }
                None => {}
            }
        }
        for f in m.shown_faults() {
            if !self.explains(&f.path, f.line, f.line) {
                todo.push(format!(
                    "- {}:{}: no test fails if `{}` becomes `{}`. Add a test that does, or explain why it makes no difference.",
                    f.path, f.line, f.was, f.now
                ));
            }
        }
        (!todo.is_empty()).then(|| todo.join("\n"))
    }

    fn unmeasured_places(&self) -> Vec<Place> {
        let unmeasured = self.inspected.iter().filter(|i| self.unmeasured.contains(&i.place.path));
        unmeasured.map(|i| i.place.clone()).collect()
    }

    /// The numbers in one line.
    pub fn summary(&self) -> String {
        let mut out = self.verdict.to_string().to_lowercase();
        if let Some(m) = &self.measured {
            out += &format!("; tests {}/{}", m.passed, m.passed as usize + m.failed.len());
            if m.lines > 0 {
                out += &format!("; changed lines run {}/{}", m.lines_run, m.lines);
            }
            if m.faults > 0 {
                out += &format!("; faults caught {}/{}", m.caught, m.faults);
            }
        }
        out
    }
}

/// The verdict on what was measured, and what keeps it from being better. Fixed rules:
/// the same numbers always give the same answer.
pub fn judge(m: &Measured, explained: &[Explained], min_lines: u32) -> (Verdict, Vec<String>) {
    let some = |n: usize, one: &str, more: &str| format!("{n} {}", if n == 1 { one } else { more });
    let mut reasons = vec![];
    if !m.failed.is_empty() {
        reasons.push(some(m.failed.len(), "test fails", "tests fail"));
    }
    if !m.lost.is_empty() {
        reasons.push(some(m.lost.len(), "test that passed before is", "tests that passed before are") + " gone or skipped");
    }
    if !m.unsteady.is_empty() {
        reasons.push(some(m.unsteady.len(), "test does", "tests do") + " not come out the same twice");
    }
    if !reasons.is_empty() {
        return (Verdict::Failing, reasons);
    }
    if m.lines_run * 100 < m.lines * min_lines {
        reasons.push(format!(
            "tests run {} of {} changed lines, fewer than {min_lines}%",
            m.lines_run, m.lines
        ));
    }
    let left: BTreeSet<_> = m
        .missed
        .iter()
        .filter(|f| !explained.iter().any(|e| e.path == f.path && e.line == f.line))
        .map(|f| (&f.path, f.line))
        .collect();
    if !left.is_empty() {
        reasons.push(format!("no test notices a fault in {}", some(left.len(), "changed line", "changed lines")));
    }
    if m.faults_left_out > 0 && m.faults == 0 {
        reasons.push("there was no time to plant faults".into());
    }
    (if reasons.is_empty() { Verdict::Good } else { Verdict::Weak }, reasons)
}

/// Files that hold text for people, where there is nothing to run or inspect.
fn is_prose(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    ["md", "txt", "rst", "adoc", "png", "jpg", "jpeg", "gif", "svg", "pdf"]
        .iter()
        .any(|end| name.ends_with(&format!(".{end}")))
        // Read by tools, whatever the ending.
        && !name.starts_with("requirements") && !name.starts_with("cmakelists")
}

/// A folder that is removed when done with.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let path = std::env::temp_dir().join(format!("wyrtloom-check-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The ordinary files in a folder that the host wrote itself, as paths below it.
pub fn files_below(top: &Path) -> std::io::Result<Vec<String>> {
    let (mut files, mut folders) = (vec![], vec![top.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                files.extend(entry.path().strip_prefix(top).ok().and_then(|p| p.to_str()).map(String::from));
            }
        }
    }
    files.sort();
    Ok(files)
}

fn no_room(e: std::io::Error) -> WorkspaceError {
    WorkspaceError::Storage(format!("no room for a copy: {e}"))
}

/// Copy the ordinary files in `from` to the new folder `to`.
fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for file in files_below(from)? {
        let new = to.join(&file);
        if let Some(folder) = new.parent() {
            std::fs::create_dir_all(folder)?;
        }
        std::fs::copy(from.join(&file), new)?;
    }
    Ok(())
}

/// Those of `checkers` that can check a project with these files. All of them are used.
pub fn fitting<'a>(checkers: &'a [Arc<dyn Checker>], files: &[String]) -> Vec<&'a Arc<dyn Checker>> {
    checkers.iter().filter(|c| c.finds(files)).collect()
}

/// Changed files that are more than text for people.
fn changed_text(exported: &Exported) -> Vec<String> {
    let changed = exported.changed.iter().filter(|c| !c.gone && !is_prose(&c.path));
    changed.map(|c| c.path.clone()).collect()
}

/// What one checker found.
struct One {
    language: String,
    /// Whether work can be good without knowing this.
    matters: bool,
    found: Result<Measured, CheckError>,
}

/// One result for all languages of a project. If one that matters could not be checked,
/// this is never a pass.
fn combine(mut each: Vec<One>) -> Result<Measured, CheckError> {
    if each.len() == 1 {
        return each.remove(0).found;
    }
    if each.iter().any(|o| o.found == Err(CheckError::Stopped)) {
        return Err(CheckError::Stopped);
    }
    let is_bad = |m: &Measured| !(m.failed.is_empty() && m.lost.is_empty() && m.unsteady.is_empty());
    // That something fails is worth knowing, whatever else is not known.
    let fails = each.iter().any(|o| o.found.as_ref().is_ok_and(is_bad));
    let none = each.iter().all(|o| o.found.is_err());
    let (mut sum, mut open, mut notes) = (None::<Measured>, vec![], vec![]);
    for One { language, matters, found } in each {
        match found {
            Ok(m) => sum = Some(sum.map_or(m.clone(), |sum| sum.and(m))),
            Err(e) if (matters || none) && !fails => open.push((language, e)),
            Err(e) => notes.push(format!("{language} was not checked: {e}")),
        }
    }
    if none && open.is_empty() {
        return Err(CheckError::Impossible("there is no checker for this kind of project".into()));
    }
    if !open.is_empty() {
        if open.iter().all(|(_, e)| *e == CheckError::NoTests) {
            return Err(CheckError::NoTests);
        }
        let why: Vec<_> = open.into_iter().map(|(language, e)| format!("{language}: {e}")).collect();
        return Err(CheckError::Impossible(why.join("; ")));
    }
    let mut sum = sum.unwrap_or_default();
    sum.warnings.extend(notes);
    Ok(sum)
}

/// The checkers there are, and how to use them.
pub struct Checks {
    pub checkers: Vec<Arc<dyn Checker>>,
    pub max_minutes: u32,
    pub max_faults: u32,
    /// Percent of changed lines that tests must run.
    pub min_lines: u32,
    /// How often a check may return work to the agent.
    pub send_back: u32,
    /// Whether people said that work has to be checked.
    pub required: bool,
    /// One at a time, as each may use much of the machine.
    pub busy: Mutex<()>,
}

/// What [`Checks::measure`] found.
pub struct Outcome {
    pub exported: Exported,
    pub measured: Result<Measured, CheckError>,
    pub unmeasured: Vec<String>,
}

impl Checks {
    /// Check what is on `branch` now. Inspecting what no test runs is left to the caller.
    pub fn measure(
        &self,
        workspace: &dyn Workspace,
        branch: &Branch,
        depth: Depth,
        stop: &dyn Fn() -> bool,
    ) -> Result<Outcome, WorkspaceError> {
        let scratch = Scratch::new().map_err(no_room)?;
        let (new, old) = (scratch.0.join("new"), scratch.0.join("old"));
        let exported = workspace.export(branch, &new, &old)?;
        let changed = || exported.changed.iter().map(|c| &c.path);
        let fitting = fitting(&self.checkers, &exported.files);
        let found = match self.alone(stop) {
            Ok(_busy) => self.run_each(&fitting, &branch.project, &scratch.0, &exported, depth, stop)?,
            Err(e) => fitting.iter().map(|_| Err(e.clone())).collect(),
        };
        let seen = |path: &str| found.iter().zip(&fitting).any(|(f, c)| f.is_ok() && c.measures(path));
        let unmeasured: Vec<_> = exported
            .changed
            .iter()
            .filter(|c| !c.gone && !is_prose(&c.path) && !seen(&c.path))
            .map(|c| c.path.clone())
            .collect();
        let with = |(found, c): (_, &&Arc<dyn Checker>)| One {
            language: c.language().into(),
            matters: changed().any(|p| c.measures(p)),
            found,
        };
        let measured = combine(found.into_iter().zip(&fitting).map(with).collect()).map(|m| {
            let mut m = clean(&m);
            // Kept with the card, and nobody reads more.
            m.failed.iter_mut().skip(20).for_each(|f| f.why.clear());
            m
        });
        // Without a result, nothing was.
        let unmeasured = if measured.is_ok() { unmeasured } else { changed_text(&exported) };
        Ok(Outcome { measured, unmeasured, exported })
    }

    /// What each of `checkers` finds, on a copy of its own: they run what an agent wrote,
    /// and one must not see what another left behind. The folders are in `room`.
    fn run_each(
        &self,
        checkers: &[&Arc<dyn Checker>],
        project: &str,
        room: &Path,
        exported: &Exported,
        depth: Depth,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<Result<Measured, CheckError>>, WorkspaceError> {
        let began = Instant::now();
        let count = checkers.len() as u32;
        let mut found = vec![];
        for (n, checker) in checkers.iter().enumerate() {
            let mut room = room.to_path_buf();
            if count > 1 {
                let own = room.join(n.to_string());
                for side in ["new", "old"] {
                    copy(&room.join(side), &own.join(side)).map_err(no_room)?;
                }
                room = own;
            }
            // Together they have the time and the faults that one would have.
            let used = u32::try_from(began.elapsed().as_secs() / 60).unwrap_or(u32::MAX);
            let left = self.max_minutes.saturating_sub(used) / (count - n as u32);
            let job = Job {
                project,
                new: &room.join("new"),
                old: &room.join("old"),
                exported,
                depth,
                max_minutes: left.max(1),
                max_faults: self.max_faults.div_ceil(count),
            };
            found.push(checker.run(&job, stop));
        }
        Ok(found)
    }

    /// Run a program of the agent with the files on `branch` as they are now. `language` is
    /// only needed if the project has several.
    pub fn try_out(
        &self,
        workspace: &dyn Workspace,
        branch: &Branch,
        program: &str,
        language: Option<&str>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Result<String, CheckError>, WorkspaceError> {
        let scratch = Scratch::new().map_err(no_room)?;
        let new = scratch.0.join("new");
        let exported = workspace.export(branch, &new, &scratch.0.join("old"))?;
        let fitting = fitting(&self.checkers, &exported.files);
        let named = |c: &&&Arc<dyn Checker>| language.is_some_and(|l| l.eq_ignore_ascii_case(c.language()));
        let checker = match fitting[..] {
            [] => return Ok(Err(CheckError::Impossible("programs cannot be run for this kind of project".into()))),
            [only] => only,
            _ => match fitting.iter().find(named) {
                Some(checker) => checker,
                None => {
                    let names: Vec<_> = fitting.iter().map(|c| c.language()).collect();
                    let why = format!("this project has several languages; add \"language\" with one of: {}", names.join(", "));
                    return Ok(Err(CheckError::Impossible(why)));
                }
            },
        };
        let printed = self.alone(stop).and_then(|_busy| checker.try_out(&branch.project, &new, program, stop));
        Ok(printed.map(|text| mark_invisible(&text)))
    }

    /// Run the tests of a project with all merged work.
    pub fn merged(
        &self,
        workspace: &dyn Workspace,
        project: &str,
        stop: &dyn Fn() -> bool,
    ) -> Result<Result<Measured, CheckError>, WorkspaceError> {
        let scratch = Scratch::new().map_err(no_room)?;
        let (new, old) = (scratch.0.join("new"), scratch.0.join("old"));
        workspace.export_merged(project, &new)?;
        // Compared with nothing, as it is not about a change.
        std::fs::create_dir(&old).map_err(no_room)?;
        let files = files_below(&new).map_err(no_room)?;
        let exported = Exported { commit: String::new(), base: String::new(), files, changed: vec![] };
        let fitting = fitting(&self.checkers, &exported.files);
        let found = match self.alone(stop) {
            Ok(_busy) => self.run_each(&fitting, project, &scratch.0, &exported, Depth::Tests, stop)?,
            Err(e) => return Ok(Err(e)),
        };
        let each = found.into_iter().zip(&fitting).map(|(found, c)| One {
            language: c.language().into(),
            // A few scripts without tests beside a program that has them are no trouble.
            matters: found != Err(CheckError::NoTests),
            found,
        });
        Ok(combine(each.collect()).map(|m| clean(&m)))
    }

    fn alone(&self, stop: &dyn Fn() -> bool) -> Result<std::sync::MutexGuard<'_, ()>, CheckError> {
        loop {
            match self.busy.try_lock() {
                Ok(guard) => return Ok(guard),
                // It guards no data.
                Err(TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(TryLockError::WouldBlock) if stop() => return Err(CheckError::Stopped),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }
}

/// `text` without its middle if it takes up more than `most` bytes. How a failure began
/// and what came of it are at its ends.
pub(crate) fn shorten(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.into();
    }
    let (mut first, mut last) = (most / 3, text.len() - (most - most / 3));
    while !text.is_char_boundary(first) {
        first -= 1;
    }
    while !text.is_char_boundary(last) {
        last += 1;
    }
    format!("{}\n[... the middle is left out ...]\n{}", &text[..first], &text[last..])
}

/// `value` with every text in it fit to show: no unseen characters, and not too long.
pub(crate) fn clean<T: Serialize + for<'a> Deserialize<'a> + Clone>(value: &T) -> T {
    // As much as a checker may say about one failing test, with room to spare.
    const MAX_TEXT: usize = 4000;
    const MAX_ITEMS: usize = 500;
    fn walk(v: &mut Value) {
        match v {
            Value::String(s) => *s = mark_invisible(&s.chars().take(MAX_TEXT).collect::<String>()),
            Value::Array(items) => {
                items.truncate(MAX_ITEMS);
                items.iter_mut().for_each(walk)
            }
            Value::Object(fields) => fields.values_mut().for_each(walk),
            _ => {}
        }
    }
    let Ok(mut json) = serde_json::to_value(value) else { return value.clone() };
    walk(&mut json);
    serde_json::from_value(json).unwrap_or_else(|_| value.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::Danger;

    fn fault(line: u32) -> Fault {
        Fault { path: "a.py".into(), line, was: "x > 1".into(), now: "x >= 1".into() }
    }

    fn place(first: u32, last: u32) -> Place {
        Place { path: "a.py".into(), first, last }
    }

    fn solid() -> Measured {
        Measured { passed: 3, lines: 10, lines_run: 10, faults: 4, caught: 4, ..Default::default() }
    }

    fn checked(m: Measured) -> Checked {
        let (verdict, reasons) = judge(&m, &[], 90);
        Checked {
            optional: false,
            commit: "c".into(),
            base: "b".into(),
            verdict,
            reasons,
            measured: Some(m),
            unmeasured: vec![],
            inspected: vec![],
            uninspected: vec![],
            uninspected_why: None,
            explained: vec![],
            at: Timestamp::now(),
        }
    }

    #[test]
    fn verdicts_follow_fixed_rules() {
        let is = |m: &Measured, v: Verdict| assert_eq!(judge(m, &[], 90).0, v, "{m:?}");
        is(&solid(), Verdict::Good);
        is(&Measured { lines_run: 9, ..solid() }, Verdict::Good);
        is(&Measured { lines_run: 8, ..solid() }, Verdict::Weak);
        is(&Measured { caught: 3, missed: vec![fault(1)], ..solid() }, Verdict::Weak);
        is(&Measured { faults: 0, caught: 0, faults_left_out: 4, ..solid() }, Verdict::Weak);
        // Nothing to test in the change.
        is(&Measured { passed: 1, ..Default::default() }, Verdict::Good);
        for bad in [
            Measured { failed: vec![Failure { test: "t".into(), why: "w".into(), before: true }], ..solid() },
            Measured { lost: vec!["t".into()], ..solid() },
            Measured { unsteady: vec!["t".into()], ..solid() },
        ] {
            is(&bad, Verdict::Failing);
        }
    }

    #[test]
    fn an_explained_fault_no_longer_counts_but_one_elsewhere_does() {
        let m = Measured { caught: 2, missed: vec![fault(1), fault(1), fault(2)], ..solid() };
        let why = |line| Explained { path: "a.py".into(), line, why: "w".into(), text: "".into() };
        assert_eq!(judge(&m, &[why(1)], 90).0, Verdict::Weak);
        assert_eq!(judge(&m, &[why(1), why(2)], 90).0, Verdict::Good);
    }

    #[test]
    fn few_faults_are_shown_and_one_per_line() {
        let missed = (0..20).map(|n| fault(n / 2)).collect();
        assert_eq!(Measured { missed, ..solid() }.shown_faults().len(), 7);
    }

    #[test]
    fn advice_names_what_to_do() {
        assert_eq!(checked(solid()).advice(false, 90, 9000), None);
        let mut c = checked(Measured {
            lines_run: 5,
            not_run: vec![place(3, 5), place(8, 8)],
            missed: vec![fault(2)],
            unchecked: vec!["t.py::test_x".into()],
            ..solid()
        });
        c.inspected = vec![Inspected {
            place: place(8, 8),
            does: "d".into(),
            needed: Needed::No,
            danger: Danger::None,
            why: "nobody asked for it.".into(),
        }];
        let text = c.advice(false, 90, 9000).unwrap();
        assert!(text.contains("a.py:3-5: no test runs this"), "{text}");
        assert!(text.contains("a.py:8: a second look found this code not needed for the task: nobody asked for it. Remove"), "{text}");
        assert!(text.contains("a.py:2: no test fails if `x > 1` becomes `x >= 1`") && text.contains("test_x checks nothing"));
        assert_eq!(c.advice(true, 90, 9000), None, "a part only has to pass its tests");
        // Once explained, it is not asked for again.
        c.explained = vec![Explained { path: "a.py".into(), line: 8, why: "w".into(), text: "".into() }];
        assert!(!c.advice(false, 90, 9000).unwrap().contains("a.py:8"));
    }

    #[test]
    fn every_failure_gets_a_share_of_the_room() {
        let failure = |n: u32| Failure { test: format!("t{n}"), why: format!("start{n} {} end{n}", "ä".repeat(3000)), before: false };
        let m = Measured { failed: (0..7).map(failure).collect(), ..solid() };
        let text = checked(m).advice(false, 90, 4000).unwrap();
        assert!(text.len() < 4000, "{}", text.len());
        for n in 0..5 {
            assert!(text.contains(&format!("start{n} ")) && text.contains(&format!(" end{n}")), "{text}");
        }
        assert!(text.contains("2 more tests fail"));
        assert_eq!(shorten("short", 5), "short");
    }

    #[test]
    fn harmful_code_failing_and_unchecked_work_need_a_second_yes() {
        let mut c = checked(solid());
        assert!(!c.needs_confirmation());
        c.verdict = Verdict::Weak;
        assert!(!c.needs_confirmation());
        c.inspected = vec![Inspected {
            place: place(1, 1),
            does: "d".into(),
            needed: Needed::Yes,
            danger: Danger::Clear,
            why: "w".into(),
        }];
        assert!(c.needs_confirmation());
        for (needed, danger, stops) in [
            (Needed::No, Danger::Possible, true),
            (Needed::Yes, Danger::Possible, false),
            (Needed::No, Danger::None, false),
        ] {
            c.inspected[0].needed = needed;
            c.inspected[0].danger = danger;
            assert_eq!(c.needs_confirmation(), stops, "{needed:?} {danger:?}");
        }
        c.inspected.clear();
        for verdict in [Verdict::Failing, Verdict::NotChecked] {
            assert!(Checked { verdict, ..c.clone() }.needs_confirmation());
        }
        assert!(Checked { verdict: Verdict::Failing, optional: true, ..c.clone() }.needs_confirmation());
        assert!(!Checked { verdict: Verdict::NotChecked, optional: true, ..c }.needs_confirmation());
    }

    #[test]
    fn texts_are_made_fit_to_show() {
        let m = Measured { lost: vec!["a\u{202E}b".into(), "x".repeat(9000)], ..solid() };
        let m = clean(&m);
        assert_eq!(m.lost[0], "a⟨U+202E⟩b");
        assert_eq!(m.lost[1].len(), 4000);
    }

    #[test]
    fn text_for_people_is_not_inspected() {
        assert!(is_prose("docs/A.MD") && is_prose("x/logo.svg"));
        assert!(!is_prose("run.sh") && !is_prose("test") && !is_prose("requirements.txt") && !is_prose(".github/ci.yml"));
    }

    #[test]
    fn results_of_several_languages_are_added_up_and_gaps_are_no_pass() {
        let one = |language: &str, matters, found| One { language: language.into(), matters, found };
        let impossible = || Err(CheckError::Impossible("no tools".into()));
        let failing = || Measured { failed: vec![Failure { test: "t".into(), why: "w".into(), before: false }], ..solid() };
        let a = Measured { new_tests: 2, new_tests_need_change: Some(1), coverage: Some(90), missed: vec![fault(1)], ..solid() };

        let sum = combine(vec![one("A", true, Ok(a.clone())), one("B", false, Ok(solid()))]).unwrap();
        assert_eq!((sum.passed, sum.lines, sum.faults, sum.missed.len()), (6, 20, 8, 1));
        assert_eq!((sum.new_tests_need_change, sum.coverage), (Some(1), None));
        // One alone is left as it is.
        assert_eq!(combine(vec![one("A", true, Ok(a.clone()))]), Ok(a));
        assert_eq!(combine(vec![one("A", false, Err(CheckError::NoTests))]), Err(CheckError::NoTests));

        // Not knowing about files that changed is never good.
        let why = combine(vec![one("A", true, Ok(solid())), one("B", true, impossible())]);
        assert_eq!(why, Err(CheckError::Impossible("B: no tools".into())));
        assert_eq!(combine(vec![one("A", false, Ok(solid())), one("B", true, Err(CheckError::NoTests))]), Err(CheckError::NoTests));
        // Elsewhere it is only said.
        let sum = combine(vec![one("A", true, Ok(solid())), one("B", false, impossible())]).unwrap();
        assert_eq!(sum.warnings, ["B was not checked: no tools"]);
        // A failure is not hidden by it.
        let sum = combine(vec![one("A", true, impossible()), one("B", false, Ok(failing()))]).unwrap();
        assert_eq!((sum.failed.len(), sum.warnings.len()), (1, 1));
        assert!(combine(vec![one("A", false, impossible()), one("B", false, impossible())]).is_err());
        assert!(combine(vec![]).is_err());
        assert_eq!(combine(vec![one("A", true, Ok(solid())), one("B", false, Err(CheckError::Stopped))]), Err(CheckError::Stopped));
    }
}
