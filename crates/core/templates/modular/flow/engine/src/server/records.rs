//! Records over HTTP: made, read, changed and deleted by those who may.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde_json::{Map, Value, json};

use super::http::{Answered, Api, Page, Shared, body, missing};
use super::routes::{Given, Routes, place};
use crate::access::Caller;
use crate::engine::{Fallible, Fault, NO_ORG, new_id};
use crate::fields::fitted;
use crate::spec::{PAGED, Record};
use crate::store::{Doc, Key, Listed, Told};
use crate::tx::{Author, Tx, whole};

pub(super) fn routes(routes: Routes, name: &str, record: &Record) -> Routes {
    let (all, one) = (format!("/{name}"), format!("/{name}/{{p1}}"));
    let (kind, of_org): (Arc<str>, bool) = (Arc::from(name), record.of_org);
    // Each handler takes the record's name along with what the request says.
    macro_rules! with {
        ($handler:ident $(, $arg:ident: $type:ty)*) => {{
            let kind = Arc::clone(&kind);
            move |State(api): Shared, headers: HeaderMap, given: Given $(, $arg: $type)*| async move {
                let caller = api.caller_for(of_org, &headers, &given).await?;
                $handler(&api, &caller, Key::new(&kind, place(&given, "p1")) $(, $arg)*).await
            }
        }};
    }
    let routes = routes
        .add_for(of_org, "GET", &all, with!(list_records, page: Query<Page>, all: Query<BTreeMap<String, String>>))
        .add_for(of_org, "GET", &one, with!(read_record))
        .add_for(of_org, "GET", &format!("{one}/history"), with!(record_history, page: Query<Page>));
    if record.crud.is_empty() {
        return routes;
    }
    routes
        .add_for(of_org, "POST", &all, with!(create_record, bytes: Bytes))
        .add_for(of_org, "PATCH", &one, with!(update_record, bytes: Bytes))
        .add_for(of_org, "DELETE", &one, with!(delete_record))
}

impl Api {
    fn record(&self, kind: &str) -> Fallible<&Record> {
        self.engine.spec.records.get(kind).ok_or_else(|| Fault::new(404, "no such record"))
    }

    /// The record's kind, if `caller` may write such.
    fn written(&self, kind: &str, caller: &Caller) -> Fallible<&Record> {
        let record = self.record(kind)?;
        if caller.is_one_of(&record.crud, record.of_org) {
            return Ok(record);
        }
        Err(Fault::new(403, format!("your {} does not write a {kind}", rank(record))))
    }

    /// The record's kind, if `caller` may read any such. Everyone may read their own,
    /// but what is of an organization is nobody's own.
    fn readable(&self, kind: &str, caller: &Caller) -> Fallible<&Record> {
        let record = self.record(kind)?;
        if !record.of_org || caller.reads_all(record) {
            return Ok(record);
        }
        Err(Fault::new(403, format!("your {} does not read a {kind}", rank(record))))
    }

    /// Puts what `change` makes of the record in its place (none deletes it).
    /// A new one belongs to `owner`.
    async fn write(
        &self,
        caller: &Caller,
        key: &Key,
        owner: &str,
        change: impl Fn(&Doc) -> Fallible<Option<Value>>,
    ) -> Fallible<Value> {
        let author = &Author {
            by: caller.account.clone(),
            key: caller.key.clone(),
            run: None,
            org: caller.org().map(str::to_owned),
        };
        let change = &change;
        let work = |mut tx: Tx| async move {
            caller.still_may(&mut tx, &self.engine.spec).await?;
            let body = change(&tx.get(key).await?)?;
            tx.put_record(key.clone(), owner, body, author).await?;
            let made = whole(&key.id, &tx.get(key).await?);
            Ok((tx, made))
        };
        self.engine.committed(work).await
    }
}

/// What it is by that someone may do something with such records.
fn rank(record: &Record) -> &'static str {
    if record.of_org { "grade" } else { "role" }
}

async fn list_records(
    api: &Api,
    caller: &Caller,
    Key { kind, .. }: Key,
    Query(page): Query<Page>,
    Query(all): Query<BTreeMap<String, String>>,
) -> Answered {
    let record = api.readable(&kind, caller)?;
    // Whatever else is asked for is a field and what it holds.
    let asked = all.iter().filter(|(name, _)| !PAGED.contains(&name.as_str()));
    let having = asked.map(|(name, text)| {
        let field = record.fields.get(name);
        let value = field.and_then(|field| field.kind.asked(text));
        let value = value.ok_or_else(|| Fault::new(400, format!("a {kind} is not found by `{name}={text}`")))?;
        Ok((name.clone(), value))
    });
    let having: Map<String, Value> = having.collect::<Fallible<_>>()?;
    let mine = page.mine == Some(true);
    if record.of_org && mine {
        return Err(Fault::new(400, format!("a {kind} is of an organization: it is not listed by `mine`")));
    }
    let owner = match caller.org() {
        // None only for an admin who names no organization.
        org if record.of_org => org,
        _ => (!caller.reads_all(record) || mine).then_some(caller.account.as_str()),
    };
    let of = Listed { having: Some(&having).filter(|having| !having.is_empty()), ..page.listed(&kind, owner) };
    let found = api.engine.store.list(of).await?;
    Ok(page.of(found.iter().map(|(id, doc)| whole(id, doc)).collect()))
}

async fn read_record(api: &Api, caller: &Caller, key: Key) -> Answered {
    let record = api.readable(&key.kind, caller)?;
    let doc = api.engine.tx().get(&key).await?;
    if doc.body.is_none() || !caller.may_read(record, &doc.owner) {
        return Err(missing(&key.kind));
    }
    Ok(Json(whole(&key.id, &doc)).into_response())
}

async fn record_history(api: &Api, caller: &Caller, key: Key, Query(page): Query<Page>) -> Answered {
    let record = api.readable(&key.kind, caller)?;
    let doc = api.engine.tx().get(&key).await?;
    // It names who did what, so it is for the owner even if all may read the record.
    if doc.version == 0 || !caller.has(record, &doc.owner) {
        return Err(missing(&key.kind));
    }
    let told = Told { of: Some(key), after: page.after.unwrap_or(0), limit: page.limit() };
    Ok(Json(json!({"items": api.engine.store.events(told).await?})).into_response())
}

async fn create_record(api: &Api, caller: &Caller, Key { kind, .. }: Key, bytes: Bytes) -> Answered {
    let record = api.written(&kind, caller)?;
    let owner = if record.of_org { caller.org().ok_or_else(|| Fault::new(400, NO_ORG))? } else { &caller.account };
    let given = fitted(&record.fields, body(&bytes)?, true).map_err(|why| Fault::new(400, why))?;
    let key = Key::new(&kind, &new_id(api.engine.now()));
    let made = api.write(caller, &key, owner, |_| Ok(Some(given.clone()))).await?;
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

/// Sets the fields given; one given as null is taken away.
async fn update_record(api: &Api, caller: &Caller, key: Key, bytes: Bytes) -> Answered {
    let record = api.written(&key.kind, caller)?;
    let given = fitted(&record.fields, body(&bytes)?, false).map_err(|why| Fault::new(400, why))?;
    let change = |doc: &Doc| {
        let Some(Value::Object(mut fields)) = doc.body.clone().filter(|_| caller.has(record, &doc.owner)) else {
            return Err(missing(&key.kind));
        };
        for (name, value) in given.as_object().into_iter().flatten() {
            if value.is_null() {
                fields.remove(name);
            } else {
                fields.insert(name.clone(), value.clone());
            }
        }
        Ok(Some(Value::Object(fields)))
    };
    // It is there, so it has an owner.
    Ok(Json(api.write(caller, &key, "", change).await?).into_response())
}

async fn delete_record(api: &Api, caller: &Caller, key: Key) -> Answered {
    let record = api.written(&key.kind, caller)?;
    let change = |doc: &Doc| match &doc.body {
        Some(_) if caller.has(record, &doc.owner) => Ok(None),
        _ => Err(missing(&key.kind)),
    };
    api.write(caller, &key, "", change).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
