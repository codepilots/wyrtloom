//! Delivers announcements inside this process. Each listener has a thread, and the board
//! keeps the messages and how far each listener has come.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;
use wyrtloom_core::bus::{BusError, MessageBus, Status, Subscription};
use wyrtloom_core::kanban::{KanbanBoard, KanbanError};
use wyrtloom_core::messages::{Message, MessageStore};
use wyrtloom_core::types::Timestamp;

/// How long messages are kept.
const KEEP_DAYS: i64 = 30;
/// Messages taken from the board at once.
const BATCH: usize = 50;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// How often to look for messages that the board wrote itself.
    pub look: Duration,
    /// The pause after a first failure. Each further one is twice as long.
    pub pause: Duration,
    /// How often a message is tried before it is given up.
    pub attempts: u32,
}

impl Default for Timing {
    fn default() -> Self {
        Self { look: Duration::from_millis(500), pause: Duration::from_secs(2), attempts: 5 }
    }
}

pub struct LocalBus {
    shared: Arc<Shared>,
}

struct Shared {
    board: Arc<dyn KanbanBoard>,
    timing: Timing,
    status: Mutex<Vec<Status>>,
    /// Counts what was published here, so that listeners need not wait for the next look.
    news: Mutex<u64>,
    bell: Condvar,
}

impl LocalBus {
    /// `board` must keep messages. Old ones are deleted now and then once a day.
    pub fn new(board: Arc<dyn KanbanBoard>, timing: Timing) -> Result<Self, BusError> {
        let shared = Arc::new(Shared {
            board,
            timing,
            status: Mutex::default(),
            news: Mutex::default(),
            bell: Condvar::new(),
        });
        shared.store()?;
        let weak = Arc::downgrade(&shared);
        std::thread::spawn(move || {
            while let Some(shared) = weak.upgrade() {
                let before = Timestamp(Timestamp::now().0 - chrono::Duration::days(KEEP_DAYS));
                if let Err(e) = shared.store().and_then(|s| s.forget(&before).map_err(kept)) {
                    eprintln!("[messages] old messages could not be deleted: {e}");
                }
                drop(shared);
                std::thread::sleep(Duration::from_secs(24 * 60 * 60));
            }
        });
        Ok(Self { shared })
    }
}

fn kept(e: KanbanError) -> BusError {
    BusError::Store(e.to_string())
}

impl MessageBus for LocalBus {
    fn publish(&self, message: &Message) -> Result<(), BusError> {
        self.shared.store()?.post(message).map_err(kept)?;
        *self.shared.news.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.shared.bell.notify_all();
        Ok(())
    }

    fn subscribe(&self, subscription: Subscription) -> Result<(), BusError> {
        let name = subscription.name.clone();
        {
            let mut status = self.shared.status.lock().unwrap_or_else(PoisonError::into_inner);
            if status.iter().any(|s| s.name == name) {
                return Err(BusError::Twice(name));
            }
            status.push(Status { name: name.clone(), ..Default::default() });
        }
        let store = self.shared.store()?;
        let at = match store.position(&name).map_err(kept)? {
            Some(at) => at,
            // Saved at once, so that nothing is lost if the program stops before the first.
            None => {
                let newest = store.newest().map_err(kept)?;
                store.set_position(&name, newest).map_err(kept)?;
                newest
            }
        };
        let shared = Arc::downgrade(&self.shared);
        std::thread::spawn(move || {
            let mut at = at;
            while let Some(shared) = shared.upgrade() {
                at = shared.deliver(&subscription, at);
            }
        });
        Ok(())
    }

    fn status(&self) -> Vec<Status> {
        self.shared.status.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl Shared {
    fn store(&self) -> Result<&dyn MessageStore, BusError> {
        self.board.messages().ok_or_else(|| BusError::Store("this board keeps no messages".into()))
    }

    fn note(&self, name: &str, change: impl FnOnce(&mut Status)) {
        let mut all = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(status) = all.iter_mut().find(|s| s.name == name) {
            change(status);
        }
    }

    /// Give the listener what there is after `at`, or wait a little. Returns how far it is.
    fn deliver(&self, to: &Subscription, mut at: i64) -> i64 {
        let heard = *self.news.lock().unwrap_or_else(PoisonError::into_inner);
        let found = self.store().and_then(|s| s.after(at, &to.topics, BATCH).map_err(kept));
        let messages = match found {
            Ok(messages) => messages,
            Err(e) => {
                self.note(&to.name, |s| s.failing = Some(e.to_string()));
                vec![]
            }
        };
        if messages.is_empty() {
            let news = self.news.lock().unwrap_or_else(PoisonError::into_inner);
            if *news == heard {
                let _ = self.bell.wait_timeout(news, self.timing.look);
            }
            return at;
        }
        for (number, message) in messages {
            let mut pause = self.timing.pause;
            for attempt in 1..=self.timing.attempts {
                let made = catch_unwind(AssertUnwindSafe(|| (to.hear)(&message)));
                match made.unwrap_or_else(|_| Err("it panicked".into())) {
                    Ok(()) => {
                        self.note(&to.name, |s| s.failing = None);
                        break;
                    }
                    Err(why) => {
                        let last = attempt == self.timing.attempts;
                        eprintln!(
                            "[messages] {} failed on {} ({}): {why}{}",
                            to.name, message.topic, message.id, if last { "; given up" } else { "" }
                        );
                        self.note(&to.name, |s| {
                            s.failing = Some(why);
                            s.skipped += u64::from(last);
                        });
                        if !last {
                            std::thread::sleep(pause);
                            pause *= 2;
                        }
                    }
                }
            }
            at = number;
            // If this fails the message comes again after a restart, which is allowed.
            if let Err(e) = self.store().and_then(|s| s.set_position(&to.name, at).map_err(kept)) {
                self.note(&to.name, |s| s.failing = Some(e.to_string()));
            }
        }
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_kanban_sqlite::SqliteKanbanBoard;
    use std::time::Instant;
    use wyrtloom_core::bus::Hear;

    const FAST: Timing = Timing { look: Duration::from_millis(5), pause: Duration::from_millis(1), attempts: 3 };

    fn message(n: i64) -> Message {
        let text = serde_json::json!({
            "id": uuid::Uuid::new_v4(), "topic": if n < 0 { "other" } else { "t" }, "version": [1, 0],
            "source": "s", "at": Timestamp::now(), "data": { "n": n }
        });
        serde_json::from_value(text).unwrap()
    }

    type Seen = Arc<Mutex<Vec<i64>>>;

    fn hears(bus: &LocalBus, name: &str, answer: fn(i64) -> Result<(), String>) -> Seen {
        let seen = Seen::default();
        let into = seen.clone();
        let hear: Hear = Arc::new(move |m| {
            let n = m.number("n").unwrap();
            into.lock().unwrap().push(n);
            answer(n)
        });
        bus.subscribe(Subscription { name: name.into(), topics: vec!["t".into()], hear }).unwrap();
        seen
    }

    fn wait(seen: &Seen, count: usize) -> Vec<i64> {
        let until = Instant::now() + Duration::from_secs(5);
        while seen.lock().unwrap().len() < count && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        seen.lock().unwrap().clone()
    }

    #[test]
    fn each_gets_its_topics_in_order_and_goes_on_after_a_restart() {
        let board = Arc::new(SqliteKanbanBoard::in_memory().unwrap());
        let bus = LocalBus::new(board.clone(), FAST).unwrap();
        bus.publish(&message(1)).unwrap();
        let seen = hears(&bus, "a", |_| Ok(()));
        for n in [2, -5, 3] {
            bus.publish(&message(n)).unwrap();
        }
        // Written by the board itself, so that nobody rings the bell.
        board.messages().unwrap().post(&message(4)).unwrap();
        assert_eq!(wait(&seen, 3), [2, 3, 4], "not what was before it came");
        assert!(matches!(bus.subscribe(Subscription { name: "a".into(), topics: vec![], hear: Arc::new(|_| Ok(())) }), Err(BusError::Twice(_))));
        let store = board.messages().unwrap();
        while store.position("a").unwrap() != Some(store.newest().unwrap()) {
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(bus);
        std::thread::sleep(Duration::from_millis(50));
        store.post(&message(6)).unwrap();
        let bus = LocalBus::new(board.clone(), FAST).unwrap();
        assert_eq!(wait(&hears(&bus, "a", |_| Ok(())), 1), [6]);
    }

    #[test]
    fn one_that_fails_is_tried_again_and_then_left_behind() {
        let bus = LocalBus::new(Arc::new(SqliteKanbanBoard::in_memory().unwrap()), FAST).unwrap();
        let bad = hears(&bus, "bad", |n| if n == 1 { Err("no".into()) } else { Ok(()) });
        let worse = hears(&bus, "worse", |n| if n == 1 { panic!("oh") } else { Ok(()) });
        let good = hears(&bus, "good", |_| Ok(()));
        bus.publish(&message(1)).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while bus.status().iter().filter(|s| s.skipped == 1).count() < 2 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(bus.status()[0].failing.as_deref(), Some("no"));
        assert_eq!(bus.status()[1].failing.as_deref(), Some("it panicked"));
        bus.publish(&message(2)).unwrap();
        for seen in [&bad, &worse] {
            assert_eq!(wait(seen, 4), [1, 1, 1, 2]);
        }
        assert_eq!(wait(&good, 2), [1, 2]);
    }
}
