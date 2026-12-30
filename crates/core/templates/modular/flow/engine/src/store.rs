//! Where everything is kept: documents with a version, and the events told of
//! them. All a store does is read, and commit a batch whole if nothing the batch
//! was worked out from has changed since. Everything else (one start per key,
//! one run per event, no lost update) is made of that.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::engine::SIGNALS;
use crate::run::RUNS;
use crate::usage::{HOUR_MS, Usage, UsageHour};

/// How long an id may be, in bytes, so that a store can have an index of them.
const LONGEST_ID: usize = 1_000;

#[derive(Debug)]
pub enum StoreError {
    /// The store itself failed; it may well work in a moment.
    Failed(String),
    /// What it was given can never be kept.
    Unfit(&'static str),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(why) => write!(f, "the store failed: {why}"),
            Self::Unfit(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for StoreError {}

pub type Stored<'a, T> = BoxFuture<'a, Result<T, StoreError>>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Key {
    pub kind: String,
    pub id: String,
}

impl Key {
    pub fn new(kind: &str, id: &str) -> Self {
        Self { kind: kind.to_owned(), id: id.to_owned() }
    }

    /// Whether every store can keep something under it.
    pub fn fits(&self) -> bool {
        self.id.len() <= LONGEST_ID && !self.id.contains('\0')
    }
}

/// Whether every store can keep `value`: PostgreSQL has no text with a zero byte.
pub(crate) fn fits(value: &Value) -> Result<(), StoreError> {
    let sound = |text: &str| !text.contains('\0');
    let whole = match value {
        Value::String(text) => sound(text),
        Value::Array(items) => return items.iter().try_for_each(fits),
        Value::Object(map) => {
            map.values().try_for_each(fits)?;
            map.keys().all(|key| sound(key))
        }
        _ => true,
    };
    if whole { Ok(()) } else { Err(StoreError::Unfit("a text has a zero byte in it")) }
}

/// A document as kept. One never written is version 0; one deleted has no body.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Doc {
    pub version: i64,
    pub owner: String,
    pub body: Option<Value>,
    /// When a run is to be looked at again, in milliseconds since the epoch.
    pub due_at: Option<i64>,
    /// When it was written last.
    #[serde(default)]
    pub at: i64,
}

/// What is removed because it is not kept any longer.
#[derive(Debug, Clone)]
pub struct Old<'a> {
    pub what: What<'a>,
    /// Only what was written before then.
    pub before: i64,
    pub now: i64,
    pub limit: i64,
}

#[derive(Debug, Clone)]
pub enum What<'a> {
    /// The documents of a kind, except runs of these flows. Of runs only those that ended, and
    /// of signals only those that a run got. That they were there is still known.
    Docs(&'a str, Vec<&'a str>),
    /// The same for runs of this flow only.
    RunsOf(&'a str),
    /// Whatever is known of documents of these kinds that are not there any more.
    Removed(Vec<&'a str>),
    Events,
    /// Records of usage that were added to their hour.
    Usage,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: i64,
    pub at: i64,
    /// Such as `note.created`.
    pub name: String,
    /// The record it is about.
    pub kind: String,
    pub id: String,
    /// The account that brought it about.
    pub by: String,
    /// The run that did, if one did.
    pub run: Option<String>,
    pub data: Value,
}

/// What is committed together, if every document in `expect` still has its version.
#[derive(Debug, Default)]
pub struct Batch {
    pub expect: Vec<(Key, i64)>,
    /// Each with the version it will have.
    pub put: Vec<(Key, Doc)>,
    /// Their `seq` is given by the store.
    pub events: Vec<Event>,
}

/// Which documents are listed: those that are there, newest id first.
#[derive(Debug, Clone, Default)]
pub struct Listed<'a> {
    pub kind: &'a str,
    pub owner: Option<&'a str>,
    /// Only those that have all of this in them.
    pub having: Option<&'a Map<String, Value>>,
    /// Only from below this id.
    pub before: Option<&'a str>,
    pub limit: i64,
}

/// Which events are read.
#[derive(Debug, Clone, Default)]
pub struct Told {
    pub of: Option<Key>,
    pub after: i64,
    pub limit: i64,
}

pub trait Store: Send + Sync {
    /// The documents under `keys`, in the same order.
    fn get<'a>(&'a self, keys: &'a [Key]) -> Stored<'a, Vec<Doc>>;
    /// Whether `batch` was committed; if not, something it expected has changed.
    fn commit(&self, batch: Batch) -> Stored<'_, bool>;
    fn list<'a>(&'a self, of: Listed<'a>) -> Stored<'a, Vec<(String, Doc)>>;
    /// The runs to be looked at by `now`, the longest due first.
    fn due(&self, now: i64, limit: i64) -> Stored<'_, Vec<String>>;
    fn events(&self, told: Told) -> Stored<'_, Vec<Event>>;

    /// Removes up to `limit` of what is old, and says how much it was.
    fn remove<'a>(&'a self, old: Old<'a>) -> Stored<'a, i64>;

    /// Keeps `usages`, each with its time, and says of each whether its key is new to its owner.
    fn record(&self, usages: Vec<Usage>) -> Stored<'_, Vec<bool>>;
    /// Adds up to `limit` of the records to the hours they are of, at `now`, and says how many it was.
    fn add_up(&self, now: i64, limit: i64) -> Stored<'_, i64>;
    /// All that `owner` used of `metric` from the hour `since` on, added up or not.
    fn used<'a>(&'a self, owner: &'a str, metric: &'a str, since: i64) -> Stored<'a, i64>;
    /// The hours that changed after `changed`, in that order.
    fn hours(&self, changed: i64, limit: i64) -> Stored<'_, Vec<UsageHour>>;
}

/// Keeps everything in this process, for tests and a first look.
#[derive(Default)]
pub struct Memory(Mutex<Kept>);

#[derive(Default)]
struct Kept {
    docs: BTreeMap<Key, Doc>,
    events: Vec<Event>,
    metered: Metered,
    /// Whether it changed since it was last told whole.
    changed: bool,
}

/// Whether nobody needs it any more: it is a run that ended, a signal that a run got, or
/// neither.
fn is_over(kind: &str, body: &Value) -> bool {
    match kind {
        RUNS => body["state"] == "done" || body["state"] == "failed",
        SIGNALS => body.get("told").is_some() && body.get("waits").is_some(),
        _ => true,
    }
}

impl Kept {
    fn remove(&mut self, old: &Old<'_>) -> i64 {
        let limit = usize::try_from(old.limit).unwrap_or(0);
        let count = match &old.what {
            What::Docs(kind, except) => self
                .empty(old, limit, |key, body| key.kind == *kind && !except.iter().any(|flow| body["flow"] == *flow)),
            What::RunsOf(flow) => self.empty(old, limit, |key, body| key.kind == RUNS && body["flow"] == *flow),
            What::Removed(kinds) => {
                let gone = |(key, doc): &(&Key, &Doc)| {
                    doc.body.is_none() && doc.at < old.before && kinds.contains(&key.kind.as_str())
                };
                let gone: Vec<Key> = self.docs.iter().filter(gone).take(limit).map(|(key, _)| key.clone()).collect();
                self.docs.retain(|key, _| !gone.contains(key));
                gone.len()
            }
            What::Events => {
                // The last one stays, as the next is numbered after it.
                let most = limit.min(self.events.len().saturating_sub(1));
                let count = self.events.iter().take(most).take_while(|event| event.at < old.before).count();
                self.events.drain(..count);
                count
            }
            What::Usage => {
                let records = &mut self.metered.records;
                let was = records.len();
                let mut left = limit;
                records.retain(|record| {
                    let stays = left == 0 || record.added_at.is_none_or(|at| at >= old.before);
                    left -= usize::from(!stays);
                    stays
                });
                was - records.len()
            }
        };
        i64::try_from(count).unwrap_or(i64::MAX)
    }

    /// Deletes the documents that are old, over and among `of`.
    fn empty(&mut self, old: &Old<'_>, limit: usize, of: impl Fn(&Key, &Value) -> bool) -> usize {
        let is_old = |(key, doc): &(&Key, &mut Doc)| {
            let body = doc.body.as_ref();
            doc.at < old.before && body.is_some_and(|body| of(key, body) && is_over(&key.kind, body))
        };
        let emptied = self.docs.iter_mut().filter(is_old).take(limit).map(|(_, doc)| {
            *doc = Doc { version: doc.version + 1, owner: doc.owner.clone(), at: old.now, ..Doc::default() };
        });
        emptied.count()
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Metered {
    /// By owner and key.
    records: Vec<Record>,
    hours: Vec<Hour>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    owner: String,
    key: String,
    metric: String,
    amount: i64,
    at: i64,
    /// When it was added to its hour, if it was.
    added_at: Option<i64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Hour {
    owner: String,
    metric: String,
    hour: i64,
    amount: i64,
    changed: i64,
}

impl Metered {
    fn record(&mut self, usage: Usage) -> bool {
        let Usage { owner, metric, amount, key, at } = usage;
        let new = !self.records.iter().any(|one| one.owner == owner && one.key == key);
        if new {
            self.records.push(Record { owner, key, metric, amount, at: at.unwrap_or_default(), added_at: None });
        }
        new
    }

    fn add_up(&mut self, now: i64, limit: usize) -> i64 {
        let mut count = 0;
        for record in self.records.iter_mut().filter(|record| record.added_at.is_none()).take(limit) {
            let hour = record.at - record.at % HOUR_MS;
            let changed = self.hours.iter().map(|hour| hour.changed).max().unwrap_or(0) + 1;
            let same = |one: &&mut Hour| one.owner == record.owner && one.metric == record.metric && one.hour == hour;
            match self.hours.iter_mut().find(same) {
                Some(kept) => (kept.amount, kept.changed) = (kept.amount.saturating_add(record.amount), changed),
                None => {
                    let (owner, metric) = (record.owner.clone(), record.metric.clone());
                    self.hours.push(Hour { owner, metric, hour, amount: record.amount, changed });
                }
            }
            (record.added_at, count) = (Some(now), count + 1);
        }
        count
    }
}

/// All of it as text: documents, events and, since there is any, what was used.
#[derive(Deserialize)]
#[serde(untagged)]
enum Whole {
    Metered(Vec<(Key, Doc)>, Vec<Event>, Metered),
    Before(Vec<(Key, Doc)>, Vec<Event>),
}

impl Memory {
    /// What another told whole.
    pub fn of(text: &str) -> Result<Self, StoreError> {
        let whole = serde_json::from_str(text).map_err(|error| StoreError::Failed(error.to_string()))?;
        let (docs, events, metered) = match whole {
            Whole::Metered(docs, events, metered) => (docs, events, metered),
            Whole::Before(docs, events) => (docs, events, Metered::default()),
        };
        // Those of before `at` count from now on, as in PostgreSQL.
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let now = i64::try_from(since.as_millis()).unwrap_or(i64::MAX);
        let dated = |(key, doc): (Key, Doc)| (key, Doc { at: if doc.at == 0 { now } else { doc.at }, ..doc });
        Ok(Self(Mutex::new(Kept { docs: docs.into_iter().map(dated).collect(), events, metered, changed: false })))
    }

    /// Tells all it keeps, if that changed since it was last told.
    pub fn told(&self) -> Result<Option<String>, StoreError> {
        self.with(|kept| {
            let changed = std::mem::take(&mut kept.changed);
            changed.then(|| serde_json::to_string(&(kept.docs.iter().collect::<Vec<_>>(), &kept.events, &kept.metered)))
        })?
        .transpose()
        .map_err(|error| StoreError::Failed(error.to_string()))
    }

    fn with<T>(&self, work: impl FnOnce(&mut Kept) -> T) -> Result<T, StoreError> {
        let mut kept = self.0.lock().map_err(|_| StoreError::Failed("poisoned".to_owned()))?;
        Ok(work(&mut kept))
    }
}

/// Whether they are the same to PostgreSQL, where 5 is 5.0.
fn same(one: &Value, other: &Value) -> bool {
    one == other || (one.is_number() && other.is_number() && one.as_f64() == other.as_f64())
}

impl Store for Memory {
    fn get<'a>(&'a self, keys: &'a [Key]) -> Stored<'a, Vec<Doc>> {
        let found = self.with(|kept| keys.iter().map(|key| kept.docs.get(key).cloned().unwrap_or_default()).collect());
        Box::pin(async { found })
    }

    fn commit(&self, batch: Batch) -> Stored<'_, bool> {
        let done = self.with(|kept| {
            let held =
                batch.expect.iter().all(|(key, version)| kept.docs.get(key).map_or(0, |doc| doc.version) == *version);
            if held {
                kept.changed = true;
                kept.docs.extend(batch.put);
                for event in batch.events {
                    let seq = kept.events.last().map_or(0, |event| event.seq) + 1;
                    kept.events.push(Event { seq, ..event });
                }
            }
            held
        });
        Box::pin(async { done })
    }

    fn list<'a>(&'a self, of: Listed<'a>) -> Stored<'a, Vec<(String, Doc)>> {
        let Listed { kind, owner, having, before, limit } = of;
        let has = |body: &Value| {
            having.is_none_or(|all| all.iter().all(|(name, value)| body.get(name).is_some_and(|had| same(had, value))))
        };
        let found = self.with(|kept| {
            let end = match before {
                Some(id) => Bound::Excluded(Key::new(kind, id)),
                None => Bound::Excluded(Key::new(&format!("{kind}\0"), "")),
            };
            kept.docs
                .range((Bound::Included(Key::new(kind, "")), end))
                .rev()
                .filter(|(_, doc)| doc.body.as_ref().is_some_and(has) && owner.is_none_or(|owner| doc.owner == owner))
                .take(usize::try_from(limit).unwrap_or(0))
                .map(|(key, doc)| (key.id.clone(), doc.clone()))
                .collect()
        });
        Box::pin(async { found })
    }

    fn due(&self, now: i64, limit: i64) -> Stored<'_, Vec<String>> {
        let found = self.with(|kept| {
            let mut due: Vec<(i64, String)> = kept
                .docs
                .iter()
                .filter_map(|(key, doc)| Some((doc.due_at.filter(|at| *at <= now)?, key.id.clone())))
                .collect();
            due.sort();
            due.truncate(usize::try_from(limit).unwrap_or(0));
            due.into_iter().map(|(_, id)| id).collect()
        });
        Box::pin(async { found })
    }

    fn events(&self, told: Told) -> Stored<'_, Vec<Event>> {
        let found = self.with(|kept| {
            kept.events
                .iter()
                .filter(|event| event.seq > told.after)
                .filter(|event| told.of.as_ref().is_none_or(|key| key.kind == event.kind && key.id == event.id))
                .take(usize::try_from(told.limit).unwrap_or(0))
                .cloned()
                .collect()
        });
        Box::pin(async { found })
    }

    fn remove<'a>(&'a self, old: Old<'a>) -> Stored<'a, i64> {
        let count = self.with(|kept| {
            let count = kept.remove(&old);
            kept.changed |= count > 0;
            count
        });
        Box::pin(async { count })
    }

    fn record(&self, usages: Vec<Usage>) -> Stored<'_, Vec<bool>> {
        let done = self.with(|kept| {
            kept.changed = true;
            usages.into_iter().map(|usage| kept.metered.record(usage)).collect()
        });
        Box::pin(async { done })
    }

    fn add_up(&self, now: i64, limit: i64) -> Stored<'_, i64> {
        let done = self.with(|kept| {
            let count = kept.metered.add_up(now, usize::try_from(limit).unwrap_or(0));
            kept.changed |= count > 0;
            count
        });
        Box::pin(async { done })
    }

    fn used<'a>(&'a self, owner: &'a str, metric: &'a str, since: i64) -> Stored<'a, i64> {
        let since = since - since % HOUR_MS;
        let used = self.with(|kept| {
            let Metered { records, hours } = &kept.metered;
            let hours = hours.iter().filter(|one| one.owner == owner && one.metric == metric && one.hour >= since);
            let new = records.iter().filter(|one| one.added_at.is_none() && one.owner == owner && one.metric == metric);
            let new = new.filter(|one| one.at >= since).map(|one| one.amount);
            hours.map(|one| one.amount).chain(new).fold(0_i64, i64::saturating_add)
        });
        Box::pin(async { used })
    }

    fn hours(&self, changed: i64, limit: i64) -> Stored<'_, Vec<UsageHour>> {
        let found = self.with(|kept| {
            let mut found: Vec<Hour> =
                kept.metered.hours.iter().filter(|hour| hour.changed > changed).cloned().collect();
            found.sort_by_key(|hour| hour.changed);
            found.truncate(usize::try_from(limit).unwrap_or(0));
            let told =
                |Hour { owner, metric, hour, amount, changed }| UsageHour { owner, metric, hour, amount, changed };
            found.into_iter().map(told).collect()
        });
        Box::pin(async { found })
    }
}
