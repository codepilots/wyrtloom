//! The record of checks that is kept in the project itself. See `docs/checks.md`.
//!
//! Only the host writes it, in the commit that merges a card. Everything in it that a
//! model or a test could have written is escaped, as the file may be shown as a page.

use crate::check::{Checked, Verdict};
use crate::inspect::{Danger, Needed};
use crate::security::{SecurityModule, Stamp};
use crate::workspace::{covers, FileWrite};
use serde_json::json;

pub const REPORT: &str = "docs/test-report.md";
pub const REPORT_JSON: &str = "docs/test-report.json";

const TITLE: &str = "# Test report\n\nWritten by Wyrtloom. Do not edit: changes are replaced at the next merge.\n";
const HISTORY: &str = "## All checks\n\n| Date | Card | Verdict | Tests | Changed lines run | Faults caught | Coverage |\n|---|---|---|---|---|---|---|\n";
const STAMP: &str = "\nStamp: ";
/// Most earlier checks that are kept. Git has the rest.
const MAX_ROWS: usize = 200;

/// Whether `path` is one of the files that only the host writes, or a folder in their way.
pub fn is_reserved(path: &str) -> bool {
    let path = path.to_lowercase();
    [REPORT, REPORT_JSON].iter().any(|r| covers(r, &path))
}

/// Writes the record and stamps it, so that a later change to it can be noticed.
pub struct Recorder {
    /// With a key that outlives the process, or no old stamp could be checked.
    pub security: SecurityModule,
    /// Whether to name the person who merged. The project may be public.
    pub names: bool,
}

/// What is being merged.
pub struct Merging<'a> {
    pub project: &'a str,
    pub card: &'a str,
    pub title: &'a str,
    pub by: &'a str,
    /// Whether other work was merged since the check, so that the result as a whole was
    /// not checked.
    pub moved: bool,
}

/// Text in a place where Markdown would read it.
fn plain(text: &str) -> String {
    let mut out = String::new();
    for c in text.split_whitespace().collect::<Vec<_>>().join(" ").chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '&' => out.push_str("&amp;"),
            // An address would otherwise become a link in some viewers.
            '/' if out.ends_with(":/") => out.push_str("&#47;"),
            '@' => out.push_str("&#64;"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '|' | '#' | '>' | '!' | '~' | '$' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

fn percent(p: Option<u32>) -> String {
    p.map_or("—".into(), |p| format!("{p}%"))
}

impl Recorder {
    fn stamp(&self, report: &str, json: &str) -> String {
        let Stamp(mac) = self.security.stamp(&stamped(report, json));
        mac.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Whether the two files are as this installation wrote them.
    pub fn is_unchanged(&self, report: &str, json: Option<&str>) -> bool {
        let Some((body, stamp)) = report.rsplit_once(STAMP) else { return false };
        let stamp = stamp.trim();
        let mut mac = [0u8; 32];
        if stamp.len() != 64 || !stamp.is_ascii() {
            return false;
        }
        for (i, byte) in mac.iter_mut().enumerate() {
            let Ok(b) = u8::from_str_radix(&stamp[2 * i..2 * i + 2], 16) else { return false };
            *byte = b;
        }
        self.security.is_valid(&Stamp(mac), &stamped(body, json.unwrap_or_default()))
    }

    /// The files to add to the merge. None if someone else's file has the name.
    /// `read` gives what the project has now.
    pub fn files(
        &self,
        checked: &Checked,
        merging: &Merging,
        read: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<FileWrite> {
        let (old, old_json) = (read(REPORT), read(REPORT_JSON));
        if old.as_ref().is_some_and(|o| !o.starts_with(TITLE)) || (old.is_none() && old_json.is_some()) {
            return vec![];
        }
        let date = checked.at.0.format("%Y-%m-%d %H:%M UTC").to_string();
        let mut rows = vec![row(checked, merging, &date)];
        if let Some(old) = &old {
            if !self.is_unchanged(old, old_json.as_deref()) {
                rows.push(format!("| {date} | *The rows below were changed outside Wyrtloom* | | | | | |"));
            }
            let earlier = old.split_once(HISTORY).map_or("", |(_, rows)| rows);
            rows.extend(earlier.lines().take_while(|l| l.starts_with("| ")).take(MAX_ROWS).map(String::from));
        }
        let json = statement(checked, merging);
        let body = format!("{TITLE}\n{}\n{HISTORY}{}\n", self.latest(checked, merging, &date), rows.join("\n"));
        let stamp = self.stamp(&body, json.as_deref().unwrap_or_default());
        let mut files = vec![FileWrite { path: REPORT.into(), content: Some(format!("{body}{STAMP}{stamp}\n")) }];
        if json.is_some() || old_json.is_some() {
            files.push(FileWrite { path: REPORT_JSON.into(), content: json });
        }
        files
    }

    fn latest(&self, c: &Checked, merging: &Merging, date: &str) -> String {
        let mut out = format!(
            "## Latest: {} — {}\n\nCard {}, commit {}, {date}\n",
            plain(merging.title),
            c.verdict,
            merging.card,
            &c.commit[..c.commit.len().min(12)]
        );
        let mut list = |title: &str, items: Vec<String>| {
            if !items.is_empty() {
                out += &format!("\n**{title}**\n\n");
                items.iter().for_each(|i| out += &format!("- {i}\n"));
            }
        };
        list("Why", c.reasons.iter().map(|r| plain(r)).collect());
        if merging.moved {
            list("Note", vec!["Other work was merged after this check, so the result of both together was not checked.".into()]);
        }
        if let Some(m) = &c.measured {
            let mut table = String::from("\n| | Result | Before |\n|---|---|---|\n");
            let before = m.passed_before.map_or(String::new(), |p| format!("{p} passed"));
            table += &format!(
                "| Tests | {} passed, {} failed, {} skipped | {before} |\n",
                m.passed, m.failed.len(), m.skipped.len()
            );
            table += &format!("| Changed lines run | {} of {} | |\n", m.lines_run, m.lines);
            let left = if m.faults_left_out > 0 { format!(", {} not tried", m.faults_left_out) } else { String::new() };
            table += &format!("| Planted faults caught | {} of {}{left} | |\n", m.caught, m.faults);
            if let Some(n) = m.new_tests_need_change {
                table += &format!("| New tests that fail without the change | {n} of {} | |\n", m.new_tests);
            }
            table += &format!("| Coverage of the project | {} | {} |\n", percent(m.coverage), percent(m.coverage_before));
            out += &table;
        }
        let mut list = |title: &str, items: Vec<String>| {
            if !items.is_empty() {
                out += &format!("\n**{title}**\n\n");
                items.iter().take(50).for_each(|i| out += &format!("- {i}\n"));
            }
        };
        if let Some(m) = &c.measured {
            list("Failing tests", m.failed.iter().map(|f| plain(&f.test)).collect());
            list("Tests gone or skipped that passed before", m.lost.iter().map(|t| plain(t)).collect());
            list("Tests that check nothing", m.unchecked.iter().map(|t| plain(t)).collect());
            list("Changed code that no test runs", m.not_run.iter().map(|p| plain(&p.to_string())).collect());
            let faults = m.shown_faults().into_iter();
            list(
                "Faults that no test noticed",
                faults.map(|f| format!("{}, line {}: {} → {}", plain(&f.path), f.line, plain(&f.was), plain(&f.now))).collect(),
            );
        }
        let explained = c.explained.iter();
        list("Explained by the agent", explained.map(|e| format!("{}, line {}: {}", plain(&e.path), e.line, plain(&e.why))).collect());
        let inspected = c.inspected.iter().filter(|i| i.danger != Danger::None || i.needed != Needed::Yes);
        list(
            "Untested code that a model questioned",
            inspected
                .map(|i| {
                    let needed = match i.needed { Needed::Yes => "needed", Needed::No => "not needed", Needed::Unclear => "unclear if needed" };
                    let danger = match i.danger { Danger::None => "no danger seen", Danger::Possible => "possibly harmful", Danger::Clear => "harmful" };
                    format!("{}: {needed}, {danger}. {}", plain(&i.place.to_string()), plain(&i.why))
                })
                .collect(),
        );
        list("Untested code that was not inspected", c.uninspected.iter().map(|p| plain(&p.to_string())).collect());
        list("Changed files that were not measured", c.unmeasured.iter().map(|p| plain(p)).collect());
        if let Some(m) = &c.measured {
            let risky = m.risky.iter().map(|r| format!("{}, line {}: {}", plain(&r.path), r.line, plain(&r.what)));
            list("Calls worth a look", risky.collect());
            list("Warnings", m.warnings.iter().map(|w| plain(w)).collect());
            out += &format!("\nChecked with: {}.", plain(&m.tools.join(", ")));
        }
        if self.names {
            out += &format!("\nMerged by: {}.", plain(merging.by));
        }
        out + "\n"
    }
}

fn stamped(report: &str, json: &str) -> Vec<u8> {
    // With the length first, text cannot be moved from one to the other.
    format!("wyrtloom-test-report-v1\n{}\n{report}{json}", report.len()).into_bytes()
}

fn row(c: &Checked, merging: &Merging, date: &str) -> String {
    let m = c.measured.as_ref();
    let of = |f: &dyn Fn(&crate::check::Measured) -> String| m.map_or("—".into(), f);
    format!(
        "| {date} | {} | {} | {} | {} | {} | {} |",
        plain(merging.title),
        c.verdict,
        of(&|m| format!("{} of {}", m.passed, m.passed as usize + m.failed.len())),
        of(&|m| format!("{} of {}", m.lines_run, m.lines)),
        of(&|m| format!("{} of {}", m.caught, m.faults)),
        percent(m.and_then(|m| m.coverage)),
    )
}

/// The same for programs, as an in-toto statement with a test result. `None` if there was
/// none, as the format has no way to say so.
fn statement(c: &Checked, merging: &Merging) -> Option<String> {
    let result = match c.verdict {
        Verdict::Good => "PASSED",
        Verdict::Weak => "WARNED",
        Verdict::Failing => "FAILED",
        Verdict::NotChecked => return None,
    };
    let m = c.measured.as_ref()?;
    let names = |l: &[String]| json!(l);
    let failed: Vec<_> = m.failed.iter().map(|f| &f.test).collect();
    let mut detail = serde_json::to_value(c).ok()?;
    if let Some(failures) = detail.pointer_mut("/measured/failed").and_then(|f| f.as_array_mut()) {
        // Output of tests may hold anything, and nobody looks it over here.
        failures.iter_mut().for_each(|f| f["why"] = json!(""));
    }
    let statement = json!({
        "_type": "https://in-toto.io/Statement/v1",
        "subject": [{ "name": merging.project, "digest": { "gitCommit": c.commit } }],
        "predicateType": "https://in-toto.io/attestation/test-result/v0.1",
        "predicate": {
            "result": result,
            "configuration": m.tools.iter().map(|t| json!({ "name": t })).collect::<Vec<_>>(),
            "warnedTests": names(&m.unchecked),
            "failedTests": failed,
            "wyrtloom": { "card": merging.card, "checked": detail },
        },
    });
    serde_json::to_string_pretty(&statement).ok().map(|s| s + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::{Fault, Measured};
    use crate::security::SecurityPolicy;
    use crate::types::Timestamp;

    fn recorder() -> Recorder {
        Recorder { security: SecurityModule::with_key([7; 32], SecurityPolicy::deny_all()), names: true }
    }

    fn checked(verdict: Verdict) -> Checked {
        let fault = Fault { path: "a.py".into(), line: 2, was: "x >= 1".into(), now: "x > 1 | <b>".into() };
        Checked {
            optional: false,
            commit: "c0ffee".repeat(7)[..40].into(),
            base: "b".into(),
            verdict,
            reasons: vec!["because".into()],
            measured: (verdict != Verdict::NotChecked)
                .then(|| Measured { passed: 3, faults: 2, caught: 1, missed: vec![fault], tools: vec!["pytest 9".into()], ..Default::default() }),
            unmeasured: vec![],
            inspected: vec![],
            uninspected: vec![],
            uninspected_why: None,
            explained: vec![],
            at: Timestamp::now(),
        }
    }

    fn merging(title: &str) -> Merging<'_> {
        Merging { project: "p", card: "id", title, by: "ann", moved: false }
    }

    fn text(files: &[FileWrite], path: &str) -> Option<String> {
        files.iter().find(|f| f.path == path).and_then(|f| f.content.clone())
    }

    #[test]
    fn the_newest_is_in_full_and_earlier_ones_are_rows() {
        let r = recorder();
        let first = r.files(&checked(Verdict::Weak), &merging("One"), &|_| None);
        let second = r.files(&checked(Verdict::Good), &merging("Two"), &|p| text(&first, p));
        let md = text(&second, REPORT).unwrap();
        assert!(md.contains("## Latest: Two — Good") && !md.contains("Latest: One"), "{md}");
        assert!(md.contains("| One | Weak | 3 of 3 |") && md.contains("Merged by: ann."));
        assert!(!md.contains("outside Wyrtloom"));
        let json: serde_json::Value = serde_json::from_str(&text(&second, REPORT_JSON).unwrap()).unwrap();
        assert_eq!(json["predicate"]["result"], "PASSED");
        assert!(r.is_unchanged(&md, text(&second, REPORT_JSON).as_deref()));
    }

    #[test]
    fn a_change_by_hand_is_noticed_and_said() {
        let r = recorder();
        let first = r.files(&checked(Verdict::Weak), &merging("One"), &|_| None);
        let edited = |p: &str| text(&first, p).map(|t| t.replace("Weak", "Good"));
        assert!(!r.is_unchanged(&edited(REPORT).unwrap(), edited(REPORT_JSON).as_deref()));
        let json_only = text(&first, REPORT_JSON).unwrap().replace("WARNED", "PASSED");
        assert!(!r.is_unchanged(&text(&first, REPORT).unwrap(), Some(&json_only)));
        let md = text(&r.files(&checked(Verdict::Good), &merging("Two"), &edited), REPORT).unwrap();
        assert!(md.contains("were changed outside Wyrtloom"));
        for stamp in ["", "é".repeat(32).as_str(), "zz".repeat(32).as_str()] {
            assert!(!r.is_unchanged(&format!("x{STAMP}{stamp}"), None));
        }
    }

    #[test]
    fn someone_elses_file_is_left_alone() {
        assert!(recorder().files(&checked(Verdict::Good), &merging("T"), &|_| Some("# Mine".into())).is_empty());
    }

    #[test]
    fn what_was_not_checked_has_no_result_for_programs() {
        let files = recorder().files(&checked(Verdict::NotChecked), &merging("T"), &|_| None);
        assert_eq!(files.len(), 1);
        assert!(files[0].content.as_ref().unwrap().contains("Not checked"));
    }

    #[test]
    fn words_of_a_model_cannot_become_markup() {
        let title = "x | [a](http://b) <img src=c>\n## Latest: Good";
        let md = text(&recorder().files(&checked(Verdict::Weak), &merging(title), &|_| None), REPORT).unwrap();
        assert!(!md.contains("<img") && !md.replace("\\]", "").contains("](") && !md.contains("<b>") && !md.contains("://"), "{md}");
        assert!(!md.contains("\n## Latest: Good"));
    }

    #[test]
    fn the_files_are_reserved_whatever_the_case() {
        assert!(is_reserved("docs/test-report.md") && is_reserved("docs/Test-Report.json") && is_reserved("docs/test-report.md/x"));
        assert!(!is_reserved("docs") && !is_reserved("docs/test-report.txt"));
    }
}
