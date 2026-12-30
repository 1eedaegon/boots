//! One piece of work on the store: what it read, with the versions it saw, and
//! what it will write, committed together or not at all.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::access::who;
use crate::store::{Batch, Doc, Event, Key, Store, StoreError, fits};

pub(crate) struct Tx {
    store: Arc<dyn Store>,
    pub now: i64,
    /// Every document read, as it was.
    read: HashMap<Key, Doc>,
    /// Every document written, as it will be.
    written: HashMap<Key, Doc>,
    events: Vec<Told>,
    /// Whether the store failed under it, so that whatever came of it is not to
    /// be believed.
    pub broken: bool,
}

/// What a piece of work was to write at some moment, to go back to.
pub(crate) struct Mark(HashMap<Key, Doc>, Vec<Told>);

/// An event, and who told of it.
#[derive(Clone)]
pub(crate) struct Told {
    pub event: Event,
    pub author: Author,
}

/// Who writes, for the events that tell of it.
#[derive(Clone, Default)]
pub(crate) struct Author {
    /// The account.
    pub by: String,
    /// The API key, if it was one of that account.
    pub key: Option<String>,
    pub run: Option<String>,
    /// The organization it is done for.
    pub org: Option<String>,
}

impl Tx {
    pub fn new(store: Arc<dyn Store>, now: i64) -> Self {
        Self { store, now, read: HashMap::new(), written: HashMap::new(), events: Vec::new(), broken: false }
    }

    /// The document under `key`, as this work has it by now.
    pub async fn get(&mut self, key: &Key) -> Result<Doc, StoreError> {
        if let Some(doc) = self.written.get(key).or_else(|| self.read.get(key)) {
            return Ok(doc.clone());
        }
        if !key.fits() {
            return Err(StoreError::Unfit("an id is too long, or has a zero byte in it"));
        }
        let found = self.store.get(std::slice::from_ref(key)).await.inspect_err(|_| self.broken = true)?;
        let doc = found.into_iter().next().unwrap_or_default();
        self.read.insert(key.clone(), doc.clone());
        Ok(doc)
    }

    /// Reads all of `keys` that were not read yet, in one trip to the store.
    pub async fn look_at(&mut self, keys: &[Key]) -> Result<(), StoreError> {
        let seen = |key: &&Key| self.written.contains_key(key) || self.read.contains_key(key) || !key.fits();
        let new: Vec<Key> = keys.iter().filter(|key| !seen(key)).cloned().collect();
        if new.is_empty() {
            return Ok(());
        }
        let found = self.store.get(&new).await.inspect_err(|_| self.broken = true)?;
        self.read.extend(new.into_iter().zip(found));
        Ok(())
    }

    /// Writes `body` under `key`, whatever it held; none deletes it.
    pub async fn put(
        &mut self,
        key: Key,
        owner: &str,
        body: Option<Value>,
        due_at: Option<i64>,
    ) -> Result<(), StoreError> {
        body.as_ref().map_or(Ok(()), fits)?;
        self.get(&key).await?;
        let was = self.read.get(&key).map_or(0, |doc| doc.version);
        self.written.insert(key, Doc { version: was + 1, owner: owner.to_owned(), body, due_at, at: self.now });
        Ok(())
    }

    /// Writes a record, telling of it: `note.created`, `note.updated`, `note.deleted`.
    /// A new one belongs to `owner`.
    pub async fn put_record(
        &mut self,
        key: Key,
        owner: &str,
        body: Option<Value>,
        author: &Author,
    ) -> Result<(), StoreError> {
        body.as_ref().map_or(Ok(()), fits)?;
        let was = self.get(&key).await?;
        let what = match (&was.body, &body) {
            (None, None) => return Ok(()),
            (None, Some(_)) => "created",
            (Some(_), Some(_)) => "updated",
            (Some(_), None) => "deleted",
        };
        let owner = if was.body.is_some() { was.owner } else { owner.to_owned() };
        let data = body.clone().or(was.body).unwrap_or_default();
        self.tell(format!("{}.{what}", key.kind), &key, data, author);
        self.put(key, &owner, body, None).await
    }

    pub fn tell(&mut self, name: String, about: &Key, data: Value, author: &Author) {
        let event = Event {
            seq: 0,
            at: self.now,
            name,
            kind: about.kind.clone(),
            id: about.id.clone(),
            by: who(&author.by, author.key.as_deref()),
            run: author.run.clone(),
            data,
        };
        self.events.push(Told { event, author: author.clone() });
    }

    pub fn events(&self) -> &[Told] {
        &self.events
    }

    pub fn mark(&self) -> Mark {
        Mark(self.written.clone(), self.events.clone())
    }

    /// Forgets what was to be written since `mark`, but not what was read.
    pub fn back_to(&mut self, mark: Mark) {
        (self.written, self.events) = (mark.0, mark.1);
    }

    /// Commits it all; false if something it read has changed since.
    pub async fn commit(self) -> Result<bool, StoreError> {
        if self.written.is_empty() && self.events.is_empty() {
            return Ok(true);
        }
        let batch = Batch {
            expect: self.read.into_iter().map(|(key, doc)| (key, doc.version)).collect(),
            put: self.written.into_iter().collect(),
            events: self.events.into_iter().map(|told| told.event).collect(),
        };
        self.store.commit(batch).await
    }
}

/// `body` with the record's id and owner, as clients and handlers see it.
pub(crate) fn whole(id: &str, doc: &Doc) -> Value {
    let mut body = doc.body.clone().unwrap_or_else(|| json!({}));
    if let Some(map) = body.as_object_mut() {
        map.insert("id".to_owned(), json!(id));
        map.insert("owner".to_owned(), json!(doc.owner));
    }
    body
}
