//! The same model at several providers, in the order in which they are to be used. A call
//! only goes on to the next one if the credit at the one before is used up, or the limit
//! that a person set for it is reached. See `docs/choosing-models.md`.

use crate::logger::CallLogger;
use crate::provider::LlmProvider;
use crate::types::{ModelId, Timestamp};
use chrono::{Datelike, NaiveTime, Utc};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a provider without credit is left alone. New credit is noticed after that.
const TRY_AGAIN: Duration = Duration::from_secs(60 * 60);

/// One provider in the order.
pub struct Place {
    /// The provider's name, as in the call log.
    pub name: String,
    pub model: ModelId,
    pub provider: Arc<dyn LlmProvider>,
    /// Most US dollars to spend on this model here in a calendar month (UTC).
    pub limit_usd: Option<u32>,
    used_up: Mutex<Option<Instant>>,
}

impl Place {
    pub fn new(name: String, model: ModelId, provider: Arc<dyn LlmProvider>, limit_usd: Option<u32>) -> Self {
        Self { name, model, provider, limit_usd, used_up: Mutex::default() }
    }

    /// Why no call may go here now, if so.
    pub(crate) fn closed(&self, log: &dyn CallLogger) -> Option<String> {
        if self.used_up().is_some_and(|since| since.elapsed() < TRY_AGAIN) {
            return Some("the credit there is used up".into());
        }
        let limit = self.limit_usd?;
        // A limit that cannot be checked must not be passed.
        let Ok(spent) = log.spent(&self.name, &self.model, &this_month()) else {
            return Some("what was spent there could not be read, so your limit cannot be kept".into());
        };
        if spent.microdollars >= i64::from(limit) * 1_000_000 {
            return Some(format!("your limit of ${limit} for this month is reached"));
        }
        spent.and_more.then(|| format!("the cost of a call there is not known, so your limit of ${limit} cannot be kept"))
    }

    pub(crate) fn mark_used_up(&self) {
        *self.used_up() = Some(Instant::now());
    }

    fn used_up(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.used_up.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// When this month started.
fn this_month() -> Timestamp {
    let today = Utc::now().date_naive();
    Timestamp(today.with_day(1).unwrap_or(today).and_time(NaiveTime::MIN).and_utc())
}
