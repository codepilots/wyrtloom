//! What every [`Workspace`] must do, as tests for the plugins to run.

use crate::workspace::{Branch, FileWrite, Workspace, WorkspaceError};
use uuid::Uuid;

/// A workspace with one project "p" that holds `src/a` ("one\n"), `src/b` ("two\n") and
/// `notes` ("n\n").
pub struct Rig<'a> {
    pub workspace: &'a dyn Workspace,
    /// Writes a file as the person whose project it is, so that new cards see it.
    pub edit: &'a dyn Fn(&str, &str),
    /// A folder for copies.
    pub room: &'a std::path::Path,
}

pub fn card() -> Branch {
    Branch { project: "p".into(), card: Uuid::new_v4(), parent: None }
}

fn part_of(whole: &Branch) -> Branch {
    Branch { parent: Some(whole.card), ..card() }
}

pub fn write(path: &str, text: &str) -> FileWrite {
    FileWrite { path: path.into(), content: Some(text.into()) }
}

fn gone(path: &str) -> FileWrite {
    FileWrite { path: path.into(), content: None }
}

fn paths(list: &[&str]) -> Vec<String> {
    list.iter().map(|p| p.to_string()).collect()
}

impl Rig<'_> {
    fn started(&self, branch: &Branch, writes: &[FileWrite]) -> String {
        self.workspace.open(branch, true).unwrap();
        self.workspace.commit(branch, writes, "change\n").unwrap();
        self.workspace.changes(branch).unwrap().expect("something changed").commit
    }

    /// A file in the merged work.
    fn merged(&self, path: &str) -> Option<String> {
        let to = self.room.join(Uuid::new_v4().to_string());
        self.workspace.export_merged("p", &to).unwrap();
        std::fs::read_to_string(to.join(path)).ok()
    }

    fn text(&self, branch: &Branch, path: &str) -> Option<String> {
        self.workspace.text(branch, path).unwrap()
    }
}

/// Run it all. Each part starts from what the one before left.
pub fn check(rig: &Rig) {
    work_is_kept_apart_until_it_is_merged(rig);
    conflicts_merge_nothing(rig);
    only_what_was_shown_is_merged(rig);
    going_on_and_starting_over(rig);
    parts_go_into_their_card(rig);
    a_persons_own_changes_are_followed(rig);
    reading_listing_and_searching(rig);
    files_of_the_host_join_a_merge(rig);
    copies_show_before_and_after(rig);
    steps_in_between_are_not_merged(rig);
}

fn work_is_kept_apart_until_it_is_merged(rig: &Rig) {
    let w = rig.workspace;
    let (one, two) = (card(), card());
    let first = rig.started(&one, &[write("src/a", "ONE\n"), write("src/deep/new", "new\n")]);
    let second = rig.started(&two, &[write("src/b", "TWO\n"), gone("notes")]);
    let changes = w.changes(&one).unwrap().unwrap();
    assert_eq!(changes.files, ["src/a", "src/deep/new"]);
    assert!(changes.diff.contains("-one\n+ONE\n") && !changes.truncated, "{}", changes.diff);
    assert!(changes.diff.contains("--- a/src/a") && changes.diff.contains("+++ b/src/deep/new"), "{}", changes.diff);
    assert_eq!((rig.merged("src/a").as_deref(), rig.text(&two, "src/a").as_deref()), (Some("one\n"), Some("one\n")));

    w.merge(&one, &first, "m\n").unwrap();
    w.merge(&two, &second, "m\n").unwrap();
    // As after a crash between merging and recording it.
    w.merge(&one, &first, "m\n").unwrap();
    assert_eq!((rig.merged("src/a").as_deref(), rig.merged("src/b").as_deref()), (Some("ONE\n"), Some("TWO\n")));
    assert_eq!((rig.merged("src/deep/new").as_deref(), rig.merged("notes")), (Some("new\n"), None));
}

fn conflicts_merge_nothing(rig: &Rig) {
    let w = rig.workspace;
    let (one, two) = (card(), card());
    let first = rig.started(&one, &[write("src/a", "1\n")]);
    let second = rig.started(&two, &[write("src/a", "2\n"), write("src/b", "2\n")]);
    w.merge(&one, &first, "m\n").unwrap();
    assert_eq!(w.merge(&two, &second, "m\n"), Err(WorkspaceError::Conflict("src/a".into())));
    assert_eq!((rig.merged("src/a").as_deref(), rig.merged("src/b").as_deref()), (Some("1\n"), Some("TWO\n")));
}

fn only_what_was_shown_is_merged(rig: &Rig) {
    let w = rig.workspace;
    let one = card();
    let shown = rig.started(&one, &[write("src/a", "shown\n")]);
    w.commit(&one, &[write("src/a", "not shown\n")], "more\n").unwrap();
    assert_eq!(w.merge(&one, &shown, "m\n"), Err(WorkspaceError::Moved));
    assert_eq!(w.merge(&one, &"a".repeat(shown.len()), "m\n"), Err(WorkspaceError::Moved));
    for bad in ["--help", "", "../../x"] {
        assert!(w.merge(&one, bad, "m\n").is_err(), "{bad}");
    }
}

fn going_on_and_starting_over(rig: &Rig) {
    let w = rig.workspace;
    let one = card();
    rig.started(&one, &[write("src/a", "mine\n")]);
    w.open(&one, false).unwrap();
    assert!(w.changes(&one).unwrap().is_some());
    w.open(&one, true).unwrap();
    assert!(w.changes(&one).unwrap().is_none());
    // With nothing to keep, going on starts from what is there now.
    (rig.edit)("mine", "newer\n");
    w.open(&one, false).unwrap();
    assert_eq!(rig.text(&one, "mine").as_deref(), Some("newer\n"));
    // Writing what is there already is no change either.
    w.commit(&one, &[write("mine", "newer\n")], "same\n").unwrap();
    assert!(w.changes(&one).unwrap().is_none());
}

fn parts_go_into_their_card(rig: &Rig) {
    let w = rig.workspace;
    let whole = card();
    rig.started(&whole, &[write("src/a", "whole\n")]);
    let (one, two) = (part_of(&whole), part_of(&whole));
    let first = rig.started(&one, &[write("src/b", "part\n")]);
    let second = rig.started(&two, &[write("src/c", "part\n")]);
    assert_eq!(rig.text(&one, "src/a").as_deref(), Some("whole\n"));
    assert_eq!(w.changes(&one).unwrap().unwrap().files, ["src/b"], "only its own changes");
    w.merge(&one, &first, "m\n").unwrap();
    w.merge(&two, &second, "m\n").unwrap();
    let all = w.changes(&whole).unwrap().unwrap();
    assert_eq!(all.files, ["src/a", "src/b", "src/c"]);
    assert_eq!(rig.merged("src/b").as_deref(), Some("TWO\n"), "not merged for real yet");
    w.merge(&whole, &all.commit, "m\n").unwrap();
    assert_eq!(rig.merged("src/b").as_deref(), Some("part\n"));
}

fn a_persons_own_changes_are_followed(rig: &Rig) {
    let w = rig.workspace;
    (rig.edit)("by-hand", "1\n");
    let one = card();
    w.open(&one, true).unwrap();
    assert_eq!((rig.text(&one, "by-hand").as_deref(), rig.text(&one, "src/b").as_deref()), (Some("1\n"), Some("part\n")));
    // Work that is under way is left as it is.
    w.commit(&one, &[write("src/c", "c\n")], "c\n").unwrap();
    (rig.edit)("by-hand", "2\n");
    w.open(&one, false).unwrap();
    assert_eq!(rig.text(&one, "by-hand").as_deref(), Some("1\n"));
    // A clash is named, and nothing starts from half of it.
    let two = card();
    let commit = rig.started(&two, &[write("by-hand", "agent\n")]);
    w.merge(&two, &commit, "m\n").unwrap();
    (rig.edit)("by-hand", "3\n");
    let why = w.open(&card(), true).unwrap_err().to_string();
    assert!(why.contains("by-hand"), "{why}");
    // Once both say the same there is none.
    (rig.edit)("by-hand", "agent\n");
    w.open(&card(), true).unwrap();
}

fn reading_listing_and_searching(rig: &Rig) {
    let w = rig.workspace;
    let one = card();
    let many: Vec<_> = (0..21).map(|i| write(&format!("many/{i}"), "x")).collect();
    let big = [write("big", &"x".repeat(64 * 1024 + 1)), write("find/c", "Say Hello\nx\nhello (again)*\n"), write("find2", "hello\n")];
    rig.started(&one, &[&many[..], &big].concat());
    let refused = |got: Result<(), WorkspaceError>| matches!(got, Err(WorkspaceError::Refused(_)));
    for bad in ["many", "big"] {
        assert!(refused(w.read(&one, &paths(&[bad])).map(drop)), "{bad}");
    }
    let read = w.read(&one, &paths(&["find", "none"])).unwrap();
    let read: Vec<_> = read.iter().map(|f| (f.path.as_str(), f.content.is_some())).collect();
    assert_eq!(read, [("find/c", true), ("none", false)]);

    let listed: Vec<_> = w.list(&one, &paths(&["find", "none"])).unwrap().into_iter().map(|f| (f.path, f.size)).collect();
    assert_eq!(listed, [("find/c".to_string(), 27)]);
    let found = |p: &[&str], text: &str| -> Vec<_> {
        w.search(&one, &paths(p), text).unwrap().into_iter().map(|f| (f.path, f.line)).collect()
    };
    let here = [("find/c".to_string(), 1), ("find/c".to_string(), 3)];
    assert_eq!(found(&["find"], "hello"), here);
    assert_eq!(found(&["find"], "(AGAIN)*"), here[1..], "not a pattern");
    assert_eq!(found(&["."], "hello").len(), 3);
    assert!(found(&["find"], "nowhere").is_empty() && found(&[], "hello").is_empty());
    for bad in ["", " ", "a\nb", "a\0b"] {
        assert!(refused(w.search(&one, &paths(&["."]), bad).map(drop)), "{bad:?}");
    }
    assert_eq!((rig.text(&one, "find/c").is_some(), rig.text(&one, "find/none")), (true, None));
    for bad in [".", "find"] {
        assert!(refused(w.text(&one, bad).map(drop)), "{bad}");
    }
    for bad in ["find/c/x", "find", "../x", ".git/config", "/etc/x", "a//b"] {
        assert!(w.commit(&one, &[write(bad, "x")], "m\n").is_err(), "{bad}");
    }
    assert!(refused(w.commit(&one, &[write("n", "x"), write("n/x", "x")], "m\n")));
}

fn files_of_the_host_join_a_merge(rig: &Rig) {
    let w = rig.workspace;
    let seen = std::cell::RefCell::new(vec![]);
    let merge = |branch: &Branch, commit: &str, path: &str| {
        w.merge_with(branch, commit, "m\n", &|read, moved| {
            seen.borrow_mut().push((read(path), moved));
            vec![write(path, &format!("{}+", read(path).unwrap_or_default()))]
        })
        .unwrap()
    };
    let (one, two) = (card(), card());
    let first = rig.started(&one, &[write("src/a", "A\n")]);
    let second = rig.started(&two, &[write("src/b", "B\n")]);
    merge(&one, &first, "docs/r");
    merge(&two, &second, "docs/r");
    // Again does nothing.
    merge(&two, &second, "docs/r");
    assert_eq!(*seen.borrow(), [(None, false), (Some("+".into()), true)]);
    assert_eq!((rig.merged("docs/r").as_deref(), rig.merged("src/a").as_deref()), (Some("++"), Some("A\n")));
    // Nothing can be below a file. The card is merged all the same.
    let three = card();
    let third = rig.started(&three, &[write("src/a", "AA\n")]);
    merge(&three, &third, "by-hand/r");
    assert_eq!((rig.merged("src/a").as_deref(), rig.merged("by-hand").as_deref()), (Some("AA\n"), Some("agent\n")));
}

fn copies_show_before_and_after(rig: &Rig) {
    let w = rig.workspace;
    (rig.edit)("lines", "one\n");
    let one = card();
    let commit = rig.started(&one, &[write("lines", "zero\none\ntwo\n"), write("new", "1\n2\n"), gone("by-hand")]);
    let (new, old) = (rig.room.join("new"), rig.room.join("old"));
    let got = w.export(&one, &new, &old).unwrap();
    assert_eq!(got.commit, commit);
    let read = |at: &std::path::Path, path: &str| std::fs::read_to_string(at.join(path)).ok();
    assert_eq!((read(&new, "lines").as_deref(), read(&old, "lines").as_deref()), (Some("zero\none\ntwo\n"), Some("one\n")));
    assert!(read(&old, "by-hand").is_some() && read(&new, "by-hand").is_none() && read(&new, "src/a").is_some());
    let changed: Vec<_> = got.changed.iter().map(|c| (c.path.as_str(), c.lines.clone(), c.gone)).collect();
    assert_eq!(changed, [("by-hand", vec![], true), ("lines", vec![(1, 1), (3, 3)], false), ("new", vec![(1, 2)], false)]);
    assert!(got.files.contains(&"new".to_string()) && !got.files.contains(&"by-hand".to_string()));
    assert!(w.export_merged("other", &rig.room.join("x")).is_err());
    assert_eq!(w.open(&Branch { project: "other".into(), ..card() }, true), Err(WorkspaceError::NoProject("other".into())));
}

/// Where they would be found is the plugin's to test.
fn steps_in_between_are_not_merged(rig: &Rig) {
    let w = rig.workspace;
    let one = card();
    rig.started(&one, &[write("src/a", "s3cret\n")]);
    w.commit(&one, &[write("src/a", "clean\n")], "c").unwrap();
    let before = w.changes(&one).unwrap().unwrap();
    w.gather(&one, "all").unwrap();
    let after = w.changes(&one).unwrap().unwrap();
    assert_eq!((&before.diff, &before.files), (&after.diff, &after.files));
    w.gather(&one, "all").unwrap();
    assert_eq!(w.changes(&one).unwrap().unwrap().commit, after.commit, "once is enough");
    w.merge(&one, &after.commit, "m").unwrap();
    assert_eq!(rig.merged("src/a").as_deref(), Some("clean\n"));
}
