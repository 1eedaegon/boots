//! Organizations over HTTP: made, joined with an invitation, and managed by
//! members of the first grade.
//!
//! A membership is kept twice, by account and by organization, so that each can
//! list its own. Both are written in one commit, together with how many members
//! of each grade the organization has.

use std::collections::BTreeMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::auth::{ACCOUNTS, Account, DAY_MS};
use super::http::{Answered, Api, Page, Shared, body, missing};
use super::routes::{Given, Routes, place};
use crate::access::{Caller, MEMBERSHIPS, Member, ORGS, grade_of, membership};
use crate::engine::{Fallible, Fault, new_id};
use crate::spec::{ADMIN, ORG, no_such};
use crate::store::{Doc, Key};
use crate::tx::{Author, Tx};

/// Memberships as `org:account`, owned by the organization.
const MEMBERS: &str = "_member";
/// Invitations by the hash of their code, owned by the organization.
const INVITES: &str = "_invite";
const INVITE_DAYS: i64 = 7;
/// What a code begins with, so that one found somewhere is known for what it is.
const CODE: &str = "inv_";
const LONGEST_NAME: usize = 80;

/// An organization as it is kept.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Org {
    name: String,
    /// How many members have each grade.
    #[serde(default)]
    members: BTreeMap<String, i64>,
}

#[derive(Serialize, Deserialize)]
struct Invite {
    grade: String,
    /// Who made it. It holds as long as they may invite.
    by: String,
    until: i64,
}

pub(super) fn routes(routes: Routes) -> Routes {
    routes
        .add("GET", "/orgs", orgs)
        .add("POST", "/orgs", create)
        .add("GET", "/orgs/{org}", org)
        .add("PATCH", "/orgs/{org}", rename)
        .add("GET", "/orgs/{org}/members", members)
        .add("PATCH", "/orgs/{org}/members/{p1}", change_member)
        .add("DELETE", "/orgs/{org}/members/{p1}", remove_member)
        .add("GET", "/orgs/{org}/invites", invites)
        .add("POST", "/orgs/{org}/invites", invite)
        .add("DELETE", "/orgs/{org}/invites/{p1}", revoke)
        .add("POST", "/join", join)
}

fn no_org() -> Fault {
    missing("organization")
}

async fn org_doc(tx: &mut Tx, id: &str) -> Fallible<Org> {
    let kept = tx.get(&Key::new(ORGS, id)).await?.body.ok_or_else(no_org)?;
    serde_json::from_value(kept).map_err(|error| Fault::new(500, format!("organization {id} does not read: {error}")))
}

async fn put_org(tx: &mut Tx, id: &str, org: &Org) -> Fallible<()> {
    let kept = serde_json::to_value(org).map_err(|error| Fault::new(500, error.to_string()))?;
    Ok(tx.put(Key::new(ORGS, id), "", Some(kept), None).await?)
}

fn author(caller: &Caller, org: &str) -> Author {
    Author { by: caller.account.clone(), org: Some(org.to_owned()), ..Author::default() }
}

fn tell(tx: &mut Tx, what: &str, org: &str, data: Value, caller: &Caller) {
    tx.tell(format!("{ORG}.{what}"), &Key::new(ORG, org), data, &author(caller, org));
}

pub(super) fn sound_name(name: &str) -> Fallible<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > LONGEST_NAME {
        return Err(Fault::new(400, format!("a name has 1 to {LONGEST_NAME} characters")));
    }
    Ok(name.to_owned())
}

impl Api {
    /// The grade whoever makes an organization has, which manages it.
    pub fn top(&self) -> &str {
        &self.engine.spec.grades[0]
    }

    /// `caller` within the organization of the path, by what they are in it in `tx`.
    async fn member_of(&self, tx: &mut Tx, caller: &Caller, org: &str) -> Fallible<Member> {
        caller.within(tx, Some(org)).await?.member.ok_or_else(no_org)
    }

    /// Turns away who does not manage the organization.
    pub async fn manager_of(&self, tx: &mut Tx, caller: &Caller, org: &str) -> Fallible<()> {
        let member = self.member_of(tx, caller, org).await?;
        if caller.is_admin() || member.grade == self.top() {
            return Ok(());
        }
        Err(Fault::new(403, format!("this is for: {}", self.top())))
    }

    pub fn known_grade(&self, grade: &str) -> Fallible<()> {
        let grades = &self.engine.spec.grades;
        if grades.iter().any(|known| known == grade) {
            return Ok(());
        }
        Err(Fault::new(400, no_such("grade", grade, grades.iter())))
    }

    /// Makes `account` a member of this grade, or no member any more.
    async fn set_grade(&self, tx: &mut Tx, org: &str, account: &str, grade: Option<&str>) -> Fallible<()> {
        let was = grade_of(tx, org, account).await?;
        // Read and written each time, so that two who go at once do not both find the other there.
        let mut kept = org_doc(tx, org).await?;
        if let Some(was) = &was {
            *kept.members.entry(was.clone()).or_default() -= 1;
        }
        if let Some(grade) = grade {
            *kept.members.entry(grade.to_owned()).or_default() += 1;
        }
        let top = self.top();
        if was.as_deref() == Some(top) && kept.members.get(top).is_none_or(|count| *count < 1) {
            return Err(Fault::new(409, format!("this is the last {top}: give another member that grade first")));
        }
        kept.members.retain(|_, count| *count > 0);
        put_org(tx, org, &kept).await?;
        let body = grade.map(|grade| json!({"grade": grade}));
        tx.put(membership(org, account), account, body.clone(), None).await?;
        tx.put(Key::new(MEMBERS, &format!("{org}:{account}")), org, body, None).await?;
        Ok(())
    }

    /// `docs`, listed as `<of>:<other>`, by the id of the other.
    async fn others(&self, kind: &str, docs: &[(String, Doc)]) -> Fallible<Vec<(String, Doc, Doc)>> {
        let ids: Vec<&str> = docs.iter().map(|(id, _)| id.split_once(':').map_or("", |(_, other)| other)).collect();
        let keys: Vec<Key> = ids.iter().map(|id| Key::new(kind, id)).collect();
        let found = self.engine.store.get(&keys).await?;
        Ok(ids
            .iter()
            .zip(docs)
            .zip(found)
            .map(|((id, (_, doc)), other)| ((*id).to_owned(), doc.clone(), other))
            .collect())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Graded {
    grade: String,
}

/// The caller's organizations; every one for an admin.
async fn orgs(State(api): Shared, headers: HeaderMap, Query(page): Query<Page>) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let seen = |id: &str, org: &Doc, grade: &Value| {
        let name = org.body.as_ref().map_or(Value::Null, |org| org["name"].clone());
        json!({"id": id, "name": name, "grade": grade})
    };
    if caller.is_admin() {
        let found = api.engine.store.list(page.listed(ORGS, None)).await?;
        return Ok(page.of(found.iter().map(|(id, doc)| seen(id, doc, &json!(caller.role))).collect()));
    }
    let before = page.before().map(|id| format!("{}:{id}", caller.account));
    let mut of = page.listed(MEMBERSHIPS, Some(&caller.account));
    of.before = before.as_deref();
    let found = api.engine.store.list(of).await?;
    let found = api.others(ORGS, &found).await?;
    let items = found.iter().map(|(id, member, org)| {
        seen(id, org, &member.body.as_ref().map_or(Value::Null, |member| member["grade"].clone()))
    });
    Ok(page.of(items.collect()))
}

async fn create(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let name = sound_name(&body::<Named>(&bytes)?.name)?;
    let id = new_id(api.engine.now());
    let (api, caller, id, name) = (&*api, &caller, &id, &name);
    let work = |mut tx: Tx| async move {
        put_org(&mut tx, id, &Org { name: name.clone(), ..Org::default() }).await?;
        api.set_grade(&mut tx, id, &caller.account, Some(api.top())).await?;
        tell(&mut tx, "created", id, json!({"name": name}), caller);
        Ok((tx, ()))
    };
    api.engine.committed(work).await?;
    Ok((StatusCode::CREATED, Json(json!({"id": id, "name": name, "grade": api.top()}))).into_response())
}

/// An organization, with how many members it has of each grade.
async fn org(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let (caller, id) = (api.auth.caller(&headers).await?, place(&given, "org"));
    let mut tx = api.engine.tx();
    let member = api.member_of(&mut tx, &caller, id).await?;
    let Org { name, members } = org_doc(&mut tx, id).await?;
    let grades = &api.engine.spec.grades;
    Ok(Json(json!({"id": id, "name": name, "grade": member.grade, "members": members, "grades": grades}))
        .into_response())
}

async fn rename(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    let (caller, id) = (api.auth.caller(&headers).await?, place(&given, "org"));
    let (api, caller, bytes) = (&*api, &caller, &bytes);
    let work = |mut tx: Tx| async move {
        api.manager_of(&mut tx, caller, id).await?;
        let name = sound_name(&body::<Named>(bytes)?.name)?;
        let was = org_doc(&mut tx, id).await?;
        put_org(&mut tx, id, &Org { name: name.clone(), ..was }).await?;
        tell(&mut tx, "renamed", id, json!({"name": name}), caller);
        Ok((tx, name))
    };
    let name = api.engine.committed(work).await?;
    Ok(Json(json!({"id": id, "name": name})).into_response())
}

async fn members(State(api): Shared, headers: HeaderMap, given: Given, Query(page): Query<Page>) -> Answered {
    let (caller, org) = (api.auth.caller(&headers).await?, place(&given, "org"));
    api.member_of(&mut api.engine.tx(), &caller, org).await?;
    let before = page.before().map(|id| format!("{org}:{id}"));
    let mut of = page.listed(MEMBERS, Some(org));
    of.before = before.as_deref();
    let found = api.engine.store.list(of).await?;
    let found = api.others(ACCOUNTS, &found).await?;
    let items = found.iter().map(|(id, member, account)| {
        let field = |doc: &Doc, name: &str| doc.body.as_ref().map_or(Value::Null, |body| body[name].clone());
        json!({"id": id, "email": field(account, "email"), "grade": field(member, "grade")})
    });
    Ok(page.of(items.collect()))
}

async fn change_member(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let (org, id) = (place(&given, "org"), place(&given, "p1"));
    let (api, caller, bytes) = (&*api, &caller, &bytes);
    let work = |mut tx: Tx| async move {
        api.manager_of(&mut tx, caller, org).await?;
        let Graded { grade } = body(bytes)?;
        api.known_grade(&grade)?;
        grade_of(&mut tx, org, id).await?.ok_or_else(|| missing("member"))?;
        api.set_grade(&mut tx, org, id, Some(&grade)).await?;
        tell(&mut tx, "changed", org, json!({"account": id, "grade": grade}), caller);
        Ok((tx, grade))
    };
    let grade = api.engine.committed(work).await?;
    Ok(Json(json!({"id": id, "grade": grade})).into_response())
}

/// Takes a member out. Anyone may leave; others are removed by who manages.
async fn remove_member(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let (org, id) = (place(&given, "org"), place(&given, "p1"));
    let (api, caller) = (&*api, &caller);
    let work = |mut tx: Tx| async move {
        if id == caller.account {
            api.member_of(&mut tx, caller, org).await?;
        } else {
            api.manager_of(&mut tx, caller, org).await?;
        }
        grade_of(&mut tx, org, id).await?.ok_or_else(|| missing("member"))?;
        api.set_grade(&mut tx, org, id, None).await?;
        tell(&mut tx, "left", org, json!({"account": id}), caller);
        Ok((tx, ()))
    };
    api.engine.committed(work).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn invites(State(api): Shared, headers: HeaderMap, given: Given, Query(page): Query<Page>) -> Answered {
    let (caller, org) = (api.auth.caller(&headers).await?, place(&given, "org"));
    api.manager_of(&mut api.engine.tx(), &caller, org).await?;
    let found = api.engine.store.list(page.listed(INVITES, Some(org))).await?;
    Ok(page.of(found.iter().map(|(id, doc)| seen_invite(id, doc.body.as_ref())).collect()))
}

fn seen_invite(id: &str, invite: Option<&Value>) -> Value {
    let field = |name: &str| invite.map_or(Value::Null, |invite| invite[name].clone());
    json!({"id": id, "grade": field("grade"), "until": field("until")})
}

/// Makes a code that one person joins with. It is told here and not kept.
async fn invite(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    let (caller, org) = (api.auth.caller(&headers).await?, place(&given, "org"));
    let code = secret(CODE)?;
    let id = hash(&code);
    let (api, caller, bytes, id) = (&*api, &caller, &bytes, &id);
    let work = |mut tx: Tx| async move {
        api.manager_of(&mut tx, caller, org).await?;
        let Graded { grade } = body(bytes)?;
        api.known_grade(&grade)?;
        let invite = Invite { grade, by: caller.account.clone(), until: tx.now + INVITE_DAYS * DAY_MS };
        let kept = serde_json::to_value(&invite).map_err(|error| Fault::new(500, error.to_string()))?;
        tx.put(Key::new(INVITES, id), org, Some(kept.clone()), None).await?;
        tell(&mut tx, "invited", org, json!({"grade": invite.grade}), caller);
        Ok((tx, kept))
    };
    let kept = api.engine.committed(work).await?;
    let mut made = seen_invite(id, Some(&kept));
    made["code"] = json!(code);
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

async fn revoke(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let (org, id) = (place(&given, "org"), place(&given, "p1"));
    let (api, caller) = (&*api, &caller);
    let work = |mut tx: Tx| async move {
        api.manager_of(&mut tx, caller, org).await?;
        let key = Key::new(INVITES, id);
        let kept = tx.get(&key).await?;
        if kept.body.is_none() || kept.owner != org {
            return Err(missing("invitation"));
        }
        tx.put(key, org, None, None).await?;
        Ok((tx, ()))
    };
    api.engine.committed(work).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Joins the organization that a code is for. The code is used up with it.
async fn join(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Code {
        code: String,
    }
    let caller = api.auth.caller(&headers).await?;
    let key = Key::new(INVITES, &hash(&body::<Code>(&bytes)?.code));
    let (api, caller, key) = (&*api, &caller, &key);
    let work = |mut tx: Tx| async move {
        // The same for one that never was, is used up, ran out or was made by who may not any more.
        let gone = || Fault::new(404, "this invitation does not hold; ask for a new one");
        let kept = tx.get(key).await?;
        let invite = kept.body.and_then(|body| serde_json::from_value::<Invite>(body).ok()).ok_or_else(gone)?;
        let id = kept.owner;
        if invite.until <= tx.now || !manages(&mut tx, api.top(), &id, &invite.by).await? {
            return Err(gone());
        }
        if grade_of(&mut tx, &id, &caller.account).await?.is_some() {
            return Err(Fault::new(409, "you are a member already"));
        }
        tx.put(key.clone(), &id, None, None).await?;
        api.set_grade(&mut tx, &id, &caller.account, Some(&invite.grade)).await?;
        tell(&mut tx, "joined", &id, json!({"account": caller.account, "grade": invite.grade}), caller);
        let name = org_doc(&mut tx, &id).await?.name;
        Ok((tx, json!({"id": id, "name": name, "grade": invite.grade})))
    };
    let joined = api.engine.committed(work).await?;
    Ok((StatusCode::CREATED, Json(joined)).into_response())
}

/// Whether `account` manages `org` by now, as whoever made an invitation or a key
/// has to for it to hold: a member of the grade `top`, or an admin.
pub(super) async fn manages(tx: &mut Tx, top: &str, org: &str, account: &str) -> Fallible<bool> {
    let Ok(found) = Account::read(&tx.get(&Key::new(ACCOUNTS, account)).await?) else {
        return Ok(false);
    };
    let may = found.role == ADMIN || grade_of(tx, org, account).await?.as_deref() == Some(top);
    Ok(may && !found.blocked)
}

/// 32 random bytes as text, after `prefix`, by which one found somewhere is known
/// for what it is.
pub(super) fn secret(prefix: &str) -> Fallible<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| Fault::new(500, error.to_string()))?;
    Ok(format!("{prefix}{}", super::base64url(&bytes)))
}

/// What stands for a secret in the store.
pub(super) fn hash(code: &str) -> String {
    Sha256::digest(code.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}
