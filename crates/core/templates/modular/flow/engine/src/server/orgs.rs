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

use super::auth::{ACCOUNTS, Account, DAY_MS, sound_email};
use super::connections::{connect, connection, disconnect};
use super::http::{Answered, Api, Page, Shared, body, missing};
use super::letters::{Due, count, count_to, tell_due};
use super::routes::{Given, Routes, place};
use super::signer::Signer;
use crate::access::{CONNECTIONS, Caller, MEMBERSHIPS, Member, ORGS, Since, grade_of, manages, membership};
use crate::engine::{Fallible, Fault, new_id};
use crate::letter::Letter;
use crate::spec::{ORG, no_such};
use crate::store::{Doc, Key};
use crate::tx::{Author, Tx};

/// Memberships as `org:account`, owned by the organization.
const MEMBERS: &str = "_member";
/// Invitations by the hash of their code, owned by the organization.
pub(crate) const INVITES: &str = "_invite";
const INVITE_DAYS: i64 = 7;
/// What a code begins with, so that one found somewhere is known for what it is.
const CODE: &str = "inv_";
const LONGEST_NAME: usize = 80;
/// How many invitations an account may have mailed in a day.
const MOST_MAILED: u64 = 50;
/// How many an address gets in a day from all organizations together.
const MOST_TO_ONE: u64 = 20;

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
    /// Who made it, and since when they managed the organization. It holds until
    /// they do not, and not again if they do later.
    by: String,
    since: Since,
    until: i64,
    /// Where it is mailed, and what its code is made from with the key of the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seed: Option<String>,
}

/// The code of an invitation made from `seed`.
fn code_of(signer: &Signer, seed: &str) -> String {
    format!("{CODE}{}", signer.signature("invite", seed))
}

/// Where the invitation `id` is mailed, and its link; none if it does not hold any more.
pub(super) async fn invited(tx: &mut Tx, signer: &Signer, id: &str) -> Fallible<Option<(String, Letter, String)>> {
    let kept = tx.get(&Key::new(INVITES, id)).await?;
    let invite = kept.body.and_then(|body| serde_json::from_value::<Invite>(body).ok());
    let Some(Invite { email: Some(email), seed: Some(seed), by, .. }) = invite.filter(|one| one.until > tx.now) else {
        return Ok(None);
    };
    let org = org_doc(tx, &kept.owner).await?.name;
    let by = tx.get(&Key::new(ACCOUNTS, &by)).await?.body.unwrap_or_default();
    let by = by["email"].as_str().unwrap_or_default().to_owned();
    Ok(Some((email, Letter::Invite { org, by }, format!("invite={}", code_of(signer, &seed)))))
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
        .add("GET", "/orgs/{org}/provider", connection)
        .add("PUT", "/orgs/{org}/provider", connect)
        .add("DELETE", "/orgs/{org}/provider", disconnect)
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

pub(super) fn tell(tx: &mut Tx, what: &str, org: &str, data: Value, caller: &Caller) {
    tx.tell(format!("{ORG}.{what}"), &Key::new(ORG, org), data, &author(caller, org));
}

pub(super) fn sound_name(name: &str) -> Fallible<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > LONGEST_NAME {
        return Err(Fault::new(400, format!("a name has 1 to {LONGEST_NAME} characters")));
    }
    // It is written in mail, where a new line could pass for words of the app.
    if name.contains(char::is_control) {
        return Err(Fault::new(400, "a name is one line of text"));
    }
    Ok(name.to_owned())
}

impl Api {
    /// Turns away whoever did not show that the address of the account is theirs, if this
    /// app has a way to. Whom it belongs to may get the account later, and would then be in
    /// organizations with people that someone else chose.
    async fn shown_theirs(&self, tx: &mut Tx, caller: &Caller) -> Fallible<()> {
        if caller.is_admin() || !(self.auth.links || self.sign_ins.as_ref().is_some_and(|sign_ins| sign_ins.offers())) {
            return Ok(());
        }
        if Account::read(&tx.get(&Key::new(ACCOUNTS, &caller.account)).await?)?.confirmed {
            return Ok(());
        }
        Err(Fault::new(403, "confirm your email address first"))
    }

    /// The grade whoever makes an organization has, which manages it.
    pub fn top(&self) -> &str {
        &self.engine.spec.grades[0]
    }

    /// `caller` within the organization of the path, by what they are in it in `tx`.
    async fn member_of(&self, tx: &mut Tx, caller: &Caller, org: &str) -> Fallible<Member> {
        caller.within(tx, Some(org)).await?.member.ok_or_else(no_org)
    }

    /// Turns away who does not manage the organization.
    /// Says since when others do, as `manages`.
    pub async fn manager_of(&self, tx: &mut Tx, caller: &Caller, org: &str) -> Fallible<Since> {
        caller.still_signed_in(tx).await?;
        self.member_of(tx, caller, org).await?;
        let since = manages(tx, self.top(), org, &caller.account).await?;
        since.ok_or_else(|| Fault::new(403, format!("this is for: {}", self.top())))
    }

    pub fn known_grade(&self, grade: &str) -> Fallible<()> {
        let grades = &self.engine.spec.grades;
        if grades.iter().any(|known| known == grade) {
            return Ok(());
        }
        Err(Fault::new(400, no_such("grade", grade, grades.iter())))
    }

    /// Makes `account` a member of this grade, or no member any more.
    pub(super) async fn set_grade(&self, tx: &mut Tx, org: &str, account: &str, grade: Option<&str>) -> Fallible<()> {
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
    let caller = api.auth.anyone(&headers).await?;
    let seen = |id: &str, org: &Doc, grade: &Value, connection: Option<&Doc>| {
        let name = org.body.as_ref().map_or(Value::Null, |org| org["name"].clone());
        let connection = connection.and_then(|doc| doc.body.as_ref());
        let provider = connection.map(|body| if body["enforced"] == true { "required" } else { "offered" });
        json!({"id": id, "name": name, "grade": grade, "provider": provider})
    };
    if caller.is_admin() {
        let found = api.engine.store.list(page.listed(ORGS, None)).await?;
        return Ok(page.of(found.iter().map(|(id, doc)| seen(id, doc, &json!(caller.role), None)).collect()));
    }
    let before = page.before().map(|id| format!("{}:{id}", caller.account));
    let mut of = page.listed(MEMBERSHIPS, Some(&caller.account));
    of.before = before.as_deref();
    let found = api.engine.store.list(of).await?;
    let (named, connected) = tokio::try_join!(api.others(ORGS, &found), api.others(CONNECTIONS, &found))?;
    let items = named.iter().zip(&connected).map(|((id, member, org), (_, _, connection))| {
        let grade = member.body.as_ref().map_or(Value::Null, |member| member["grade"].clone());
        seen(id, org, &grade, Some(connection))
    });
    let only = |one: &Value| caller.via.as_ref().is_none_or(|via| one["id"] == via.org);
    let items = items.filter(only);
    Ok(page.of(items.collect()))
}

async fn create(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let name = sound_name(&body::<Named>(&bytes)?.name)?;
    let id = new_id(api.engine.now());
    let (api, caller, id, name) = (&*api, &caller, &id, &name);
    let work = |mut tx: Tx| async move {
        caller.still_signed_in(&mut tx).await?;
        api.shown_theirs(&mut tx, caller).await?;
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
    let (caller, id) = (api.auth.anyone(&headers).await?, place(&given, "org"));
    let mut tx = api.engine.tx();
    let member = api.member_of(&mut tx, &caller, id).await?;
    let Org { name, members } = org_doc(&mut tx, id).await?;
    let grades = &api.engine.spec.grades;
    Ok(Json(json!({"id": id, "name": name, "grade": member.grade, "members": members, "grades": grades}))
        .into_response())
}

async fn rename(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    let (caller, id) = (api.auth.anyone(&headers).await?, place(&given, "org"));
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
    let (caller, org) = (api.auth.anyone(&headers).await?, place(&given, "org"));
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
    let caller = api.auth.anyone(&headers).await?;
    let (org, id) = (place(&given, "org"), place(&given, "p1"));
    let (api, caller, bytes) = (&*api, &caller, &bytes);
    let work = |mut tx: Tx| async move {
        api.manager_of(&mut tx, caller, org).await?;
        let Graded { grade } = body(bytes)?;
        api.known_grade(&grade)?;
        let was = grade_of(&mut tx, org, id).await?.ok_or_else(|| missing("member"))?;
        if was == grade {
            return Ok((tx, grade));
        }
        api.set_grade(&mut tx, org, id, Some(&grade)).await?;
        tell(&mut tx, "changed", org, json!({"account": id, "grade": grade}), caller);
        Ok((tx, grade))
    };
    let grade = api.engine.committed(work).await?;
    Ok(Json(json!({"id": id, "grade": grade})).into_response())
}

/// Takes a member out. Anyone may leave; others are removed by who manages.
async fn remove_member(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let caller = api.auth.anyone(&headers).await?;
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
    let (caller, org) = (api.auth.anyone(&headers).await?, place(&given, "org"));
    api.manager_of(&mut api.engine.tx(), &caller, org).await?;
    let found = api.engine.store.list(page.listed(INVITES, Some(org))).await?;
    Ok(page.of(found.iter().map(|(id, doc)| seen_invite(id, doc.body.as_ref())).collect()))
}

fn seen_invite(id: &str, invite: Option<&Value>) -> Value {
    let field = |name: &str| invite.map_or(Value::Null, |invite| invite[name].clone());
    json!({"id": id, "grade": field("grade"), "until": field("until"), "email": field("email")})
}

/// Makes a code that one person joins with. It is told here and not kept. With an
/// `email`, it is mailed there as well.
async fn invite(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    let (caller, org) = (api.auth.anyone(&headers).await?, place(&given, "org"));
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct New {
        grade: String,
        /// Where to mail it, if it is to be mailed.
        email: Option<String>,
    }
    let seed = secret("")?;
    let code = code_of(&api.auth.signer, &seed);
    let id = hash(&code);
    let (api, caller, bytes, id, seed) = (&*api, &caller, &bytes, &id, &seed);
    let work = |mut tx: Tx| async move {
        let since = api.manager_of(&mut tx, caller, org).await?;
        let New { grade, email } = body(bytes)?;
        api.known_grade(&grade)?;
        let email = email.map(|email| sound_email(&email)).transpose()?;
        if let Some(email) = &email {
            api.auth.sends_links()?;
            let sender = Account::read(&tx.get(&Key::new(ACCOUNTS, &caller.account)).await?)?;
            if !sender.confirmed {
                return Err(Fault::new(403, "confirm your own address before you invite by mail"));
            }
            // By organization, so that one does not use up what another may send.
            count_to(&mut tx, &format!("invite {org}"), email).await?;
            count(&mut tx, &format!("invites to {email}"), MOST_TO_ONE, DAY_MS).await?;
            count(&mut tx, &format!("invites by {}", caller.account), MOST_MAILED, DAY_MS).await?;
            tell_due(&mut tx, Due::Invite { invite: id.clone() }, &caller.account);
        }
        let seed = email.as_ref().map(|_| seed.clone());
        let until = tx.now + INVITE_DAYS * DAY_MS;
        let invite = Invite { grade, by: caller.account.clone(), since, until, email, seed };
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
    let caller = api.auth.anyone(&headers).await?;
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
        caller.still_signed_in(&mut tx).await?;
        api.shown_theirs(&mut tx, caller).await?;
        // The same for one that never was, is used up, ran out or was made by who may not any more.
        let gone = || Fault::new(404, "this invitation does not hold; ask for a new one");
        let kept = tx.get(key).await?;
        let invite = kept.body.and_then(|body| serde_json::from_value::<Invite>(body).ok()).ok_or_else(gone)?;
        let id = kept.owner;
        let since = manages(&mut tx, api.top(), &id, &invite.by).await?;
        if invite.until <= tx.now || since != Some(invite.since) {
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
