//! Several workspace plugins side by side. Each project names the one that looks after it,
//! and the [`Router`] passes every call about that project on. To everyone else it is a
//! [`Workspace`] like any other. See `docs/workspaces.md`.

use crate::workspace::{
    mark_invisible, Branch, Changes, Exported, Extra, FileInfo, FileText, FileWrite, Fit, Found, Offer, Project, Source,
    TakenOver, Workspace, WorkspaceError,
};
use crate::settings::Values;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

type Result<T> = std::result::Result<T, WorkspaceError>;

/// A workspace plugin that is turned on.
pub struct Keeper {
    pub name: String,
    pub title: String,
    pub workspace: Arc<dyn Workspace>,
}

/// What one plugin offers for a source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offered {
    pub plugin: String,
    pub title: String,
    #[serde(flatten)]
    pub offer: Offer,
    /// A description of the settings a project has with it, as JSON Schema.
    pub schema: Value,
}

#[derive(Clone)]
struct Placed {
    project: Project,
    /// Which plugin has it, or why it is switched off.
    with: std::result::Result<usize, String>,
}

pub struct Router {
    keepers: Vec<Keeper>,
    /// Looks after projects that name no plugin.
    usual: String,
    placed: RwLock<Vec<Placed>>,
    /// Held while the list is changed.
    changing: Mutex<()>,
}

impl Router {
    /// `projects` that cannot be used are switched off: see [`Router::off`].
    pub fn new(keepers: Vec<Keeper>, usual: &str, projects: &[Project]) -> Self {
        let router = Self { keepers, usual: usual.into(), placed: RwLock::default(), changing: Mutex::default() };
        let placed = router.settle(projects, &[]);
        *router.placed.write().unwrap_or_else(PoisonError::into_inner) = placed;
        router
    }

    /// Why a project is switched off, if it is.
    pub fn off(&self, project: &str) -> Option<String> {
        self.list().into_iter().find(|p| p.project.name == project)?.with.err()
    }

    /// Projects that are switched off, with the reasons.
    pub fn all_off(&self) -> Vec<(String, String)> {
        self.list().into_iter().filter_map(|p| Some((p.project.name, p.with.err()?))).collect()
    }

    /// Look again whether projects that are switched off can be used, and whether the
    /// others still can.
    pub fn look_again(&self) {
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.list();
        let projects: Vec<_> = now.iter().map(|p| p.project.clone()).collect();
        let placed = self.settle(&projects, &now);
        *self.placed.write().unwrap_or_else(PoisonError::into_inner) = placed;
    }

    /// The plugins that are turned on.
    pub fn keepers(&self) -> &[Keeper] {
        &self.keepers
    }

    /// The name of the plugin that looks after the project, also if that is not turned on.
    pub fn keeper_of<'a>(&'a self, project: &'a Project) -> &'a str {
        project.workspace.as_deref().unwrap_or(&self.usual)
    }

    /// What every plugin could do with `source`, the best first.
    pub fn offers(&self, source: &Source) -> Vec<Offered> {
        let offered = |k: &Keeper| {
            let mut offer = self.offer(k, source);
            offer.says = mark_invisible(&offer.says);
            offer.will.iter_mut().for_each(|w| *w = mark_invisible(w));
            Offered {
                plugin: k.name.clone(),
                title: k.title.clone(),
                offer,
                schema: k.workspace.project_settings().schema(),
            }
        };
        let mut offers: Vec<_> = self.keepers.iter().map(offered).collect();
        offers.sort_by_key(|o| std::cmp::Reverse(o.offer.fit));
        offers
    }

    fn offer(&self, keeper: &Keeper, source: &Source) -> Offer {
        let folder = match source {
            Source::Folder(path) => Path::new(path).canonicalize().ok(),
            Source::Address(_) => None,
        };
        let shares = |p: &&Placed| {
            let other = Path::new(&p.project.path).canonicalize();
            folder.as_ref().zip(other.ok()).is_some_and(|(f, o)| f.starts_with(&o) || o.starts_with(f))
        };
        match self.list().iter().find(shares) {
            Some(other) => Offer::no(format!("It has files in common with the project '{}'.", other.project.name)),
            None => keeper.workspace.offer(source),
        }
    }

    /// Make a project with `plugin`, which must still offer to do exactly what the person
    /// `agreed` to. The project is not used before [`Workspace::set_projects`] names it.
    pub fn create(&self, plugin: &str, name: &str, source: &Source, settings: &Values, agreed: &[String]) -> Result<Project> {
        let refused = |why: String| Err(WorkspaceError::Refused(why));
        let Some(keeper) = self.keepers.iter().find(|k| k.name == plugin) else {
            return refused(format!("the plugin '{}' is not turned on", mark_invisible(plugin)));
        };
        if let Err(why) = keeper.workspace.project_settings().check(settings) {
            return refused(why);
        }
        let offer = self.offer(keeper, source);
        if offer.fit == Fit::No {
            return refused(offer.says);
        }
        let will: Vec<_> = offer.will.iter().map(|w| mark_invisible(w)).collect();
        if will != agreed {
            return refused("something has changed since you looked; look again".into());
        }
        let project = keeper.workspace.create(name, source, settings)?;
        Ok(Project { workspace: Some(keeper.name.clone()), ..project })
    }

    fn list(&self) -> Vec<Placed> {
        self.placed.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn keeper(&self, project: &str) -> Result<&dyn Workspace> {
        let placed = self.list().into_iter().find(|p| p.project.name == project);
        match placed.map(|p| p.with) {
            Some(Ok(n)) => Ok(&*self.keepers[n].workspace),
            Some(Err(why)) => Err(WorkspaceError::Off(project.into(), why)),
            None => Err(WorkspaceError::NoProject(project.into())),
        }
    }

    /// Give each plugin its projects. What cannot be used is switched off. Projects in
    /// `now` that stay as they are come first, and are never taken away in between.
    fn settle(&self, wanted: &[Project], now: &[Placed]) -> Vec<Placed> {
        let is_kept = |p: &Project| now.iter().any(|old| old.project == *p && old.with.is_ok());
        let mut order: Vec<usize> = (0..wanted.len()).collect();
        order.sort_by_key(|n| !is_kept(&wanted[*n]));

        let mut with: Vec<std::result::Result<usize, String>> = vec![Err(String::new()); wanted.len()];
        let mut folders: Vec<(PathBuf, &str)> = vec![];
        for n in &order {
            let project = &wanted[*n];
            with[*n] = self.place(project, &folders).map(|(keeper, folder)| {
                folders.push((folder, &project.name));
                keeper
            });
        }
        for (k, keeper) in self.keepers.iter().enumerate() {
            let mine: Vec<usize> = order.iter().copied().filter(|n| with[*n] == Ok(k)).collect();
            let give = |which: &[usize]| {
                keeper.workspace.set_projects(&which.iter().map(|n| wanted[*n].clone()).collect::<Vec<_>>())
            };
            if give(&mine).is_ok() {
                continue;
            }
            // Two of them do not go together, in a way that only the plugin knows.
            let (mut good, rest): (Vec<_>, Vec<_>) = mine.into_iter().partition(|n| is_kept(&wanted[*n]));
            for n in rest {
                good.push(n);
                if let Err(e) = give(&good) {
                    good.pop();
                    with[n] = Err(e.to_string());
                }
            }
            if let Err(e) = give(&good) {
                good.iter().for_each(|n| with[*n] = Err(e.to_string()));
            }
        }
        let mut placed: Vec<_> = wanted.iter().cloned().zip(with).map(|(project, with)| Placed { project, with }).collect();
        placed.iter_mut().for_each(|p| p.with = p.with.clone().map_err(|why| mark_invisible(&why)));
        placed
    }

    /// The plugin for a project and its folder, if it can be used beside those in `taken`.
    fn place(&self, project: &Project, taken: &[(PathBuf, &str)]) -> std::result::Result<(usize, PathBuf), String> {
        let name = self.keeper_of(project);
        let keeper = self.keepers.iter().position(|k| k.name == name);
        let keeper = keeper.ok_or_else(|| format!("its plugin '{name}' is not turned on"))?;
        let folder = Path::new(&project.path).canonicalize().map_err(|e| format!("its folder cannot be used: {e}"))?;
        // Locks on files go by project, so they would not hold between the two.
        if let Some((_, other)) = taken.iter().find(|(f, _)| f.starts_with(&folder) || folder.starts_with(f)) {
            return Err(format!("it has files in common with the project '{other}'"));
        }
        let workspace = &self.keepers[keeper].workspace;
        workspace.project_settings().check(&project.settings)?;
        workspace.usable(project).map_err(|e| e.to_string())?;
        Ok((keeper, folder))
    }
}

impl Workspace for Router {
    /// Those that can be used.
    fn projects(&self) -> Vec<String> {
        self.list().into_iter().filter(|p| p.with.is_ok()).map(|p| p.project.name).collect()
    }

    /// A project that is new or changed must be usable, or nothing changes. One that was
    /// switched off before may stay so.
    fn set_projects(&self, projects: &[Project]) -> Result<()> {
        let _changing = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.list();
        let placed = self.settle(projects, &now);
        let was_there = |p: &Project| now.iter().any(|old| old.project == *p);
        if let Some(Placed { project, with: Err(why) }) = placed.iter().find(|p| p.with.is_err() && !was_there(&p.project)) {
            let before: Vec<_> = now.iter().map(|p| p.project.clone()).collect();
            let back = self.settle(&before, &now);
            *self.placed.write().unwrap_or_else(PoisonError::into_inner) = back;
            return Err(WorkspaceError::Refused(format!("project '{}': {why}", project.name)));
        }
        *self.placed.write().unwrap_or_else(PoisonError::into_inner) = placed;
        Ok(())
    }

    fn open(&self, branch: &Branch, fresh: bool) -> Result<()> {
        self.keeper(&branch.project)?.open(branch, fresh)
    }

    fn read(&self, branch: &Branch, paths: &[String]) -> Result<Vec<FileText>> {
        self.keeper(&branch.project)?.read(branch, paths)
    }

    fn list(&self, branch: &Branch, paths: &[String]) -> Result<Vec<FileInfo>> {
        self.keeper(&branch.project)?.list(branch, paths)
    }

    fn search(&self, branch: &Branch, paths: &[String], text: &str) -> Result<Vec<Found>> {
        self.keeper(&branch.project)?.search(branch, paths, text)
    }

    fn text(&self, branch: &Branch, path: &str) -> Result<Option<String>> {
        self.keeper(&branch.project)?.text(branch, path)
    }

    fn commit(&self, branch: &Branch, writes: &[FileWrite], message: &str) -> Result<()> {
        self.keeper(&branch.project)?.commit(branch, writes, message)
    }

    fn gather(&self, branch: &Branch, message: &str) -> Result<()> {
        self.keeper(&branch.project)?.gather(branch, message)
    }

    fn changes(&self, branch: &Branch) -> Result<Option<Changes>> {
        self.keeper(&branch.project)?.changes(branch)
    }

    fn merge(&self, branch: &Branch, commit: &str, message: &str) -> Result<()> {
        self.keeper(&branch.project)?.merge(branch, commit, message)
    }

    fn merge_with(&self, branch: &Branch, commit: &str, message: &str, extra: Extra) -> Result<()> {
        self.keeper(&branch.project)?.merge_with(branch, commit, message, extra)
    }

    fn export(&self, branch: &Branch, new: &Path, old: &Path) -> Result<Exported> {
        self.keeper(&branch.project)?.export(branch, new, old)
    }

    fn export_merged(&self, project: &str, to: &Path) -> Result<()> {
        self.keeper(project)?.export_merged(project, to)
    }

    fn waiting(&self, project: &str) -> Result<Option<Changes>> {
        self.keeper(project)?.waiting(project)
    }

    fn take_over(&self, project: &str, commit: &str) -> Result<TakenOver> {
        self.keeper(project)?.take_over(project, commit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TaskId;
    use crate::settings::{Field, Kind, Settings};
    use serde_json::json;

    /// Takes any folder that holds its mark, and no two with the same text in it.
    #[derive(Default)]
    struct Marked {
        mark: &'static str,
        has: Mutex<Vec<Project>>,
        /// The most that were taken away from it at once.
        emptied: Mutex<bool>,
    }

    impl Marked {
        fn text(&self, project: &Project) -> Option<String> {
            std::fs::read_to_string(Path::new(&project.path).join(self.mark)).ok()
        }
    }

    impl Workspace for Marked {
        fn projects(&self) -> Vec<String> {
            self.has.lock().unwrap().iter().map(|p| p.name.clone()).collect()
        }
        fn set_projects(&self, projects: &[Project]) -> Result<()> {
            let mut texts: Vec<_> = projects.iter().map(|p| self.text(p)).collect();
            texts.sort();
            if texts.windows(2).any(|w| w[0] == w[1]) {
                return Err(WorkspaceError::Refused("twice".into()));
            }
            let mut has = self.has.lock().unwrap();
            *self.emptied.lock().unwrap() |= !has.is_empty() && projects.is_empty();
            *has = projects.to_vec();
            Ok(())
        }
        fn project_settings(&self) -> Settings {
            Settings { title: "", about: "", fields: vec![Field::new("n", "N", "", Kind::Number(1, 9), 1)] }
        }
        fn usable(&self, project: &Project) -> Result<()> {
            self.text(project).map(drop).ok_or_else(|| WorkspaceError::Refused("no mark".into()))
        }
        fn offer(&self, source: &Source) -> Offer {
            let Source::Folder(path) = source else { return Offer::no("only folders") };
            let marked = Path::new(path).join(self.mark).exists();
            Offer {
                fit: if marked { Fit::Best } else { Fit::Possible },
                says: self.mark.into(),
                will: if marked { vec![] } else { vec![format!("Put {} there.", self.mark)] },
                settings: Values::new(),
            }
        }
        fn create(&self, name: &str, source: &Source, settings: &Values) -> Result<Project> {
            let Source::Folder(path) = source else { panic!() };
            std::fs::write(Path::new(path).join(self.mark), name).unwrap();
            Ok(Project { name: name.into(), path: path.clone(), workspace: None, settings: settings.clone() })
        }
        fn open(&self, _: &Branch, _: bool) -> Result<()> {
            Ok(())
        }
        fn read(&self, _: &Branch, _: &[String]) -> Result<Vec<FileText>> {
            Ok(vec![])
        }
        fn list(&self, _: &Branch, _: &[String]) -> Result<Vec<FileInfo>> {
            Ok(vec![])
        }
        fn search(&self, _: &Branch, _: &[String], _: &str) -> Result<Vec<Found>> {
            Ok(vec![])
        }
        fn text(&self, _: &Branch, _: &str) -> Result<Option<String>> {
            Ok(Some(self.mark.into()))
        }
        fn commit(&self, _: &Branch, _: &[FileWrite], _: &str) -> Result<()> {
            Ok(())
        }
        fn changes(&self, _: &Branch) -> Result<Option<Changes>> {
            Ok(None)
        }
        fn merge(&self, _: &Branch, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
    }

    struct Rig {
        dir: PathBuf,
        red: Arc<Marked>,
        blue: Arc<Marked>,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Rig {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("wyrtloom-router-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            let marked = |mark| Arc::new(Marked { mark, ..Default::default() });
            Self { dir: dir.canonicalize().unwrap(), red: marked("red"), blue: marked("blue") }
        }
        fn folder(&self, name: &str, marks: &[&str]) -> String {
            let path = self.dir.join(name);
            std::fs::create_dir_all(&path).unwrap();
            marks.iter().for_each(|m| std::fs::write(path.join(m), name).unwrap());
            path.to_str().unwrap().into()
        }
        fn router(&self, projects: &[Project]) -> Router {
            let keeper = |w: &Arc<Marked>| Keeper { name: w.mark.into(), title: w.mark.into(), workspace: w.clone() };
            Router::new(vec![keeper(&self.red), keeper(&self.blue)], "red", projects)
        }
        fn project(&self, name: &str, with: Option<&str>) -> Project {
            let path = self.folder(name, &["red", "blue"]);
            Project { name: name.into(), path, workspace: with.map(String::from), settings: Values::new() }
        }
    }

    fn at(project: &str) -> Branch {
        Branch { project: project.into(), card: TaskId::nil(), parent: None }
    }

    #[test]
    fn each_project_goes_to_its_own_plugin() {
        let rig = Rig::new();
        let (a, b) = (rig.project("a", None), rig.project("b", Some("blue")));
        let router = rig.router(&[a, b.clone()]);
        assert_eq!((rig.red.projects(), rig.blue.projects()), (vec!["a".to_string()], vec!["b".to_string()]));
        assert_eq!(router.text(&at("a"), "x"), Ok(Some("red".into())));
        assert_eq!(router.text(&at("b"), "x"), Ok(Some("blue".into())));
        assert_eq!(router.text(&at("c"), "x"), Err(WorkspaceError::NoProject("c".into())));
        assert_eq!((router.projects(), router.keeper_of(&b)), (vec!["a".to_string(), "b".into()], "blue"));
    }

    #[test]
    fn what_cannot_be_used_is_switched_off_and_the_rest_goes_on() {
        let rig = Rig::new();
        let good = rig.project("good", None);
        let gone = Project { name: "gone".into(), path: rig.dir.join("nowhere").to_str().unwrap().into(), ..good.clone() };
        let green = Project { workspace: Some("green".into()), ..rig.project("green", None) };
        let odd = Project { settings: [("x".to_string(), json!(1))].into_iter().collect(), ..rig.project("odd", None) };
        let inside = Project { name: "inside".into(), path: rig.folder("good/deep", &["blue"]), workspace: Some("blue".into()), ..good.clone() };
        // Only its plugin can tell that these two do not go together.
        let same = rig.project("same", None);
        std::fs::write(Path::new(&same.path).join("red"), "good").unwrap();
        let router = rig.router(&[good.clone(), gone.clone(), green, odd, inside, same]);

        assert_eq!(router.projects(), ["good"]);
        for (name, why) in [("gone", "its folder cannot be used"), ("green", "'green' is not turned on"), ("odd", "x"), ("inside", "in common with the project 'good'"), ("same", "twice")] {
            let off = router.off(name).unwrap();
            assert!(off.contains(why), "{name}: {off}");
        }
        assert_eq!((router.off("good"), router.all_off().len()), (None, 5));
        assert!(matches!(router.open(&at("gone"), true), Err(WorkspaceError::Off(..))));

        // Once it is there, only looking again is needed.
        rig.folder("nowhere", &["red"]);
        router.look_again();
        assert_eq!((router.projects(), router.off("gone")), (vec!["good".to_string(), "gone".into()], None));
        std::fs::remove_dir_all(&gone.path).unwrap();
        router.look_again();
        assert_eq!(router.projects(), ["good"]);
        assert!(!*rig.red.emptied.lock().unwrap(), "a good project was taken away in between");
    }

    #[test]
    fn a_change_is_made_for_all_plugins_or_for_none() {
        let rig = Rig::new();
        let (a, b) = (rig.project("a", None), rig.project("b", Some("blue")));
        let gone = Project { name: "gone".into(), path: "/nowhere/at/all".into(), ..a.clone() };
        let router = rig.router(&[a.clone(), gone.clone()]);
        let bad = Project { path: "/nowhere/else".into(), ..b.clone() };
        let refused = router.set_projects(&[b.clone(), bad]).unwrap_err().to_string();
        assert!(refused.contains("project 'b'"), "{refused}");
        assert_eq!((rig.red.projects(), rig.blue.projects()), (vec!["a".to_string()], vec![]));
        // One that was off already does not stand in the way.
        router.set_projects(&[a, b, gone.clone()]).unwrap();
        assert_eq!((router.projects(), router.off("gone").is_some()), (vec!["a".to_string(), "b".into()], true));
        router.set_projects(&[gone]).unwrap();
        assert!(router.projects().is_empty() && rig.red.projects().is_empty() && rig.blue.projects().is_empty());
    }

    #[test]
    fn plugins_make_offers_and_do_only_what_was_agreed_to() {
        let rig = Rig::new();
        let router = rig.router(&[]);
        let source = Source::parse(&rig.folder("new", &["blue"])).unwrap();
        let offers = router.offers(&source);
        assert_eq!(offers.iter().map(|o| (o.plugin.as_str(), o.offer.fit)).collect::<Vec<_>>(), [("blue", Fit::Best), ("red", Fit::Possible)]);
        assert!(offers[0].schema["properties"]["n"].is_object());
        assert!(!rig.dir.join("new/red").exists(), "looking changed something");

        let none = Values::new();
        assert!(router.create("red", "new", &source, &none, &[]).is_err(), "not agreed to");
        assert!(router.create("green", "new", &source, &none, &[]).is_err());
        let bad: Values = [("n".to_string(), json!(99))].into_iter().collect();
        assert!(router.create("blue", "new", &source, &bad, &[]).is_err());
        let project = router.create("red", "new", &source, &none, &offers[1].offer.will).unwrap();
        assert_eq!(project.workspace.as_deref(), Some("red"));
        router.set_projects(&[project]).unwrap();
        assert_eq!(router.projects(), ["new"]);

        let address = Source::parse("https://example.com/x.git").unwrap();
        assert!(router.offers(&address).iter().all(|o| o.offer.fit == Fit::No));
    }

    #[test]
    fn sources_are_told_apart() {
        for address in ["https://example.com/a.git", "git@example.com:a/b.git", "ext::sh -c x@y", "file:///etc"] {
            assert!(matches!(Source::parse(address), Ok(Source::Address(_))), "{address}");
        }
        assert_eq!(Source::parse(" /home/me/a:b "), Ok(Source::Folder("/home/me/a:b".into())));
        for bad in ["", "relative", "/a/../b", "/a\u{202e}b", "~/x"] {
            assert!(Source::parse(bad).is_err(), "{bad:?}");
        }
    }
}
