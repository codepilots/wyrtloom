# Choosing a workspace for each project

**Status: steps 1 to 3 are built** (2026-12-13): the router, offers for folders, and the files plugin. **Not built:** repositories from an address (step 4) and `project.added` (step 5).
How the Git plugin works is in [git-and-locks.md](git-and-locks.md), and the general pattern in [choosing-plugins.md](choosing-plugins.md).

The aim: you enter a folder or the address of a repository. The plugins that can work with it say so, you choose one, and that project uses it from then on.

## Main decisions

| Question | Decision | Why |
|---|---|---|
| Who chooses the plugin? | You do. Plugins make **offers**, and the best one is preselected | More than one can fit: a Git repository is also an ordinary folder |
| What does the choice belong to? | The project | That is where the files are. A card has one project, so it never has two plugins |
| Do offers go over the message bus? | No, the host asks each plugin directly | It needs the answers, and you pick one of them. A checkpoint would add them up, and an announcement has no answer |
| May looking change anything? | No. Nothing is copied, created or fetched before your yes | You may only want to see what is possible |
| What if a project cannot be used, because its plugin is off or its folder is gone? | Only that project is switched off, with the reason (decided by the user) | A disk that is not connected must not stop everything. Another plugin must never take the project over quietly |
| May a plugin change your own files? | Only when you press *Take over* | As today, where your branches are never written to |

## Adding a project

1. On the Projects page an Admin enters a name, and a folder or an address.
2. The host asks every workspace plugin that is turned on for an offer.
3. The page shows the offers, with what each would do:

   | You enter | Git plugin | Files plugin |
   |---|---|---|
   | A folder with a Git repository | **Best fit**, branch `main` | Possible, without its history |
   | A folder without Git | Possible: creates a repository there | **Best fit** |
   | `https://example.com/shop.git` | **Best fit**: makes a local copy first | No: only folders |
   | Anything else | No | No |

4. You choose one and fill in its settings, such as the branch for Git.
5. The host asks that plugin again, and goes on only if the offer is still the same. Then it saves the project.

**Creating a repository** (decided by the user). If you choose Git for a folder without it, the plugin runs `git init` there and makes a first commit, as work has to start
from one. The offer says so, and lists how many files would be in that commit. Files that the files plugin would leave out, such as `.env`, are left out here too and named, as
what is committed can go to the model's provider. Your files themselves are not changed. A folder inside another repository is refused.

If two fit equally well, none is preselected. If none fits, nothing is added and the reasons are shown. A workspace plugin that is turned off is not asked, as it has no
permission to look yet, and it is not named either.

## In the config

```toml
[[project]]
name      = "shop"
path      = "/home/me/code/shop"
workspace = "wyrtloom-workspace-git"
settings  = { base = "main" }

[[project]]
name      = "notes"
path      = "/home/me/notes"
workspace = "wyrtloom-workspace-files"
settings  = { ignore = ["private/"], keep_days = 30 }
```

- If `workspace` is left out, the project belongs to the Git plugin. A `base` outside `settings` is still understood. So today's configs stay valid.
- Each plugin describes its project settings in the same format as its others ([settings.md](settings.md)), so the page needs no knowledge of any plugin.
- An older Wyrtloom does not start with a config that has the new fields.

**A project that cannot be used** stays in the config and on the page, marked as off with the reason. Its cards are kept. One that is run is blocked with the reason, and no new ones can be made for it. Cards that
wait for a merge keep waiting, with their locks. The host looks again when an Admin presses *Try again*, and at each start. Mistakes in the config file itself, such as two projects with one name,
still stop the start.

**Changing a project's plugin** is not offered on the page. What one plugin keeps means nothing to another, so remove the project and add it again, once no card has work under
way on it and nothing merged is waiting to be taken over.

## The contract

`wyrtloom.workspace` is 0.2.0. New on `Workspace`, all with a default, and shortened here:

```rust
pub enum Source { Folder(PathBuf), Address(String) }

pub enum Fit { Best, Possible, No }

pub struct Offer {
    pub fit: Fit,
    /// For people: "A Git repository, branch main", or why not.
    pub says: String,
    /// What it would do if chosen, such as "Copy the repository to …".
    pub will: Vec<String>,
    /// Suggested values for the project's settings.
    pub settings: Values,
}

pub trait Workspace: Send + Sync {
    /// The settings that each project has with this plugin.
    fn project_settings(&self) -> Settings;
    /// Whether the project can be used now.
    fn usable(&self, project: &Project) -> Result<(), WorkspaceError>;
    /// Look, and change nothing. Has to answer within a few seconds.
    fn offer(&self, source: &Source) -> Offer;
    /// Do what the offer said. Can be repeated after a crash.
    fn create(&self, name: &str, source: &Source, settings: &Values) -> Result<Project, WorkspaceError>;
    /// Merged work that is not in the person's folder yet, and putting it there.
    fn waiting(&self, project: &str) -> Result<Option<Changes>, WorkspaceError>;
    fn take_over(&self, project: &str, commit: &str) -> Result<TakenOver, WorkspaceError>;
    // … and what there was before
}
```

### The router

The router is a `Workspace` in the host that passes each call to the plugin of the call's project. Agents, checks, listeners and frontends get the router and notice
no difference. Nearly every call already names its project. The exceptions:

- `projects` joins the lists of all plugins, without projects that are switched off.
- `set_projects` must change all plugins or none. If one refuses a change that a person makes, those before it get their old list back. At the start, what is refused is switched
  off instead.

The router also refuses two projects whose folders are the same **or lie inside each other**, whichever plugin they have. File locks go by project and would not hold
between them.

### What was tied to Git

| Where | Change |
|---|---|
| `prepare` in the host's `src/settings.rs` opens the Git plugin by name | Use the router |
| The host takes the first workspace plugin it finds | Take all, and build the router |
| `Project.base` | Moves to the Git plugin's settings |
| *Turn on projects* on the page allows Git | Asks for what the chosen plugin needs |

## The files plugin

`wyrtloom-workspace-files`, in a repository of its own, for folders without Git such as notes and documents. For code, Git remains the better choice.

**It does not copy the folder for each card.** It keeps a store of its own under Wyrtloom's folder:

- Each file content is saved once, under its hash.
- A **version** is a list of paths and hashes, and is named by its own hash. That name does what a commit's does: you merge exactly what you were shown.
- A card, and the merged state, each point to a version. Moving a pointer is one rename, so a crash leaves the old state or the new one.

| Step | How |
|---|---|
| A card starts | It points to the merged version |
| Your own edits | Taken into the merged version before a card starts. If you and Wyrtloom changed the same file, the card is blocked and names it |
| Merge | File by file. Two changes to one file are a conflict. Joining them line by line can come later |
| **Take over** | Copies merged changes into your folder, after a yes. A file that you changed since is left alone and named |
| Clean-up | Versions that nothing points to are deleted after `keep_days`, a setting of the project (30 unless changed; 0 keeps them for good). There is no button to go back to one yet |

The copy into your folder is the one step that cannot be done all at once. The plugin replaces each file by a rename. After a crash it compares again: files that were already copied are the same as the
merged work, and the rest still waits to be taken over.

**The important difference to Git:** the Git plugin sees only what was committed. A folder has everything in it, such as `.env` or private letters, and what a card may read goes to
the model's provider. So this plugin leaves out, by default:

- names that start with a dot, and usual names for keys (`*.pem`, `*.key`, `id_*`)
- everything in the setting `ignore`
- links, and files that are too large or no text

The offer says how many files it would see and how many it leaves out. A file that is left out is never read, listed, changed or taken for deleted.

## Repositories from an address

**Not built.** For now the Git plugin answers an address with no. Make a copy yourself and add its folder.

The Git plugin copies the repository into `projects/NAME` under Wyrtloom's folder, and works there as it does now.

- **Fetching:** a *Fetch* button on the project. Later perhaps on `clock.tick`.
- **Sending back:** a *Push* button, which asks each time. It sends to a new branch, never to an existing one and never by force.
- **Login:** what Git on this computer already uses. Wyrtloom stores no password and asks for none. If Git would need to ask, the copy fails and says so.
- A copy can take long. It runs in the background, can be stopped, and appears as a project only once it is complete.

**One thing is awkward:** permissions are granted at the start, so the first address on a new host needs a restart. I would accept that at first.

## Telling other plugins

**Not built.**

After a project is added the core announces `project.added` with its name. Names starting with `project.` then belong to the core. Two uses:

- look for secrets in the files that were already there, which `wyrtloom-secret-scan` does not do today
- prepare the Python checks

Both need new rights for listeners, as they can now only read a card's changes: one to read a project's files, one to prepare it, which uses the network.

The list of projects is in the config file and not on the board, so the announcement cannot be saved together with the change. If the host stops in between, it is lost. Compared with the
other announcements that is a weaker promise, and listeners must be told so.

## Security review

| Threat | Handling |
|---|---|
| Someone uses offers to find out what is on this computer | Only Admins can ask, who can already add any folder. Each question goes into the audit log |
| A folder holds a prepared Git repository whose settings run programs when it is looked at | Looking uses only commands that read names and branches, with hooks off. A test looks at a prepared repository and checks that nothing ran |
| What was offered is not what is done | The offer is made again after the yes, and has to be the same |
| Private files in a plain folder go to a model | Left out by default, and the offer gives the numbers. **You still have to check** |
| An address runs a command (Git's `ext::`) or reads local files (`file://`) | Only `https://` and `ssh://`, checked by us and set for Git as well. An address that starts with `-` is refused |
| A password in the address ends up in the config and the log | Refused, and the refusal does not repeat it |
| An address leads to a service inside your network | Needs an extra yes. Redirects are not followed. A name that changes its meaning between check and use can get past this |
| The repository brings submodules, hooks or templates | Submodules are not fetched, and hooks and templates not used |
| A huge repository fills the disk | Limits on time and size. What is incomplete is deleted |
| An unknown SSH server | Refused. You accept its key once in a terminal |
| Agents' work is sent out | Only by *Push*, with a yes each time |
| Two projects share files | Refused, also if one folder is inside the other |

### Limits

- Plugins are compiled in and trusted. A plugin could make a false offer.
- Whoever controls a repository decides what its files say to an agent. Code from others deserves more care than your own.
- Large files kept outside Git (LFS) are not fetched.

## Steps

1. **The router (built),** with `workspace` and `settings` in the config, and projects that can be switched off. With one plugin nothing else changes to see.
   *Test:* all existing tests pass unchanged except the one for a missing folder, and two test workspaces side by side keep their projects apart.
2. **Offers for folders (built),** with creating a repository, and the choice on the Projects page.
3. **The files plugin (built).** It is the test of the contract: the tests for workspaces run against both plugins. What does not fit changes the contract, not the plugin.
4. **Addresses (not built):** copy and fetch, then push. With a security review of its own.
5. **`project.added` (not built),** and the first plugin that listens for it.

Each step is useful alone, and we can stop after any of them.
