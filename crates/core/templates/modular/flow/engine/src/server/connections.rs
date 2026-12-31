//! An organization that has its members sign in with a provider of its own.
//!
//! Whoever runs that provider can have it say anything, so what it says holds for the
//! organization alone. Whom it signs in gets an account of its own for it, which neither
//! an email nor a password leads to and which no account of before becomes, and a session
//! that gets at nothing but the organization.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::auth::{ACCOUNTS, Account, Auth, put, sound_email};
use super::http::{Answered, Api, Shared, body, missing};
use super::letters::{HOUR_MS, count};
use super::oidc::{Identity, Provider};
use super::orgs::tell;
use super::routes::{Given, place};
use super::sso::{OF_ORG, stale};
use crate::access::{CONNECTIONS, Caller, Via, grade_of};
use crate::engine::{Fallible, Fault, new_id};
use crate::store::Key;
use crate::tx::Tx;

/// Which account an identity has in an organization.
const MEMBER_IDENTITIES: &str = "_member_identity";
const LONGEST: usize = 500;
/// How often the provider of an organization is set in an hour: each has this server ask it.
const MOST_TRIED: u64 = 30;

/// How an organization is connected to its provider.
#[derive(Clone, Serialize, Deserialize)]
struct Connection {
    /// Another one if anything of the provider changes, so that sessions by it end and who has
    /// everyone sign in with it showed that it works.
    id: String,
    /// Another one only if the issuer or the client does: until then, keys and invitations by
    /// whom it let in hold.
    origin: String,
    issuer: String,
    client: String,
    /// Sealed with the key of the app.
    secret: String,
    /// The grade of whoever signs in and is no member yet.
    grade: String,
    /// Whether members get in no other way.
    enforced: bool,
}

/// What the secret of an organization is sealed as.
fn sealed_as(org: &str) -> String {
    format!("provider secret {org}")
}

async fn connection_of(tx: &mut Tx, org: &str) -> Fallible<Option<Connection>> {
    let Some(kept) = tx.get(&Key::new(CONNECTIONS, org)).await?.body else {
        return Ok(None);
    };
    let read = serde_json::from_value(kept);
    read.map(Some).map_err(|error| Fault::new(500, format!("the connection of {org} does not read: {error}")))
}

impl Auth {
    /// The provider of `org`, if it has one.
    pub(super) async fn connected(&self, org: &str) -> Fallible<Option<(Via, Provider)>> {
        let Some(Connection { id, issuer, client, secret, .. }) = connection_of(&mut self.engine.tx(), org).await?
        else {
            return Ok(None);
        };
        let secret = self.signer.unsealed(&sealed_as(org), &secret).ok_or_else(|| {
            Fault::new(409, "APP_TOKEN_KEY changed since this organization entered its client secret: enter it again")
        })?;
        Ok(Some((Via { org: org.to_owned(), connection: id }, Provider { issuer, id: client, secret })))
    }
}

impl Api {
    /// The session for `who`, whom the provider behind `via` signed in.
    pub(super) async fn let_in(&self, via: &Via, who: &Identity) -> Fallible<Value> {
        let fresh = &new_id(self.engine.now());
        let work = |mut tx: Tx| async move {
            let connection = connection_of(&mut tx, &via.org).await?;
            let connection = connection.filter(|one| one.id == via.connection).ok_or_else(stale)?;
            let id = self.member_known_as(&mut tx, via, &connection, who, fresh).await?;
            let mut account = Account::read(&tx.get(&Key::new(ACCOUNTS, &id)).await?)?;
            if account.blocked {
                return Err(Fault::new(403, "this account is blocked"));
            }
            if account.provider.as_ref() != Some(&connection.origin) {
                // The organization left this provider and came back. What they made before does
                // not hold again.
                let standing = account.standing + 1;
                account = Account { provider: Some(connection.origin.clone()), standing, ..account };
                put(&mut tx, &id, &account).await?;
            }
            self.join_by(&mut tx, &id, &via.org, &connection).await?;
            Ok((tx, (id, account)))
        };
        let (id, account) = self.engine.committed(work).await?;
        Ok(self.auth.signed_in_via(&id, &account, via))
    }

    /// The account of `who` in the organization: the one from before or a new one, called `fresh`.
    async fn member_known_as(
        &self,
        tx: &mut Tx,
        via: &Via,
        connection: &Connection,
        who: &Identity,
        fresh: &str,
    ) -> Fallible<String> {
        let known_as = [via.org.as_str(), &connection.issuer, &connection.client, &who.subject];
        let known_as = serde_json::to_string(&known_as).map_err(|error| Fault::new(500, error.to_string()))?;
        let place = Key::new(MEMBER_IDENTITIES, &super::digest(&known_as));
        let known = tx.get(&place).await?.body.unwrap_or_default();
        if let Some(id) = known["account"].as_str() {
            return Ok(id.to_owned());
        }
        if !self.engine.spec.signup {
            return Err(Fault::new(403, "ask an admin for an account"));
        }
        let email = who.email.as_deref().and_then(|email| sound_email(email).ok()).unwrap_or_default();
        let account = Account::new(email, String::new(), &self.engine.spec.roles[0]);
        put(tx, fresh, &Account { provider: Some(connection.origin.clone()), ..account }).await?;
        tx.put(place, &via.org, Some(json!({"account": fresh})), None).await?;
        Ok(fresh.to_owned())
    }

    /// Makes `account` a member, if it is not one.
    async fn join_by(&self, tx: &mut Tx, account: &str, org: &str, connection: &Connection) -> Fallible<()> {
        if grade_of(tx, org, account).await?.is_some() {
            return Ok(());
        }
        let grade = &connection.grade;
        self.set_grade(tx, org, account, Some(grade)).await?;
        let caller = Caller { account: account.to_owned(), role: String::new(), ..Caller::system() };
        tell(tx, "joined", org, json!({"account": account, "grade": grade}), &caller);
        Ok(())
    }
}

/// The connection as who manages the organization sees it, without the secret.
fn seen(api: &Api, org: &str, connection: Option<&Connection>) -> Value {
    let sign_ins = api.sign_ins.as_ref();
    json!({
        "issuer": connection.map(|one| &one.issuer),
        "client_id": connection.map(|one| &one.client),
        "grade": connection.map(|one| &one.grade),
        "enforced": connection.is_some_and(|one| one.enforced),
        "redirect_uri": sign_ins.map(|sign_ins| sign_ins.back(&format!("{OF_ORG}{org}"))),
        "link": sign_ins.filter(|_| connection.is_some()).map(|sign_ins| sign_ins.link(org)),
    })
}

pub(super) async fn connection(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let (caller, org) = (api.auth.anyone(&headers).await?, place(&given, "org"));
    let mut tx = api.engine.tx();
    api.manager_of(&mut tx, &caller, org).await?;
    let connection = connection_of(&mut tx, org).await?;
    Ok(Json(seen(&api, org, connection.as_ref())).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
    issuer: String,
    client_id: String,
    /// Left out to keep the one there is.
    client_secret: Option<String>,
    grade: String,
    #[serde(default)]
    enforced: bool,
}

impl New {
    fn checked(self, api: &Api) -> Fallible<Self> {
        let long = |text: &str| text.trim().is_empty() || text.len() > LONGEST;
        if long(&self.issuer) || long(&self.client_id) || self.client_secret.as_deref().is_some_and(long) {
            return Err(Fault::new(400, format!("the issuer, client id and secret have 1 to {LONGEST} characters")));
        }
        api.known_grade(&self.grade)?;
        Ok(self)
    }
}

/// Connects the organization to a provider, or changes how.
pub(super) async fn connect(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    let (caller, org) = (api.auth.anyone(&headers).await?, place(&given, "org"));
    api.manager_of(&mut api.engine.tx(), &caller, org).await?;
    let sign_ins =
        api.sign_ins.as_ref().ok_or_else(|| Fault::new(503, "this server has no APP_URL to come back to"))?;
    let new = body::<New>(&bytes)?.checked(&api)?;
    let tried = |mut tx: Tx| async move {
        let counted = count(&mut tx, &format!("provider {org}"), MOST_TRIED, HOUR_MS).await;
        counted.map_err(|_| Fault::new(429, "the provider was set too often; try again later"))?;
        Ok((tx, ()))
    };
    api.engine.committed(tried).await?;
    sign_ins.of_orgs.is_there(&new.issuer).await.map_err(|error| {
        tracing::warn!(org, error, "the provider of an organization is not there");
        Fault::new(400, "there is no provider of OpenID Connect at this issuer")
    })?;
    let secret = new.client_secret.as_ref().map(|secret| api.auth.signer.sealed(&sealed_as(org), secret));
    let secret = secret.map(|sealed| sealed.ok_or_else(|| Fault::new(500, "the secret was not sealed"))).transpose()?;
    let (api, caller, new, secret, fresh) = (&*api, &caller, &new, &secret, &new_id(api.engine.now()));
    let work = |mut tx: Tx| async move {
        api.manager_of(&mut tx, caller, org).await?;
        let was = connection_of(&mut tx, org).await?;
        let same = was.filter(|was| was.issuer == new.issuer && was.client == new.client_id);
        let id = same.as_ref().filter(|_| secret.is_none()).map_or(fresh, |was| &was.id).clone();
        let origin = same.as_ref().map_or(fresh, |was| &was.origin).clone();
        let secret = secret.clone().or_else(|| same.map(|was| was.secret));
        let secret = secret.ok_or_else(|| Fault::new(400, "`client_secret` is needed for another provider"))?;
        if new.enforced && caller.via.as_ref().is_none_or(|via| via.connection != id) {
            // Else nobody might get in any more.
            return Err(Fault::new(409, "sign in with this provider, as it is now, before you have everyone do so"));
        }
        let (issuer, client) = (new.issuer.clone(), new.client_id.clone());
        let (grade, enforced) = (new.grade.clone(), new.enforced);
        let connection = Connection { id, origin, issuer, client, secret, grade, enforced };
        let kept = serde_json::to_value(&connection).map_err(|error| Fault::new(500, error.to_string()))?;
        tx.put(Key::new(CONNECTIONS, org), org, Some(kept), None).await?;
        let told = json!({"issuer": new.issuer, "grade": new.grade, "enforced": new.enforced});
        tell(&mut tx, "provider_set", org, told, caller);
        Ok((tx, connection))
    };
    let connection = api.engine.committed(work).await?;
    Ok(Json(seen(api, org, Some(&connection))).into_response())
}

/// Ends the connection, and the sessions by it.
pub(super) async fn disconnect(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let (caller, org) = (api.auth.anyone(&headers).await?, place(&given, "org"));
    let (api, caller) = (&*api, &caller);
    let work = |mut tx: Tx| async move {
        api.manager_of(&mut tx, caller, org).await?;
        connection_of(&mut tx, org).await?.ok_or_else(|| missing("provider"))?;
        tx.put(Key::new(CONNECTIONS, org), org, None, None).await?;
        tell(&mut tx, "provider_removed", org, json!({}), caller);
        Ok((tx, ()))
    };
    api.engine.committed(work).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
