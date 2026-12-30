//! What a handler is given, and what it answers.

use std::fmt;
use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::live::Lives;
use crate::mail::{Mail, Mailer};
use crate::run::Run;
use crate::spec::{ADMIN, ORG, Spec};
use crate::store::{Doc, Key, Listed, Store, StoreError, fits};
use crate::tx::{Author, Tx, whole};
use crate::usage::{Recorder, Usage, UsageHour, left};

/// Where accounts are kept.
pub(crate) const ACCOUNTS: &str = "_account";

pub type Result<T = Reply> = std::result::Result<T, Error>;

/// Why a step did not go through.
///
/// `Err(refuse("out of stock"))` ends the run and tells the caller why. Any
/// other error (`?` on an I/O error, say) is logged and told as `something went
/// wrong`; in a `call` step it is tried again first.
#[derive(Debug)]
pub struct Error {
    pub(crate) message: String,
    pub(crate) refused: bool,
}

/// The run ends here, and `why` is told to whoever started it.
pub fn refuse(why: impl fmt::Display) -> Error {
    Error { message: why.to_string(), refused: true }
}

/// Something is wrong that the caller cannot help: `why` is logged, and they are
/// told that something went wrong.
pub fn broken(why: impl fmt::Display) -> Error {
    Error { message: why.to_string(), refused: false }
}

impl<E: std::error::Error> From<E> for Error {
    fn from(error: E) -> Self {
        Self { message: error.to_string(), refused: false }
    }
}

/// What a step hands on: its outcome, if it has `then`, and a value for the
/// steps after it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reply {
    pub(crate) outcome: Option<String>,
    pub(crate) out: Value,
}

impl Reply {
    /// Done, with nothing to hand on.
    pub fn done() -> Self {
        Self::default()
    }

    /// Done, handing on `value`.
    pub fn out(value: impl Serialize) -> Self {
        Self::default().with(value)
    }

    /// Came out as `outcome`, one of the step's `then`.
    pub fn to(outcome: &str) -> Self {
        Self { outcome: Some(outcome.to_owned()), out: Value::Null }
    }

    /// The same, handing on `value`.
    pub fn with(self, value: impl Serialize) -> Self {
        Self { out: serde_json::to_value(value).unwrap_or_default(), ..self }
    }
}

/// What a step works with. Reads see one moment; writes are kept only if the
/// step goes through, together with it.
pub struct Cx {
    pub(crate) run_id: String,
    pub(crate) run: Arc<Run>,
    pub(crate) step: String,
    /// Whether it is being undone.
    pub(crate) undo: bool,
    pub(crate) attempt: u32,
    pub(crate) tx: Arc<Mutex<Tx>>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) spec: Arc<Spec>,
    /// Only `do` steps write.
    pub(crate) writes: bool,
    pub(crate) mailer: Option<Arc<dyn Mailer>>,
    pub(crate) lives: Arc<Lives>,
    pub(crate) recorder: Recorder,
    /// The metrics this try recorded.
    pub(crate) recorded: Arc<Mutex<Vec<String>>>,
}

impl Cx {
    /// The account that started the run.
    pub fn by(&self) -> &str {
        &self.run.by
    }

    pub fn role(&self) -> &str {
        &self.run.role
    }

    /// The id of the API key that started the run, if one did. `by` is who made it.
    pub fn api_key(&self) -> Option<&str> {
        self.run.key.as_deref()
    }

    /// The organization the run is for; empty if its flow is not `of: org`.
    pub fn org(&self) -> &str {
        self.run.org().unwrap_or_default()
    }

    /// The grade in it of whoever started the run; empty if an event did.
    pub fn grade(&self) -> &str {
        self.run.member.as_ref().map_or("", |member| &member.grade)
    }

    /// What the run is about: the `{id}` of its route, the record its event tells
    /// of, or else an id of its own, for the record it makes.
    pub fn id(&self) -> &str {
        &self.run.about
    }

    /// A parameter of the route.
    pub fn param(&self, name: &str) -> &str {
        self.run.params.get(name).map_or("", String::as_str)
    }

    /// The body the run was started with, or the record its event tells of.
    pub fn input<T: DeserializeOwned>(&self) -> Result<T> {
        read(self.run.input.clone(), "the input")
    }

    /// What `step` handed on.
    pub fn from<T: DeserializeOwned>(&self, step: &str) -> Result<T> {
        let out = self.run.step(step).map(|step| step.out.clone()).unwrap_or_default();
        read(out, &format!("what `{step}` handed on"))
    }

    /// How `step` came out, if it ran.
    pub fn outcome(&self, step: &str) -> Option<&str> {
        self.run.step(step)?.outcome.as_deref()
    }

    /// The same for every attempt at this step and for no other, nor for undoing
    /// it: what an outside call takes as its idempotency key.
    pub fn key(&self) -> String {
        format!("{}/{}{}", self.run_id, self.step, if self.undo { "/undo" } else { "" })
    }

    /// Which attempt this is, from 1.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// The time, in milliseconds since the epoch.
    pub async fn now(&self) -> i64 {
        self.tx.lock().await.now
    }

    /// The email of `account`, such as `cx.by()` or the `owner` of a record. None if the
    /// provider of an organization let them in: it may name an address that is not theirs.
    pub async fn email(&self, account: &str) -> Result<Option<String>> {
        let doc = self.tx.lock().await.get(&Key::new(ACCOUNTS, account)).await?;
        let body = doc.body.filter(|body| body["provider"].is_null());
        Ok(body.and_then(|body| body["email"].as_str().map(str::to_owned)))
    }

    /// The record `id`, with its `id` and `owner`, whoever's it is. In a flow of an
    /// organization, one of another organization is not there.
    pub async fn get<T: DeserializeOwned>(&self, record: &str, id: &str) -> Result<Option<T>> {
        app_owned(record)?;
        let doc = self.seen(&mut *self.tx.lock().await, &Key::new(record, id)).await?;
        let doc = doc.unwrap_or_default();
        if doc.body.is_none() {
            return Ok(None);
        }
        read(whole(id, &doc), &format!("{record} {id}")).map(Some)
    }

    /// The record `id` if it belongs to whoever started the run (or they are an
    /// admin) or to the organization it runs for, else a refusal. For an id that
    /// came in the input.
    pub async fn mine<T: DeserializeOwned>(&self, record: &str, id: &str) -> Result<T> {
        app_owned(record)?;
        let doc = self.seen(&mut *self.tx.lock().await, &Key::new(record, id)).await?.unwrap_or_default();
        let theirs = match self.run.org() {
            Some(org) if self.spec.of_org(record) => doc.owner == org,
            _ => doc.owner == self.run.by || self.run.role == ADMIN,
        };
        if doc.body.is_none() || !theirs {
            return Err(refuse(format!("there is no such {record}")));
        }
        read(whole(id, &doc), &format!("{record} {id}"))
    }

    /// Keeps `value` as the record `id`, in place of what it held. A new one
    /// belongs to whoever started the run or, if it is `of: org`, to the
    /// organization it runs for. Put `cx.org()` in an id that is not chance:
    /// organizations do not share ids.
    pub async fn put(&self, record: &str, id: &str, value: impl Serialize) -> Result<()> {
        let mut body = serde_json::to_value(value)?;
        let Some(map) = body.as_object_mut() else {
            return Err(refuse(format!("a {record} is kept as an object")));
        };
        // They are the record's own, not part of what is kept.
        map.remove("id");
        map.remove("owner");
        self.write(record, id, Some(body)).await
    }

    pub async fn delete(&self, record: &str, id: &str) -> Result<()> {
        self.write(record, id, None).await
    }

    async fn write(&self, record: &str, id: &str, body: Option<Value>) -> Result<()> {
        self.may_write()?;
        app_owned(record)?;
        let mut tx = self.tx.lock().await;
        let key = Key::new(record, id);
        let Some(doc) = self.seen(&mut tx, &key).await? else {
            return Err(broken(format!("{record} {id} is of another organization; put `cx.org()` in the id")));
        };
        let owner = match self.run.org() {
            _ if !self.spec.of_org(record) => &self.run.by,
            Some(org) => org,
            None if doc.body.is_some() => &doc.owner,
            None => return Err(broken(format!("a new {record} is of an organization: make it in a flow `of: org`"))),
        };
        Ok(tx.put_record(key, owner, body, &self.author()).await?)
    }

    /// The document under `key`, or none if it is or was of another organization
    /// than the run. A run that is for no organization sees them all.
    async fn seen(&self, tx: &mut Tx, key: &Key) -> std::result::Result<Option<Doc>, StoreError> {
        let doc = tx.get(key).await?;
        let others = |org| doc.version > 0 && doc.owner != org && self.spec.of_org(&key.kind);
        Ok(if self.run.org().is_some_and(others) { None } else { Some(doc) })
    }

    /// The records of `owner` (everyone's if none; in a flow of an organization,
    /// all that are the organization's), newest first, as last
    /// committed. Unlike `get`, nothing keeps them from changing meanwhile: keep a
    /// total that must be right in a record of its own.
    pub async fn list<T: DeserializeOwned>(&self, record: &str, owner: Option<&str>, limit: i64) -> Result<Vec<T>> {
        self.listed(Listed { kind: record, owner, limit, ..Listed::default() }).await
    }

    /// The records, whoever's they are, that have all of `having` in them, such as
    /// `json!({"conversation": id})`; newest first, and otherwise like `list`.
    pub async fn find<T: DeserializeOwned>(&self, record: &str, having: Value, limit: i64) -> Result<Vec<T>> {
        let having = having.as_object().ok_or_else(|| broken("say what they have as `json!({\"field\": value})`"))?;
        // Stores differ in what a list or a map has in it, and keep the id and the owner apart.
        let plain = |(name, value): (&String, &Value)| {
            !(value.is_array() || value.is_object() || name == "id" || name == "owner")
        };
        if !having.iter().all(plain) {
            return Err(broken("records are found by the plain values of their own fields"));
        }
        self.listed(Listed { kind: record, having: Some(having), limit, ..Listed::default() }).await
    }

    async fn listed<T: DeserializeOwned>(&self, of: Listed<'_>) -> Result<Vec<T>> {
        let record = of.kind;
        app_owned(record)?;
        let org = self.run.org().filter(|_| self.spec.of_org(record));
        if org.is_some() && of.owner.is_some_and(|owner| Some(owner) != org) {
            return Err(broken(format!(
                "each {record} is of the organization, not of an account: list them of `None`"
            )));
        }
        let of = Listed { owner: org.or(of.owner), ..of };
        let found = self.store.list(of).await;
        if found.is_err() {
            self.tx.lock().await.broken = true;
        }
        let found = found?;
        found.into_iter().map(|(id, doc)| read(whole(&id, &doc), &format!("{record} {id}"))).collect()
    }

    /// Tells that `name` (such as `order.paid`) happened to the record `id`, which
    /// starts the flows that are `on` it.
    pub async fn tell(&self, name: &str, id: &str, data: impl Serialize) -> Result<()> {
        self.may_write()?;
        let kind = name.split('.').next().unwrap_or(name);
        let (about, data) = (Key::new(kind, id), serde_json::to_value(data)?);
        fits(&data)?;
        if !about.fits() {
            return Err(refuse("an event is about an id that is too long"));
        }
        let mut tx = self.tx.lock().await;
        if let Some(org) = self.run.org() {
            // It would start flows in another organization, or be in the history of a record yet to come.
            let own = match kind {
                ORG => id == org,
                _ if self.spec.of_org(kind) => self.seen(&mut tx, &about).await?.is_some_and(|doc| doc.version > 0),
                _ => true,
            };
            if !own {
                return Err(refuse(format!("there is no such {kind}")));
            }
        }
        tx.tell(name.to_owned(), &about, data, &self.author());
        Ok(())
    }

    /// Sends a mail, from a `call` step. It may arrive twice if the server stops
    /// right after sending it, with the same id.
    pub async fn send(&self, mail: Mail) -> Result<()> {
        if self.writes {
            // A step that writes may be done over, and would send it each time.
            return Err(broken("mail is sent from a `call` step: give the step `call: true`"));
        }
        let mailer = self.mailer.as_ref().ok_or_else(|| broken("no mail is sent: SMTP_URL is not set"))?;
        mailer.send(Mail { key: self.key(), ..mail }).await
    }

    /// Records `amount` of `metric`, such as the tokens that a model answered with, for the
    /// organization of the run or for whoever started it. From a `call` step, whose retries
    /// count once. For each metric once in a step: add up what a step uses first.
    pub async fn record(&self, metric: &str, amount: i64) -> Result<()> {
        if self.writes {
            // If the step is not kept, this would be.
            return Err(broken("what is used is recorded from a `call` step: give the step `call: true`"));
        }
        if self.metered().is_empty() {
            return Err(broken("nobody started this run: record it with `Server::record`, which names the owner"));
        }
        let mut recorded = self.recorded.lock().await;
        if recorded.iter().any(|one| one == metric) {
            // It would have the key of the first, and not be counted.
            return Err(broken(format!("a step records `{metric}` once: add up what it uses first")));
        }
        let now = self.now().await;
        let usage = Usage::new(self.metered(), metric, amount, &format!("{}:{metric}", self.key()));
        self.recorder.record(usage, now).await.map_err(|fault| broken(fault.message))?;
        recorded.push(metric.to_owned());
        Ok(())
    }

    /// What the organization of the run, or whoever started it, used of `metric` since the
    /// hour of `since`.
    pub async fn used(&self, metric: &str, since: i64) -> Result<i64> {
        Ok(self.store.used(self.metered(), metric, since).await?)
    }

    /// What is left of `limit` since then; ends the run if nothing is. What is recorded at the
    /// same moment is not seen, so many at once may go a little over it.
    pub async fn within(&self, limit: i64, metric: &str, since: i64) -> Result<i64> {
        left(metric, self.used(metric, since).await?, limit).map_err(refuse)
    }

    /// The hours of all organizations in which something was used and that changed after
    /// `changed`, up to `limit` in that order, to bill them elsewhere. An hour changes
    /// again if a record comes late.
    pub async fn usage_since(&self, changed: i64, limit: i64) -> Result<Vec<UsageHour>> {
        if self.run.org().is_some() {
            return Err(broken("a flow `of: org` does not see what others used"));
        }
        Ok(self.store.hours(changed, limit).await?)
    }

    /// Whose usage the run counts for.
    fn metered(&self) -> &str {
        self.run.org().unwrap_or(&self.run.by)
    }

    /// Sends `data` at once to whoever watches the run, such as each piece of an
    /// answer as it is written. It is not kept.
    pub fn emit(&self, data: impl Serialize) {
        let data = serde_json::to_value(data).unwrap_or_default();
        let sent = serde_json::json!({"step": self.step, "attempt": self.attempt, "data": data});
        self.lives.send(&self.run_id, sent);
    }

    fn author(&self) -> Author {
        self.run.author(&self.run_id)
    }

    fn may_write(&self) -> Result<()> {
        if self.writes {
            return Ok(());
        }
        Err(refuse("a `call` step cannot write: hand it on, and write it in a step after"))
    }
}

/// Accounts, runs and the like are not for handlers: they hold secrets.
fn app_owned(record: &str) -> Result<()> {
    if record.starts_with('_') {
        return Err(broken(format!("`{record}` is the engine's own; `cx.email(account)` gives an email")));
    }
    Ok(())
}

fn read<T: DeserializeOwned>(value: Value, what: &str) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|error| Error { message: format!("{what} does not read: {error}"), refused: false })
}
