//! What a handler is given, and what it answers.

use std::fmt;
use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::live::Lives;
use crate::run::Run;
use crate::spec::ADMIN;
use crate::store::{Key, Listed, Store, fits};
use crate::tx::{Author, Tx, whole};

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
    /// Only `do` steps write.
    pub(crate) writes: bool,
    pub(crate) lives: Arc<Lives>,
}

impl Cx {
    /// The account that started the run.
    pub fn by(&self) -> &str {
        &self.run.by
    }

    pub fn role(&self) -> &str {
        &self.run.role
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

    /// The email of `account`, such as `cx.by()` or the `owner` of a record.
    pub async fn email(&self, account: &str) -> Result<Option<String>> {
        let doc = self.tx.lock().await.get(&Key::new(ACCOUNTS, account)).await?;
        Ok(doc.body.and_then(|body| body["email"].as_str().map(str::to_owned)))
    }

    /// The record `id`, with its `id` and `owner`, whoever's it is.
    pub async fn get<T: DeserializeOwned>(&self, record: &str, id: &str) -> Result<Option<T>> {
        app_owned(record)?;
        let doc = self.tx.lock().await.get(&Key::new(record, id)).await?;
        if doc.body.is_none() {
            return Ok(None);
        }
        read(whole(id, &doc), &format!("{record} {id}")).map(Some)
    }

    /// The record `id` if it belongs to whoever started the run (or they are an
    /// admin), else a refusal. For an id that came in the input.
    pub async fn mine<T: DeserializeOwned>(&self, record: &str, id: &str) -> Result<T> {
        app_owned(record)?;
        let doc = self.tx.lock().await.get(&Key::new(record, id)).await?;
        if doc.body.is_none() || (doc.owner != self.run.by && self.run.role != ADMIN) {
            return Err(refuse(format!("there is no such {record}")));
        }
        read(whole(id, &doc), &format!("{record} {id}"))
    }

    /// Keeps `value` as the record `id`, in place of what it held. A new one
    /// belongs to whoever started the run.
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
        let author = self.author();
        self.tx.lock().await.put_record(Key::new(record, id), body, &author).await?;
        Ok(())
    }

    /// The records of `owner` (everyone's if none), newest first, as last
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
        let author = self.author();
        self.tx.lock().await.tell(name.to_owned(), &about, data, &author);
        Ok(())
    }

    /// Sends `data` at once to whoever watches the run, such as each piece of an
    /// answer as it is written. It is not kept.
    pub fn emit(&self, data: impl Serialize) {
        let data = serde_json::to_value(data).unwrap_or_default();
        let sent = serde_json::json!({"step": self.step, "attempt": self.attempt, "data": data});
        self.lives.send(&self.run_id, sent);
    }

    fn author(&self) -> Author {
        Author { by: self.run.by.clone(), run: Some(self.run_id.clone()) }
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
