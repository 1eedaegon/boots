//! How much each organization used of what is counted, such as tokens or messages.
//!
//! It does not go through flows: many records at once would wait for one total, and each
//! would leave a run behind. A record is a row of its own, and those that come at the same
//! time are written together. The sweep adds them up by the hour.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::engine::{Fallible, Fault};
use crate::store::{Store, StoreError};

pub(crate) const HOUR_MS: i64 = 3_600_000;
/// How many records are written together at most, and how many may wait to be.
const MOST_TOGETHER: usize = 1_000;
const MOST_WAITING: usize = 20_000;
/// How long they may take. Else one connection that died would hold up all that wait.
const WRITTEN_WITHIN: Duration = Duration::from_secs(20);
/// So that nobody's total overflows.
const LARGEST: i64 = 1_000_000_000_000;
const LONGEST: usize = 200;
/// How far the clock of whoever says when it was may be ahead.
const AHEAD_MS: i64 = 300_000;

/// Something used: `amount` of `metric`, such as 1200 of `tokens`.
#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    /// The organization or, in an app without them, the account.
    pub owner: String,
    pub metric: String,
    pub amount: i64,
    /// What it is counted once by, such as the id of the request, however often it is recorded.
    pub key: String,
    /// When it was, in milliseconds since the epoch; now if left out.
    pub at: Option<i64>,
}

impl Usage {
    pub fn new(owner: &str, metric: &str, amount: i64, key: &str) -> Self {
        Self { owner: owner.to_owned(), metric: metric.to_owned(), amount, key: key.to_owned(), at: None }
    }

    /// For what was used earlier.
    pub fn at(self, at: i64) -> Self {
        Self { at: Some(at), ..self }
    }

    fn sound(&self, now: i64) -> Result<(), &'static str> {
        let texts = [&self.owner, &self.metric, &self.key];
        if texts.iter().any(|text| text.is_empty() || text.len() > LONGEST || text.contains('\0')) {
            return Err("the owner, the metric and the key of what is used have 1 to 200 bytes");
        }
        if !(1..=LARGEST).contains(&self.amount) {
            return Err("the amount used is from 1 to 10^12");
        }
        if self.at.is_some_and(|at| at < 0 || at > now + AHEAD_MS) {
            return Err("what is used was used before now");
        }
        Ok(())
    }
}

/// What an owner used of a metric in an hour, so far.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageHour {
    pub owner: String,
    pub metric: String,
    /// When the hour began, in milliseconds since the epoch.
    pub hour: i64,
    pub amount: i64,
    /// Higher each time any hour changes, so what changed since is found by it.
    pub changed: i64,
}

type Said = Result<bool, String>;

#[derive(Default)]
struct Queue {
    waiting: VecDeque<(Usage, oneshot::Sender<Said>)>,
    /// Whether some task is writing what waits.
    writing: bool,
}

/// Writes what is recorded at the same time together.
#[derive(Clone)]
pub(crate) struct Recorder {
    store: Arc<dyn Store>,
    queue: Arc<Mutex<Queue>>,
}

/// Lets another task write if this one breaks. If it ended well, one may write already, and two
/// at once do no harm.
struct Writing<'a>(&'a Recorder);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        let mut queue = self.0.queue();
        queue.writing = false;
        if std::thread::panicking() {
            // Those who wait hear of it, as nobody may come to write theirs.
            queue.waiting.clear();
        }
    }
}

impl Recorder {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store, queue: Arc::default() }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records `usage`, and says once it is kept whether its key is new. After an error it
    /// may be kept or not: recording it again with the same key is right in both cases.
    pub async fn record(&self, usage: Usage, now: i64) -> Fallible<bool> {
        usage.sound(now).map_err(|why| Fault::new(400, why))?;
        let usage = Usage { at: usage.at.or(Some(now)), ..usage };
        let (told, hears) = oneshot::channel();
        let first = {
            let mut queue = self.queue();
            if queue.waiting.len() >= MOST_WAITING {
                return Err(Fault::new(503, "too much is recorded at once; try again in a moment"));
            }
            queue.waiting.push_back((usage, told));
            !std::mem::replace(&mut queue.writing, true)
        };
        if first {
            let recorder = self.clone();
            tokio::spawn(async move { recorder.write().await });
        }
        // Nobody answers if the task that wrote it broke.
        let said = hears.await.unwrap_or_else(|_| Err("it was not written".to_owned()));
        said.map_err(|why| StoreError::Failed(why).into())
    }

    /// Writes what waits until nothing does.
    async fn write(&self) {
        let _writing = Writing(self);
        loop {
            let (usages, tell): (Vec<_>, Vec<_>) = {
                let mut queue = self.queue();
                if queue.waiting.is_empty() {
                    // While nobody can add to it, so that whoever does next writes it.
                    queue.writing = false;
                    return;
                }
                let count = queue.waiting.len().min(MOST_TOGETHER);
                queue.waiting.drain(..count).unzip()
            };
            let done = timeout(WRITTEN_WITHIN, self.store.record(usages)).await;
            let done = done.map_err(|_| "it took too long".to_owned()).and_then(|done| done.map_err(|e| e.to_string()));
            for (nth, tell) in tell.into_iter().enumerate() {
                let new = done.as_ref().map(|new| new.get(nth).copied().unwrap_or(false));
                // Whoever asked may be gone.
                let _ = tell.send(new.map_err(Clone::clone));
            }
        }
    }
}

/// What is left of `limit` after `used`, if anything is.
pub(crate) fn left(metric: &str, used: i64, limit: i64) -> Result<i64, String> {
    if used < limit { Ok(limit - used) } else { Err(format!("the limit of {limit} {metric} is used up")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Batch, Doc, Event, Key, Listed, Memory, Old, Stored, Told};

    #[tokio::test]
    async fn what_makes_no_sense_is_not_recorded() {
        let recorder = Recorder::new(Arc::new(Memory::default()));
        let sound = Usage::new("acme", "tokens", 1, "k");
        for odd in [
            Usage { amount: 0, ..sound.clone() },
            Usage { amount: -5, ..sound.clone() },
            Usage { amount: LARGEST + 1, ..sound.clone() },
            Usage { key: String::new(), ..sound.clone() },
            Usage { owner: "a\0".to_owned(), ..sound.clone() },
            Usage { metric: "x".repeat(201), ..sound.clone() },
            sound.clone().at(-1),
            sound.clone().at(1_000 + AHEAD_MS + 1),
        ] {
            assert_eq!(recorder.record(odd.clone(), 1_000).await.unwrap_err().status, 400, "{odd:?}");
        }
        assert!(recorder.record(sound, 1_000).await.unwrap());
    }

    #[tokio::test]
    async fn a_file_holds_what_was_used_and_one_of_before_is_read() {
        let memory = Memory::default();
        memory.record(vec![Usage::new("acme", "tokens", 2, "a").at(5)]).await.unwrap();
        memory.add_up(7, 10).await.unwrap();
        memory.record(vec![Usage::new("acme", "tokens", 3, "b").at(6)]).await.unwrap();
        let again = Memory::of(&memory.told().unwrap().unwrap()).unwrap();
        assert_eq!(again.used("acme", "tokens", 0).await.unwrap(), 5);
        assert_eq!(again.record(vec![Usage::new("acme", "tokens", 2, "a").at(5)]).await.unwrap(), [false]);
        assert_eq!(Memory::of("[[],[]]").unwrap().used("acme", "tokens", 0).await.unwrap(), 0);
    }

    /// Does not answer, or breaks.
    struct Odd(bool, Memory);

    impl Store for Odd {
        fn record(&self, _: Vec<Usage>) -> Stored<'_, Vec<bool>> {
            assert!(!self.0, "it breaks");
            Box::pin(std::future::pending())
        }
        fn get<'a>(&'a self, keys: &'a [Key]) -> Stored<'a, Vec<Doc>> {
            self.1.get(keys)
        }
        fn commit(&self, batch: Batch) -> Stored<'_, bool> {
            self.1.commit(batch)
        }
        fn list<'a>(&'a self, of: Listed<'a>) -> Stored<'a, Vec<(String, Doc)>> {
            self.1.list(of)
        }
        fn due(&self, now: i64, limit: i64) -> Stored<'_, Vec<String>> {
            self.1.due(now, limit)
        }
        fn events(&self, told: Told) -> Stored<'_, Vec<Event>> {
            self.1.events(told)
        }
        fn remove<'a>(&'a self, old: Old<'a>) -> Stored<'a, i64> {
            self.1.remove(old)
        }
        fn add_up(&self, now: i64, limit: i64) -> Stored<'_, i64> {
            self.1.add_up(now, limit)
        }
        fn used<'a>(&'a self, owner: &'a str, metric: &'a str, since: i64) -> Stored<'a, i64> {
            self.1.used(owner, metric, since)
        }
        fn hours(&self, changed: i64, limit: i64) -> Stored<'_, Vec<UsageHour>> {
            self.1.hours(changed, limit)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn who_records_hears_if_the_store_hangs_or_breaks() {
        for breaks in [false, true] {
            let recorder = Recorder::new(Arc::new(Odd(breaks, Memory::default())));
            let all = (0..MOST_TOGETHER + 5).map(|nth| {
                let usage = Usage::new("acme", "tokens", 1, &nth.to_string());
                recorder.record(usage, 1_000)
            });
            let heard = futures_util::future::join_all(all).await;
            assert!(heard.iter().all(|heard| heard.as_ref().is_err_and(|fault| fault.status == 503)));
        }
    }
}
