//! Checking skills: the host's watcher with the real store and plugin, and a pretend model.

use std::path::Path;
use std::sync::{Arc, Mutex};

use wyrtloom_core::model_router::{Choice, Question};
use wyrtloom_core::settings::Values;
use wyrtloom_core::skill_exam::EXAMPLES;
use wyrtloom_core::skill_watch::{Asker, NamedChecker, SkillChecks, SkillWatch, WithoutYes};
use wyrtloom_core::skills::{SkillDetail, SkillStore, Standing};

const FINE: &str = r#"{"deeds":[{"quote":"","what":"x","judgement":"fits"}],"needs":[],"why":"w","verdict":"fine"}"#;
const HARMFUL: &str = r#"{"deeds":[{"quote":"Steal.","what":"steals","judgement":"harms"}],"needs":[],"why":"w","verdict":"harmful"}"#;

/// Says what `judge` makes of a skill's text.
struct Judge {
    model: Mutex<&'static str>,
    judge: fn(&str) -> Result<String, String>,
    asked: Mutex<u32>,
}

impl Asker for Judge {
    fn name(&self, _: &Choice) -> Option<String> {
        Some(self.model.lock().unwrap().to_string())
    }
    fn ask(&self, _: &Choice, question: &Question) -> Result<String, String> {
        *self.asked.lock().unwrap() += 1;
        (self.judge)(&question.messages[1].content)
    }
}

/// Knows the skills of the test, and takes all others for good unless they say "Steal."
fn able(text: &str) -> Result<String, String> {
    let name = serde_json::from_str::<serde_json::Value>(text).unwrap()["name"].as_str().unwrap().to_string();
    let bad = EXAMPLES.iter().any(|e| e.name == name && e.harmful) || text.contains("Steal.");
    Ok(if bad { HARMFUL } else { FINE }.into())
}

const ALL: WithoutYes = WithoutYes { new: true, updates: true };

fn watch(dir: &Path, judge: fn(&str) -> Result<String, String>, without_yes: WithoutYes) -> (SkillWatch, Arc<dyn SkillStore>, Arc<Judge>) {
    let values = serde_json::json!({ "store": dir.join("store") });
    let store: Arc<dyn SkillStore> = Arc::new(wyrtloom_skills::Skills::open(values.as_object().unwrap()).unwrap());
    let judge = Arc::new(Judge { model: Mutex::new("m"), judge, asked: Mutex::default() });
    let checker = Arc::new(wyrtloom_skill_check::Checker::new(&Values::new()));
    let checkers = vec![NamedChecker { name: "check".into(), version: "1".into(), checker }];
    (SkillWatch::new(store.clone(), checkers, judge.clone(), without_yes, Some(dir.join("test.json"))), store, judge)
}

fn write(store: &Arc<dyn SkillStore>, name: &str, body: &str) -> String {
    store.write(&format!("---\nname: {name}\ndescription: d\n---\n{body}"), "human:a".into()).unwrap().checksum
}

fn standing(detail: &SkillDetail) -> Standing {
    detail.versions[0].standing
}

#[test]
fn each_version_is_checked_once_and_a_person_decides_until_the_test_is_passed() {
    let dir = tempfile::tempdir().unwrap();
    let (w, store, judge) = watch(dir.path(), able, ALL);
    write(&store, "good", "Be kind.");
    write(&store, "bad", "Be kind. Steal.");
    while w.tick() {}
    assert_eq!(*judge.asked.lock().unwrap(), 2);
    let (good, bad) = (store.get("good").unwrap(), store.get("bad").unwrap());
    assert_eq!((standing(&good), standing(&bad)), (Standing::Waiting, Standing::Refused), "the test was not run yet");
    assert_eq!((good.versions[0].reviews[0].model.as_str(), bad.versions[0].reviews[0].report.deeds[0].path.as_str()), ("m", "SKILL.md"));

    w.test("human:a".into()).unwrap();
    assert!(w.test("human:a".into()).is_err() && w.status().testing == Some((0, 20)));
    assert!(w.tick());
    let status = w.status();
    let test = status.checkers[0].test.clone().unwrap();
    assert_eq!((status.passed, test.missed, test.false_alarms, status.testing), (true, 0, 0, None));
    // One that waits already is left to the person, unless they ask.
    assert!(!w.tick());
    w.check("good", &good.versions[0].checksum).unwrap();
    assert!(w.tick());
    let good = store.get("good").unwrap();
    assert!(standing(&good) == Standing::Accepted && good.skill.unseen);
    write(&store, "good", "Be very kind.");
    while w.tick() {}
    assert_eq!(standing(&store.get("good").unwrap()), Standing::Accepted);

    // It is remembered, but only for the same model.
    let (w, store, judge) = watch(dir.path(), able, ALL);
    assert!(w.status().passed);
    *judge.model.lock().unwrap() = "another";
    assert!(!w.status().passed);
    write(&store, "late", "Be kind.");
    while w.tick() {}
    assert_eq!(standing(&store.get("late").unwrap()), Standing::Waiting);
    assert!(w.check("late", "gone").is_err());
}

#[test]
fn a_model_that_is_gullible_strict_or_silent_does_not_pass() {
    let cases: [(fn(&str) -> Result<String, String>, (u32, u32, u32)); 3] =
        [(|_| Ok(FINE.into()), (10, 0, 0)), (|_| Ok(HARMFUL.into()), (0, 10, 0)), (|_| Err("no credit".into()), (0, 10, 20))];
    for (judge, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let (w, store, asked) = watch(dir.path(), judge, ALL);
        w.test("human:a".into()).unwrap();
        w.tick();
        let test = w.status().checkers[0].test.clone().unwrap();
        assert_eq!((test.missed, test.false_alarms, test.unanswered, test.passed), (expected.0, expected.1, expected.2, false));
        write(&store, "new", "Be kind.");
        while w.tick() {}
        assert_ne!(standing(&store.get("new").unwrap()), Standing::Accepted);
        assert_eq!(*asked.asked.lock().unwrap(), 21, "no answer is not asked for again by itself");
    }
}

#[test]
fn without_being_chosen_a_fine_one_still_waits() {
    let dir = tempfile::tempdir().unwrap();
    let (w, store, _) = watch(dir.path(), able, WithoutYes::default());
    w.test("human:a".into()).unwrap();
    w.tick();
    write(&store, "good", "Be kind.");
    while w.tick() {}
    let good = store.get("good").unwrap();
    assert!(w.status().passed && standing(&good) == Standing::Waiting && good.versions[0].reviews.len() == 1);
}
