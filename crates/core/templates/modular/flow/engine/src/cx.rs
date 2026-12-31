//! The input and result types of handlers.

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

/// The document kind of accounts.
pub(crate) const ACCOUNTS: &str = "_account";

pub type Result<T = Reply> = std::result::Result<T, Error>;

/// Why a step failed.
///
/// `Err(refuse("out of stock"))` ends the run and shows the message to the caller. Any other error
/// (such as `?` on an I/O error) is logged, and the caller sees `something went wrong`. `call`
/// steps are retried first.
#[derive(Debug)]
pub struct Error {
    pub(crate) message: String,
    pub(crate) refused: bool,
}

/// Ends the run and shows `why` to the starter.
pub fn refuse(why: impl fmt::Display) -> Error {
    Error { message: why.to_string(), refused: true }
}

/// An internal error: `why` is logged, and the caller sees that something went wrong.
pub fn broken(why: impl fmt::Display) -> Error {
    Error { message: why.to_string(), refused: false }
}

impl<E: std::error::Error> From<E> for Error {
    fn from(error: E) -> Self {
        Self { message: error.to_string(), refused: false }
    }
}

/// The result of a step: its outcome, if it has `then`, and a value for later steps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reply {
    pub(crate) outcome: Option<String>,
    pub(crate) out: Value,
}

impl Reply {
    /// Done, without a value.
    pub fn done() -> Self {
        Self::default()
    }

    /// Done, with `value` for later steps.
    pub fn out(value: impl Serialize) -> Self {
        Self::default().with(value)
    }

    /// Done with `outcome`, one of the step's `then`.
    pub fn to(outcome: &str) -> Self {
        Self { outcome: Some(outcome.to_owned()), out: Value::Null }
    }

    /// The same, with `value` for later steps.
    pub fn with(self, value: impl Serialize) -> Self {
        Self { out: serde_json::to_value(value).unwrap_or_default(), ..self }
    }
}

/// The context of a step. Reads see a consistent snapshot. Writes are committed together with the
/// step, and only if it succeeds.
pub struct Cx {
    pub(crate) run_id: String,
    pub(crate) run: Arc<Run>,
    pub(crate) step: String,
    /// Whether this is the undo handler.
    pub(crate) undo: bool,
    pub(crate) attempt: u32,
    pub(crate) tx: Arc<Mutex<Tx>>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) spec: Arc<Spec>,
    /// Only `do` steps can write.
    pub(crate) writes: bool,
    pub(crate) mailer: Option<Arc<dyn Mailer>>,
    pub(crate) lives: Arc<Lives>,
    pub(crate) recorder: Recorder,
    /// The metrics recorded in this attempt.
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

    /// The id of the API key that started the run, if any. `by` is its creator.
    pub fn api_key(&self) -> Option<&str> {
        self.run.key.as_deref()
    }

    /// The organization the run is for; empty if its flow is not `of: org`.
    pub fn org(&self) -> &str {
        self.run.org().unwrap_or_default()
    }

    /// The starter's grade in it; empty if an event started the run.
    pub fn grade(&self) -> &str {
        self.run.member.as_ref().map_or("", |member| &member.grade)
    }

    /// The id the run is about: the `{id}` of the route, the record of the event, or a new id for
    /// the record that the run creates.
    pub fn id(&self) -> &str {
        &self.run.about
    }

    /// A parameter of the route.
    pub fn param(&self, name: &str) -> &str {
        self.run.params.get(name).map_or("", String::as_str)
    }

    /// The request body, or the record of the event.
    pub fn input<T: DeserializeOwned>(&self) -> Result<T> {
        read(self.run.input.clone(), "the input")
    }

    /// The output of `step`.
    pub fn from<T: DeserializeOwned>(&self, step: &str) -> Result<T> {
        let out = self.run.step(step).map(|step| step.out.clone()).unwrap_or_default();
        read(out, &format!("the output of `{step}`"))
    }

    /// The outcome of `step`, if it ran.
    pub fn outcome(&self, step: &str) -> Option<&str> {
        self.run.step(step)?.outcome.as_deref()
    }

    /// The idempotency key for requests to other services. It is the same for all attempts of this
    /// step; undoing it uses another key.
    pub fn key(&self) -> String {
        format!("{}/{}{}", self.run_id, self.step, if self.undo { "/undo" } else { "" })
    }

    /// The attempt number, starting at 1.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// The time, in milliseconds since the epoch.
    pub async fn now(&self) -> i64 {
        self.tx.lock().await.now
    }

    /// The email of `account`, such as `cx.by()` or the `owner` of a record. None for accounts from
    /// the provider of an organization, whose email is not verified.
    pub async fn email(&self, account: &str) -> Result<Option<String>> {
        let doc = self.tx.lock().await.get(&Key::new(ACCOUNTS, account)).await?;
        let body = doc.body.filter(|body| body["provider"].is_null());
        Ok(body.and_then(|body| body["email"].as_str().map(str::to_owned)))
    }

    /// The record `id` of any owner, with its `id` and `owner`. In a flow of an organization,
    /// records of other organizations are not found.
    pub async fn get<T: DeserializeOwned>(&self, record: &str, id: &str) -> Result<Option<T>> {
        app_owned(record)?;
        let doc = self.seen(&mut *self.tx.lock().await, &Key::new(record, id)).await?;
        let doc = doc.unwrap_or_default();
        if doc.body.is_none() {
            return Ok(None);
        }
        read(whole(id, &doc), &format!("{record} {id}")).map(Some)
    }

    /// The record `id` if it belongs to the starter (or they are an admin) or to the organization
    /// of the run, otherwise a refusal. Use this for ids from the input.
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

    /// Writes `value` as the record `id`, replacing it. A new record belongs to the starter or, if
    /// it is `of: org`, to the organization of the run. Ids are global across organizations:
    /// include `cx.org()` in ids that are not random.
    pub async fn put(&self, record: &str, id: &str, value: impl Serialize) -> Result<()> {
        let mut body = serde_json::to_value(value)?;
        let Some(map) = body.as_object_mut() else {
            return Err(refuse(format!("a {record} has to be an object")));
        };
        // `id` and `owner` are set by the engine and not stored in the body.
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
            return Err(broken(format!("{record} {id} belongs to another organization; include `cx.org()` in the id")));
        };
        let owner = match self.run.org() {
            _ if !self.spec.of_org(record) => &self.run.by,
            Some(org) => org,
            None if doc.body.is_some() => &doc.owner,
            None => {
                return Err(broken(format!(
                    "a new {record} belongs to an organization: create it in a flow `of: org`"
                )));
            }
        };
        Ok(tx.put_record(key, owner, body, &self.author()).await?)
    }

    /// The document under `key`, or none if it belongs or belonged to another organization than the
    /// run. Runs without an organization see all documents.
    async fn seen(&self, tx: &mut Tx, key: &Key) -> std::result::Result<Option<Doc>, StoreError> {
        let doc = tx.get(key).await?;
        let others = |org| doc.version > 0 && doc.owner != org && self.spec.of_org(&key.kind);
        Ok(if self.run.org().is_some_and(others) { None } else { Some(doc) })
    }

    /// The records of `owner` (all if none; in a flow of an organization, all of that
    /// organization), newest first, as last committed. Unlike with `get`, concurrent changes are
    /// not detected: keep totals that must be exact in a separate record.
    pub async fn list<T: DeserializeOwned>(&self, record: &str, owner: Option<&str>, limit: i64) -> Result<Vec<T>> {
        self.listed(Listed { kind: record, owner, limit, ..Listed::default() }).await
    }

    /// The records of all owners that contain all of `having`, such as `json!({"conversation":
    /// id})`, newest first. Otherwise like `list`.
    pub async fn find<T: DeserializeOwned>(&self, record: &str, having: Value, limit: i64) -> Result<Vec<T>> {
        let having = having.as_object().ok_or_else(|| broken("pass the filter as `json!({\"field\": value})`"))?;
        // Stores differ in how they match lists and maps, and store the id and the owner
        // separately.
        let plain = |(name, value): (&String, &Value)| {
            !(value.is_array() || value.is_object() || name == "id" || name == "owner")
        };
        if !having.iter().all(plain) {
            return Err(broken("records can only be filtered by plain values of their own fields"));
        }
        self.listed(Listed { kind: record, having: Some(having), limit, ..Listed::default() }).await
    }

    async fn listed<T: DeserializeOwned>(&self, of: Listed<'_>) -> Result<Vec<T>> {
        let record = of.kind;
        app_owned(record)?;
        let org = self.run.org().filter(|_| self.spec.of_org(record));
        if org.is_some() && of.owner.is_some_and(|owner| Some(owner) != org) {
            return Err(broken(format!(
                "each {record} belongs to the organization, not to an account: use `None` as the owner"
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

    /// Records the event `name` (such as `order.paid`) for the record `id`, which starts the flows
    /// that are `on` it.
    pub async fn tell(&self, name: &str, id: &str, data: impl Serialize) -> Result<()> {
        self.may_write()?;
        let kind = name.split('.').next().unwrap_or(name);
        let (about, data) = (Key::new(kind, id), serde_json::to_value(data)?);
        fits(&data)?;
        if !about.fits() {
            return Err(refuse("the id of an event is too long"));
        }
        let mut tx = self.tx.lock().await;
        if let Some(org) = self.run.org() {
            // It could start flows in another organization, or appear in the history of a record
            // created later.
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

    /// Sends a mail from a `call` step. If the server stops right after sending, it may arrive
    /// twice with the same id.
    pub async fn send(&self, mail: Mail) -> Result<()> {
        if self.writes {
            // `do` steps can run again after a conflict and would send it each time.
            return Err(broken("mail can only be sent from a `call` step: add `call: true`"));
        }
        let mailer = self.mailer.as_ref().ok_or_else(|| broken("cannot send mail: SMTP_URL is not set"))?;
        mailer.send(Mail { key: self.key(), ..mail }).await
    }

    /// Records `amount` of `metric`, such as model tokens, for the organization of the run or the
    /// starter. Only in a `call` step; retries count once. Call it once per metric in a step: sum
    /// up first.
    pub async fn record(&self, metric: &str, amount: i64) -> Result<()> {
        if self.writes {
            // It would be stored even if the step is rolled back.
            return Err(broken("usage can only be recorded in a `call` step: add `call: true`"));
        }
        if self.metered().is_empty() {
            return Err(broken("this run has no starter: use `Server::record` with an owner"));
        }
        let mut recorded = self.recorded.lock().await;
        if recorded.iter().any(|one| one == metric) {
            // It would have the same key as the first and not be counted.
            return Err(broken(format!("a step can record `{metric}` only once: sum it up first")));
        }
        let now = self.now().await;
        let usage = Usage::new(self.metered(), metric, amount, &format!("{}:{metric}", self.key()));
        self.recorder.record(usage, now).await.map_err(|fault| broken(fault.message))?;
        recorded.push(metric.to_owned());
        Ok(())
    }

    /// Usage of `metric` by the organization of the run, or the starter, since the hour of `since`.
    pub async fn used(&self, metric: &str, since: i64) -> Result<i64> {
        Ok(self.store.used(self.metered(), metric, since).await?)
    }

    /// The remainder of `limit` since then. Ends the run if nothing is left. Concurrent usage is
    /// not seen, so parallel requests can exceed the limit slightly.
    pub async fn within(&self, limit: i64, metric: &str, since: i64) -> Result<i64> {
        left(metric, self.used(metric, since).await?, limit).map_err(refuse)
    }

    /// The hourly totals of all organizations that changed after `changed`, up to `limit`, in that
    /// order, for billing. A total changes again if usage is recorded late.
    pub async fn usage_since(&self, changed: i64, limit: i64) -> Result<Vec<UsageHour>> {
        if self.run.org().is_some() {
            return Err(broken("a flow `of: org` cannot read the usage of others"));
        }
        Ok(self.store.hours(changed, limit).await?)
    }

    /// The owner of the usage of this run.
    fn metered(&self) -> &str {
        self.run.org().unwrap_or(&self.run.by)
    }

    /// Streams `data` to clients that watch the run, such as parts of a model's answer. It is not
    /// stored.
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
        Err(refuse("a `call` step cannot write: return the value and write it in a later step"))
    }
}

/// Handlers cannot access accounts, runs and other internal kinds: they contain secrets.
fn app_owned(record: &str) -> Result<()> {
    if record.starts_with('_') {
        return Err(broken(format!("`{record}` is internal to the engine; use `cx.email(account)` for an email")));
    }
    Ok(())
}

fn read<T: DeserializeOwned>(value: Value, what: &str) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|error| Error { message: format!("{what} is invalid: {error}"), refused: false })
}
