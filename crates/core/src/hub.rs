//! Connects plugins that listen with what is published: it gives each only what a person
//! agreed to, asks checkpoints, and weighs the answers. See `docs/plugin-messages.md`.

use crate::bus::{MessageBus, Subscription};
use crate::check::{CheckError, Checks};
use crate::kanban::{KanbanBoard, KanbanError, Limits, Part, Plan, Task, TaskQuery, TaskState};
use crate::listener::{store, Answer, CardInfo, Host, ListenError, Listener, NewCard, Tested, WorkInfo};
use crate::messages::{
    listening, Allowed, Answered, Listening, Message, Messages, Right, Saved, Stand, Topics, MAX_HOPS,
};
use crate::types::{TaskId, Timestamp};
use crate::workspace::{mark_invisible, Branch, Workspace};
use serde_json::Value;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Longest reason or advice that is kept of an answer, in characters.
const MAX_ANSWER: usize = 4000;
/// Most messages that one plugin may publish in a minute.
const MAX_PER_MINUTE: usize = 60;
/// Most cards that a plugin may propose for one message.
const MAX_PROPOSED: u32 = 3;

/// A plugin that listens or publishes, with what a person allowed it.
pub struct Member {
    pub name: String,
    pub listener: Arc<dyn Listener>,
    pub messages: Messages,
    pub allowed: Vec<Allowed>,
    pub rights: Vec<Right>,
}

pub struct Hub {
    pub members: Vec<Member>,
    pub topics: Topics,
    pub board: Arc<dyn KanbanBoard>,
    pub workspace: Option<Arc<dyn Workspace>>,
    pub checks: Option<Arc<Checks>>,
    /// Bounds on cards from plugins, the same as for splits.
    pub limits: Limits,
    /// Providers that a plugin may choose for a card.
    pub providers: Vec<String>,
    /// Answers that are missing before anyone is asked, such as that of a required
    /// plugin which has not been allowed to listen.
    pub standing: Vec<Answered>,
    /// When each member published lately.
    pub published: Mutex<Vec<VecDeque<Instant>>>,
    /// Set by [`start`](Hub::start). Without it nothing can be published.
    pub bus: OnceLock<Arc<dyn MessageBus>>,
}

/// What all listeners said about finished work.
#[derive(Debug, Clone, Default)]
pub struct Gate {
    pub answers: Vec<Answered>,
    /// Those that want a card to judge it first.
    pub wants: Vec<(String, NewCard)>,
}

impl Gate {
    /// What the agent could do about it, at most `room` bytes. `None` if nothing.
    pub fn advice(&self, room: usize) -> Option<String> {
        let findings: Vec<_> = self.answers.iter().filter(|a| !a.advice.is_empty()).collect();
        let share = room / findings.len().max(1);
        let texts = findings.iter().map(|a| crate::check::shorten(&format!("- {}: {}\n{}", a.listener, a.reason, a.advice), share));
        (!findings.is_empty()).then(|| texts.collect::<Vec<_>>().join("\n"))
    }
}

impl Hub {
    /// Start the plugins and deliver announcements to those that listen for them.
    pub fn start(self: &Arc<Self>, bus: Arc<dyn MessageBus>) -> Result<(), String> {
        let _ = self.bus.set(bus.clone());
        for (n, member) in self.members.iter().enumerate() {
            let heard = member.messages.listens.iter().filter(|l| {
                !l.answers && listening(l, &member.allowed) != Listening::Off && self.topics.problem(l).is_none()
            });
            // Other major versions of a topic are skipped when they come.
            let heard: Vec<_> = heard.map(|l| (l.topic.to_string(), l.version.0)).collect();
            if !heard.is_empty() {
                let (hub, versions) = (self.clone(), heard.clone());
                let hear = move |message: &Message| {
                    if !versions.contains(&(message.topic.clone(), message.version.0)) {
                        return Ok(());
                    }
                    let host = hub.host(n, Some(message));
                    hub.members[n].listener.hear(message, &host).map_err(|e| e.0)
                };
                let topics = heard.into_iter().map(|(topic, _)| topic).collect();
                bus.subscribe(Subscription { name: member.name.clone(), topics, hear: Arc::new(hear) })
                    .map_err(|e| e.to_string())?;
            }
            let hub = self.clone();
            std::thread::spawn(move || {
                let host = hub.host(n, None);
                let started = catch_unwind(AssertUnwindSafe(|| hub.members[n].listener.start(&host)));
                if started.is_err() {
                    eprintln!("[messages] {} stopped working: it panicked", hub.members[n].name);
                }
            });
        }
        Ok(())
    }

    fn host(self: &Arc<Self>, member: usize, cause: Option<&Message>) -> MemberHost {
        MemberHost { hub: self.clone(), member, cause: cause.cloned(), proposed: AtomicU32::new(0) }
    }

    /// Ask every listener about the finished work of `card`, as it is at `commit`. Ones
    /// that have answered for this commit are not asked again. `stop` ends it early.
    pub fn ask(self: &Arc<Self>, card: TaskId, project: &str, commit: &str, stop: &dyn Fn() -> bool) -> Gate {
        let message = Message::work_finished(card, project, commit);
        let topic = self.topics.find(&message.topic, message.version.0);
        let minutes = topic.and_then(|t| t.gate).map_or(1, |g| g.minutes);
        let mut gate = Gate { answers: self.standing.clone(), wants: vec![] };
        let saved = match store(&*self.board).and_then(|s| s.answers(card, commit).map_err(|e| e.to_string())) {
            Ok(saved) => saved,
            Err(e) => {
                eprintln!("[messages] earlier answers could not be read: {e}");
                vec![]
            }
        };
        let (tell, told) = mpsc::channel();
        let over = Arc::new(AtomicBool::new(false));
        let mut waiting = vec![];
        for (n, member) in self.members.iter().enumerate() {
            let required = member.messages.listens.iter().filter(|l| l.topic == message.topic && l.answers).find_map(|l| {
                match listening(l, &member.allowed) {
                    Listening::Off => None,
                    on => Some(on == Listening::Required),
                }
            });
            let Some(required) = required else { continue };
            let missing = |why: &str| answered(&member.name, required, Err(why.into()));
            let mut said = None;
            match saved.iter().find(|(name, _)| *name == member.name).map(|(_, s)| s) {
                Some(Saved::Final(a)) => {
                    gate.answers.push(Answered { required, ..a.clone() });
                    continue;
                }
                Some(Saved::Asked(child)) => match self.board.get(*child) {
                    Ok(Task { state: TaskState::Done | TaskState::Archived, result: Some(result), history, .. }) => {
                        // A person skipped it, so nobody judged.
                        if history.iter().any(|c| c.reason.as_deref() == Some("skipped by human")) {
                            gate.answers.push(missing("The card that should judge this was skipped."));
                            continue;
                        }
                        said = Some(result);
                    }
                    _ => {
                        gate.answers.push(missing("The card that should judge this did not finish."));
                        continue;
                    }
                },
                None => {}
            }
            let (hub, message, tell, over) = (self.clone(), message.clone(), tell.clone(), over.clone());
            let name = member.name.clone();
            std::thread::spawn(move || {
                let host = hub.host(n, Some(&message));
                let listener = &hub.members[n].listener;
                let made = catch_unwind(AssertUnwindSafe(|| match &said {
                    Some(said) => listener.judge(&message, said, &host),
                    None => listener.answer(&message, &host, &|| over.load(Ordering::Relaxed)),
                }));
                let made = made.unwrap_or_else(|_| Err("It failed with a panic.".into()));
                // Nobody may be waiting any more.
                let _ = tell.send((name, said.is_some(), made));
            });
            waiting.push((member.name.clone(), required));
        }
        let until = Instant::now() + Duration::from_secs(u64::from(minutes) * 60);
        while !waiting.is_empty() && Instant::now() < until && !stop() {
            let Ok((name, judged, made)) = told.recv_timeout(Duration::from_millis(200)) else { continue };
            let Some(at) = waiting.iter().position(|(n, _)| *n == name) else { continue };
            let (_, required) = waiting.remove(at);
            let made = match made {
                Ok(Answer::Ask(card)) if !judged => {
                    gate.wants.push((name, card));
                    continue;
                }
                Ok(Answer::Ask(_)) => Err(ListenError("It wanted to ask for a second time.".into())),
                made => made,
            };
            let answer = answered(&name, required, made);
            // One that failed may do better the next time.
            if answer.stand != Stand::Missing {
                self.save(card, commit, &name, &Saved::Final(answer.clone()));
            }
            gate.answers.push(answer);
        }
        over.store(true, Ordering::Relaxed);
        for (name, required) in waiting {
            gate.answers.push(answered(&name, required, Err("It gave no answer in time.".into())));
        }
        gate.answers.sort_by(|a, b| a.listener.cmp(&b.listener));
        gate
    }

    /// The cards that listeners want, as parts of `card`, with the names of who wants them.
    /// What cannot be had becomes a missing answer.
    pub fn cards_for(&self, gate: &mut Gate, inherited: Option<&str>) -> (Vec<String>, Plan) {
        let mut names = vec![];
        let mut parts = vec![];
        for (name, card) in std::mem::take(&mut gate.wants) {
            let refused = match self.members.iter().find(|m| m.name == name) {
                Some(m) if !m.rights.contains(&Right::Ask) => Some("It may not run cards.".to_string()),
                _ if !card.files.is_empty() => Some("It wanted a card that changes files.".into()),
                _ if parts.len() >= self.limits.max_parts as usize => Some("Too many plugins want a card.".into()),
                _ => self.unknown_provider(&card, inherited),
            };
            match refused {
                Some(why) => self.refuse(gate, &name, &why),
                None => {
                    names.push(name);
                    parts.push(part(card));
                }
            }
        }
        (names, Plan { parts, limits: self.limits })
    }

    /// Note that a listener could not have what it needs to answer.
    pub fn refuse(&self, gate: &mut Gate, name: &str, why: &str) {
        let member = self.members.iter().find(|m| m.name == name);
        let required = member.is_some_and(|m| {
            m.messages.listens.iter().any(|l| l.answers && listening(l, &m.allowed) == Listening::Required)
        });
        gate.answers.push(answered(name, required, Err(why.into())));
    }

    pub fn save(&self, card: TaskId, commit: &str, listener: &str, answer: &Saved) {
        let saved = store(&*self.board).and_then(|s| {
            s.save_answer(card, commit, listener, answer).map_err(|e: KanbanError| e.to_string())
        });
        if let Err(e) = saved {
            eprintln!("[messages] the answer of {listener} could not be kept: {e}");
        }
    }

    fn unknown_provider(&self, card: &NewCard, inherited: Option<&str>) -> Option<String> {
        let wanted = card.provider.as_deref()?;
        (Some(wanted) != inherited && !self.providers.iter().any(|p| p == wanted))
            .then(|| format!("It may not use a provider called '{}'.", mark_invisible(wanted)))
    }
}

fn part(card: NewCard) -> Part {
    let NewCard { title, prompt, files, reads, provider } = card;
    Part { title: mark_invisible(&title).replace('\n', " "), prompt: mark_invisible(&prompt), files, reads, provider }
}

/// An answer as it is kept and shown.
fn answered(name: &str, required: bool, made: Result<Answer, ListenError>) -> Answered {
    let fit = |text: String| mark_invisible(&text.chars().take(MAX_ANSWER).collect::<String>());
    let (stand, reason, advice) = match made {
        Ok(Answer::Pass) => (Stand::Pass, String::new(), None),
        Ok(Answer::NotMine) => (Stand::NotMine, String::new(), None),
        Ok(Answer::Concern { reason, advice }) => (Stand::Concern, reason, advice),
        Ok(Answer::Object { reason, advice }) => (Stand::Object, reason, advice),
        Ok(Answer::Ask(_)) => (Stand::Missing, "It wants to run a card.".into(), None),
        Err(e) => (Stand::Missing, e.0, None),
    };
    Answered { listener: name.into(), stand, reason: fit(reason), advice: fit(advice.unwrap_or_default()), required }
}

/// What one plugin is lent while it deals with one message.
struct MemberHost {
    hub: Arc<Hub>,
    member: usize,
    cause: Option<Message>,
    proposed: AtomicU32,
}

impl MemberHost {
    fn me(&self) -> &Member {
        &self.hub.members[self.member]
    }

    fn may(&self, right: Right) -> Result<(), String> {
        if self.me().rights.contains(&right) {
            return Ok(());
        }
        Err(format!("{} may not {}", self.me().name, right.in_words()))
    }

    fn branch(&self, card: TaskId) -> Result<(Arc<dyn Workspace>, Branch), String> {
        self.may(Right::Work)?;
        let task = self.hub.board.get(card).map_err(|e| e.to_string())?;
        let work = task.work.ok_or("the card works on no files")?;
        let workspace = self.hub.workspace.clone().ok_or("there are no projects")?;
        Ok((workspace, Branch { project: work.project, card, parent: None }))
    }
}

impl Host for MemberHost {
    fn publish(&self, topic: &str, data: Value) -> Result<(), String> {
        let me = self.me();
        let declared = me.messages.publishes.iter().find(|t| t.name == topic && t.gate.is_none());
        let declared = declared.ok_or_else(|| format!("{} did not declare that it publishes this", me.name))?;
        let data = data.as_object().cloned().ok_or("a message needs fields")?;
        declared.check(&data)?;
        let hops = self.cause.as_ref().map_or(0, |c| c.hops + 1);
        if hops > MAX_HOPS {
            return Err(format!("{topic} was not published: too many messages led to it, so it may be a loop"));
        }
        {
            let mut all = self.hub.published.lock().unwrap_or_else(PoisonError::into_inner);
            all.resize_with(self.hub.members.len(), VecDeque::new);
            let mine = &mut all[self.member];
            while mine.front().is_some_and(|at| at.elapsed() > Duration::from_secs(60)) {
                mine.pop_front();
            }
            if mine.len() >= MAX_PER_MINUTE {
                return Err(format!("{} publishes too much", me.name));
            }
            mine.push_back(Instant::now());
        }
        let message = Message {
            id: Uuid::new_v4(),
            topic: topic.into(),
            version: declared.version,
            source: me.name.clone(),
            at: Timestamp::now(),
            cause: self.cause.as_ref().map(|c| c.id),
            hops,
            data,
        };
        self.hub.bus.get().ok_or("no message bus is turned on")?.publish(&message).map_err(|e| e.to_string())
    }

    fn card(&self, id: TaskId) -> Result<CardInfo, String> {
        self.may(Right::Cards)?;
        self.hub.board.get(id).map(info).map_err(|e| e.to_string())
    }

    fn cards(&self, states: &[TaskState]) -> Result<Vec<CardInfo>, String> {
        self.may(Right::Cards)?;
        let query = TaskQuery { states: Some(states.to_vec()), ..Default::default() };
        Ok(self.hub.board.list(&query).map_err(|e| e.to_string())?.into_iter().map(info).collect())
    }

    fn work(&self, card: TaskId) -> Result<WorkInfo, String> {
        let (workspace, branch) = self.branch(card)?;
        let changes = workspace.changes(&branch).map_err(|e| e.to_string())?.ok_or("the card has changed nothing")?;
        // It is asked about one commit, and must not judge another.
        let asked = self.cause.as_ref().filter(|m| m.card() == Some(card)).and_then(|m| m.text("commit"));
        if asked.is_some_and(|commit| commit != changes.commit) {
            return Err("the work has changed since".into());
        }
        Ok(WorkInfo { files: changes.files, diff: changes.diff, truncated: changes.truncated })
    }

    fn text(&self, card: TaskId, path: &str) -> Result<Option<String>, String> {
        let (workspace, branch) = self.branch(card)?;
        workspace.text(&branch, path).map_err(|e| e.to_string())
    }

    fn test(&self, project: &str) -> Result<Option<Tested>, String> {
        self.may(Right::Tests)?;
        let Some(checks) = self.hub.checks.as_ref() else { return Ok(None) };
        let workspace = self.hub.workspace.as_ref().ok_or("there are no projects")?;
        let measured = checks.merged(&**workspace, project, &|| false).map_err(|e| e.to_string())?;
        let measured = match measured {
            Ok(measured) => measured,
            Err(CheckError::Impossible(_) | CheckError::NoTests) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        Ok(Some(Tested { passed: measured.passed, failed: measured.failed.into_iter().map(|f| f.test).collect() }))
    }

    fn propose(&self, card: NewCard) -> Result<TaskId, String> {
        self.may(Right::Propose)?;
        let cause = self.cause.as_ref().ok_or("a card must follow from a message")?;
        let about = cause.card().ok_or("the message is about no card")?;
        let n = self.proposed.fetch_add(1, Ordering::Relaxed);
        if n >= MAX_PROPOSED {
            return Err("too many cards for one message".into());
        }
        let inherited = self.hub.board.get(about).map_err(|e| e.to_string())?.provider;
        if let Some(why) = self.hub.unknown_provider(&card, inherited.as_deref()) {
            return Err(why);
        }
        let name = &self.me().name;
        store(&*self.hub.board)?
            .follow_up(&format!("{name} {} {n}", cause.id), about, &part(card), &self.hub.limits, format!("plugin:{name}"))
            .map_err(|e| e.to_string())
    }

    fn wait(&self, time: Duration) -> bool {
        std::thread::sleep(time);
        // The program ends without asking anyone.
        true
    }
}

fn info(task: Task) -> CardInfo {
    let since = task.history.last().map_or(task.created_at, |c| c.at.clone());
    let (project, files) = task.work.map_or((None, vec![]), |w| (Some(w.project), w.files));
    CardInfo {
        id: task.id,
        title: task.title,
        waits_for_cards: !task.waiting_for.is_empty() || task.run_when_ready,
        state: task.state,
        prompt: task.prompt,
        result: task.result,
        project,
        files,
        blocked: task.block_reason.map(|b| b.reason),
        since,
    }
}
