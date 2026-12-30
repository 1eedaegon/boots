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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::auth::{ACCOUNTS, Account, Auth, DAY_MS, IN_ORG, bearer};
use super::http::{Answered, Api, Page, Shared, body, missing};
use super::orgs::{hash, manages, secret, sound_name};
use super::routes::{Given, Routes, place};
use crate::access::{Caller, Member};
use crate::engine::{Fallible, Fault};
use crate::store::Key;
use crate::tx::{Author, Tx};

/// Keys by their hash, owned by the organization or else the account.
const KEYS: &str = "_api_key";
/// What each begins with, so that tools that look for leaked secrets know one.
pub(super) const PREFIX: &str = "boots_key_";
const MOST_DAYS: i64 = 3_650;

#[derive(Clone, Serialize, Deserialize)]
struct ApiKey {
    name: String,
    /// The account that made it.
    by: String,
    /// The organization, if it is for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    org: Option<String>,
    /// The grade there, or the role of the account.
    grade: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<i64>,
    /// The day it was last used, in ms. Not the moment, which would be a write for each request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    used: Option<i64>,
}

pub(super) fn routes(routes: Routes, orgs: bool) -> Routes {
    let all = if orgs { "/orgs/{org}/api-keys" } else { "/api-keys" };
    routes.add("GET", all, keys).add("POST", all, make).add("DELETE", &format!("{all}/{{p1}}"), revoke)
}

impl ApiKey {
    fn seen(&self, id: &str) -> Value {
        json!({"id": id, "name": self.name, "grade": self.grade, "by": self.by, "until": self.until, "used": self.used})
    }

    /// Who asks with it, if it still holds.
    async fn caller(&self, tx: &mut Tx, id: &str, top: Option<&str>) -> Fallible<Option<Caller>> {
        if self.until.is_some_and(|until| until <= tx.now) {
            return Ok(None);
        }
        let key = Some(id.to_owned());
        let Some(org) = &self.org else {
            let maker = Account::read(&tx.get(&Key::new(ACCOUNTS, &self.by)).await?).ok();
            // One who got another role since makes a new one.
            let same = maker.is_some_and(|maker| maker.role == self.grade && !maker.blocked);
            let caller = Caller { account: self.by.clone(), role: self.grade.clone(), member: None, key };
            return Ok(same.then_some(caller));
        };
        let holds = match top {
            Some(top) => manages(tx, top, org, &self.by).await?,
            None => false,
        };
        let member = Some(Member { org: org.clone(), grade: self.grade.clone() });
        // It has no role, so it gets at nothing that is of an account.
        Ok(holds.then(|| Caller { account: self.by.clone(), role: String::new(), member, key }))
    }
}

impl Auth {
    /// Who sends a request, be it a person or a program with an API key.
    pub async fn caller_or_key(&self, headers: &HeaderMap) -> Fallible<Caller> {
        match bearer(headers).filter(|given| given.starts_with(PREFIX)) {
            Some(key) => self.key_caller(key).await,
            None => self.caller(headers).await,
        }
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
        let named = org.or_else(|| headers.get(IN_ORG).map(|named| named.to_str().unwrap_or_default()));
        if of_org && named.is_some() && named != caller.org() {
            return Err(missing("organization"));
        }
        Ok(Some(caller))
    }

    pub async fn key_caller(&self, given: &str) -> Fallible<Caller> {
        let gone = || Fault::new(401, "this API key does not hold; make a new one");
        let (mut tx, id) = (self.engine.tx(), hash(given));
        let at = Key::new(KEYS, &id);
        let doc = tx.get(&at).await?;
        let kept: ApiKey = doc.body.and_then(|body| serde_json::from_value(body).ok()).ok_or_else(gone)?;
        let top = self.engine.spec.grades.first().map(String::as_str);
        let caller = kept.caller(&mut tx, &id, top).await?.ok_or_else(gone)?;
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

fn text(key: &ApiKey) -> Fallible<Value> {
    serde_json::to_value(key).map_err(|error| Fault::new(500, error.to_string()))
}

/// Whose keys a request is about: those of the organization in the path or of the caller.
async fn owner(api: &Api, tx: &mut Tx, caller: &Caller, org: Option<&str>) -> Fallible<String> {
    match org {
        Some(org) => api.manager_of(tx, caller, org).await.map(|()| org.to_owned()),
        None => Ok(caller.account.clone()),
    }
}

async fn keys(State(api): Shared, headers: HeaderMap, given: Given, Query(page): Query<Page>) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let owner = owner(&api, &mut api.engine.tx(), &caller, given.org()).await?;
    let found = api.engine.store.list(page.listed(KEYS, Some(&owner))).await?;
    let seen = found.iter().filter_map(|(id, doc)| {
        let key: ApiKey = serde_json::from_value(doc.body.clone()?).ok()?;
        Some(key.seen(id))
    });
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
    let caller = api.auth.caller(&headers).await?;
    let (key, org) = (secret(PREFIX)?, given.org());
    let id = hash(&key);
    let (api, caller, bytes, id) = (&*api, &caller, &bytes, &id);
    let work = |mut tx: Tx| async move {
        let owner = owner(api, &mut tx, caller, org).await?;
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
        let made = ApiKey {
            name: sound_name(&name)?,
            by: caller.account.clone(),
            org: org.map(str::to_owned),
            grade,
            until: days.map(|days| tx.now + days * DAY_MS),
            used: None,
        };
        tx.put(Key::new(KEYS, id), &owner, Some(text(&made)?), None).await?;
        tell(&mut tx, "made", id, &made, caller);
        Ok((tx, made))
    };
    let mut seen = api.engine.committed(work).await?.seen(id);
    seen["key"] = json!(key);
    Ok((StatusCode::CREATED, Json(seen)).into_response())
}

fn tell(tx: &mut Tx, what: &str, id: &str, key: &ApiKey, caller: &Caller) {
    let author = Author { by: caller.account.clone(), org: key.org.clone(), ..Author::default() };
    let data = json!({"name": key.name, "grade": key.grade, "org": key.org});
    tx.tell(format!("api_key.{what}"), &Key::new("api_key", id), data, &author);
}

async fn revoke(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let (org, id) = (given.org(), place(&given, "p1"));
    let (api, caller) = (&*api, &caller);
    let work = |mut tx: Tx| async move {
        let owner = owner(api, &mut tx, caller, org).await?;
        let at = Key::new(KEYS, id);
        let doc = tx.get(&at).await?;
        let kept: Option<ApiKey> =
            doc.body.filter(|_| doc.owner == owner).and_then(|body| serde_json::from_value(body).ok());
        let kept = kept.ok_or_else(|| missing("key"))?;
        tx.put(at, &owner, None, None).await?;
        tell(&mut tx, "revoked", id, &kept, caller);
        Ok((tx, ()))
    };
    api.engine.committed(work).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
