//! API keys, for programs. A key gets at records, flows and the runs it started,
//! and at nothing that is for a person: accounts, members, keys, or what a step
//! asks.
//!
//! It is bound to an organization and a grade in it or, in an app without
//! organizations, to the account and the role of whoever made it. It holds as
//! long as its maker may make it, since they may have kept a copy.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::{ACCOUNTS, Account, Auth, DAY_MS, IN_ORG, ONE_ORG, bearer};
use super::http::{Answered, Api, Page, Shared, body, missing};
use super::orgs::{hash, secret, sound_name};
use super::routes::{Given, Routes, place};
use crate::access::{Caller, KEY_ENDED, Since};
use crate::api_key::{API_KEYS, ApiKey};
use crate::engine::{Fallible, Fault};
use crate::store::{Key, Listed};
use crate::tx::{Author, Tx};

/// What each begins with, so that tools that look for leaked secrets know one.
pub(super) const PREFIX: &str = "boots_key_";
const MOST_DAYS: i64 = 3_650;
/// How many an organization or an account may have.
const MOST_KEYS: i64 = 100;

pub(super) fn routes(routes: Routes, orgs: bool) -> Routes {
    let all = if orgs { "/orgs/{org}/api-keys" } else { "/api-keys" };
    routes.add("GET", all, keys).add("POST", all, make).add("DELETE", &format!("{all}/{{p1}}"), revoke)
}

fn seen(key: &ApiKey, id: &str) -> Value {
    json!({"id": id, "name": key.name, "grade": key.grade, "by": key.by, "until": key.until, "used": key.used})
}

impl Auth {
    /// Who sends a request, be it a person or a program with an API key.
    pub async fn caller_or_key(&self, headers: &HeaderMap) -> Fallible<Caller> {
        let Some(key) = bearer(headers).filter(|given| given.starts_with(PREFIX)) else {
            return self.anyone(headers).await;
        };
        let caller = self.key_caller(key).await?;
        its_own(&caller, headers, None)?;
        Ok(caller)
    }

    /// The same for what is of an organization, or of an account if not `of_org`.
    /// A key names its organization itself, but not another than the request does.
    pub async fn key_in(&self, headers: &HeaderMap, of_org: bool, org: Option<&str>) -> Fallible<Option<Caller>> {
        let Some(key) = bearer(headers).filter(|given| given.starts_with(PREFIX)) else {
            return Ok(None);
        };
        let caller = self.key_caller(key).await?;
        if caller.member.is_some() != of_org {
            return Err(Fault::new(403, "this key does not get at that: it is bound to an organization or an account"));
        }
        if of_org {
            its_own(&caller, headers, org)?;
        }
        Ok(Some(caller))
    }

    pub async fn key_caller(&self, given: &str) -> Fallible<Caller> {
        let gone = || Fault::new(401, KEY_ENDED);
        let (mut tx, id) = (self.engine.tx(), hash(given));
        let at = Key::new(API_KEYS, &id);
        let doc = tx.get(&at).await?;
        let kept = ApiKey::of(doc.body).ok_or_else(gone)?;

        let caller = kept.caller(&mut tx, &id, &self.engine.spec).await?.ok_or_else(gone)?;
        let today = tx.now - tx.now % DAY_MS;
        if kept.used != Some(today) {
            let used = ApiKey { used: Some(today), ..kept };
            tx.put(at, &doc.owner, Some(text(&used)?), None).await?;
            // If another request was first, or the key was revoked meanwhile, that stands.
            tx.commit().await?;
        }
        Ok(caller)
    }
}

/// Turns a key away if the request names, by its path or `x-org`, another
/// organization than that of the key.
fn its_own(caller: &Caller, headers: &HeaderMap, org: Option<&str>) -> Fallible<()> {
    let named = org.or_else(|| headers.get(IN_ORG).map(|named| named.to_str().unwrap_or_default()));
    if named.is_some() && named != caller.org() { Err(missing("organization")) } else { Ok(()) }
}

fn text(key: &ApiKey) -> Fallible<Value> {
    serde_json::to_value(key).map_err(|error| Fault::new(500, error.to_string()))
}

/// Whose keys a request is about: those of the organization in the path or of the
/// caller, and since when they may make them.
async fn owner(api: &Api, tx: &mut Tx, caller: &Caller, org: Option<&str>) -> Fallible<(String, Since)> {
    match org {
        Some(org) => api.manager_of(tx, caller, org).await.map(|since| (org.to_owned(), since)),
        None if caller.via.is_some() => Err(Fault::new(403, ONE_ORG)),
        None => {
            caller.still_signed_in(tx).await?;
            let account = Account::read(&tx.get(&Key::new(ACCOUNTS, &caller.account)).await?)?;
            Ok((caller.account.clone(), (account.standing, 0)))
        }
    }
}

async fn keys(State(api): Shared, headers: HeaderMap, given: Given, Query(page): Query<Page>) -> Answered {
    let caller = api.auth.anyone(&headers).await?;
    let (owner, _) = owner(&api, &mut api.engine.tx(), &caller, given.org()).await?;
    let found = api.engine.store.list(page.listed(API_KEYS, Some(&owner))).await?;
    let seen = found.iter().filter_map(|(id, doc)| Some(seen(&ApiKey::of(doc.body.clone())?, id)));
    Ok(page.of(seen.collect()))
}

/// Makes a key, which is told here and not kept.
async fn make(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct New {
        name: String,
        /// Needed for an organization; else it is the role of the account.
        grade: Option<String>,
        /// For how long it holds; for good if left out.
        days: Option<i64>,
    }
    let caller = api.auth.anyone(&headers).await?;
    let (key, org) = (secret(PREFIX)?, given.org());
    let id = hash(&key);
    let (api, caller, bytes, id) = (&*api, &caller, &bytes, &id);
    let work = |mut tx: Tx| async move {
        let (owner, since) = owner(api, &mut tx, caller, org).await?;
        let New { name, grade, days } = body(bytes)?;
        let grade = match (org, grade) {
            (Some(_), Some(grade)) => api.known_grade(&grade).map(|()| grade)?,
            (Some(_), None) => return Err(Fault::new(400, "say the `grade` the key has")),
            (None, Some(_)) => return Err(Fault::new(400, "a key has the role of whoever makes it")),
            (None, None) if caller.is_admin() => return Err(Fault::new(403, "a key cannot be an admin's")),
            (None, None) => caller.role.clone(),
        };
        if days.is_some_and(|days| !(1..=MOST_DAYS).contains(&days)) {
            return Err(Fault::new(400, format!("`days` is from 1 to {MOST_DAYS}")));
        }
        let there = Listed { kind: API_KEYS, owner: Some(&owner), limit: MOST_KEYS, ..Listed::default() };
        if i64::try_from(api.engine.store.list(there).await?.len()).is_ok_and(|count| count >= MOST_KEYS) {
            return Err(Fault::new(409, format!("there are {MOST_KEYS} keys already; revoke one first")));
        }
        let made = ApiKey {
            name: sound_name(&name)?,
            by: caller.account.clone(),
            org: org.map(str::to_owned),
            since,
            grade,
            until: days.map(|days| tx.now + days * DAY_MS),
            used: None,
        };
        tx.put(Key::new(API_KEYS, id), &owner, Some(text(&made)?), None).await?;
        tell(&mut tx, "made", id, &made, caller);
        Ok((tx, made))
    };
    let mut seen = seen(&api.engine.committed(work).await?, id);
    seen["key"] = json!(key);
    Ok((StatusCode::CREATED, Json(seen)).into_response())
}

fn tell(tx: &mut Tx, what: &str, id: &str, key: &ApiKey, caller: &Caller) {
    let author = Author { by: caller.account.clone(), org: key.org.clone(), ..Author::default() };
    let data = json!({"name": key.name, "grade": key.grade, "org": key.org});
    tx.tell(format!("api_key.{what}"), &Key::new("api_key", id), data, &author);
}

async fn revoke(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let caller = api.auth.anyone(&headers).await?;
    let (org, id) = (given.org(), place(&given, "p1"));
    let (api, caller) = (&*api, &caller);
    let work = |mut tx: Tx| async move {
        let (owner, _) = owner(api, &mut tx, caller, org).await?;
        let at = Key::new(API_KEYS, id);
        let doc = tx.get(&at).await?;
        let kept = ApiKey::of(doc.body.filter(|_| doc.owner == owner));
        let kept = kept.ok_or_else(|| missing("key"))?;
        tx.put(at, &owner, None, None).await?;
        tell(&mut tx, "revoked", id, &kept, caller);
        Ok((tx, ()))
    };
    api.engine.committed(work).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
