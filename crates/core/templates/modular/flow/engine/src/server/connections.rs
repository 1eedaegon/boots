//! Sign-in with an organization's own provider.
//!
//! The operator of that provider controls everything it reports, so it is only trusted for that
//! organization. Its users get separate accounts that cannot be reached by email or password and
//! are never linked to existing accounts. Their sessions only have access to the organization.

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

/// The account of an identity in an organization.
const MEMBER_IDENTITIES: &str = "_member_identity";
const LONGEST: usize = 500;
/// How often the provider can be changed per hour. Each change sends requests to it.
const MOST_TRIED: u64 = 30;

/// The stored connection of an organization.
#[derive(Clone, Serialize, Deserialize)]
struct Connection {
    /// Changes with every change of the provider. Its sessions then end, and enforcing it again
    /// requires a new sign-in with it.
    id: String,
    /// Changes only with the issuer or the client. Until then, keys and invitations of its accounts
    /// stay valid.
    origin: String,
    issuer: String,
    client: String,
    /// Encrypted with the key of the app.
    secret: String,
    /// The grade of new members.
    grade: String,
    /// Whether members can only sign in with this provider.
    enforced: bool,
}

/// The purpose used to encrypt the secret of an organization.
fn sealed_as(org: &str) -> String {
    format!("provider secret {org}")
}

async fn connection_of(tx: &mut Tx, org: &str) -> Fallible<Option<Connection>> {
    let Some(kept) = tx.get(&Key::new(CONNECTIONS, org)).await?.body else {
        return Ok(None);
    };
    let read = serde_json::from_value(kept);
    read.map(Some).map_err(|error| Fault::new(500, format!("the connection of {org} is invalid: {error}")))
}

impl Auth {
    /// The provider of `org`, if it has one.
    pub(super) async fn connected(&self, org: &str) -> Fallible<Option<(Via, Provider)>> {
        let Some(Connection { id, issuer, client, secret, .. }) = connection_of(&mut self.engine.tx(), org).await?
        else {
            return Ok(None);
        };
        let secret = self.signer.unsealed(&sealed_as(org), &secret).ok_or_else(|| {
            Fault::new(409, "APP_TOKEN_KEY has changed: enter the client secret of this organization again")
        })?;
        Ok(Some((Via { org: org.to_owned(), connection: id }, Provider { issuer, id: client, secret })))
    }
}

impl Api {
    /// Creates a session for `who`, signed in by the provider of `via`.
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
                // The provider was removed and added again. Keys and invitations from before stay
                // invalid.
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

    /// The account of `who` in the organization: the existing one, or a new one with the id
    /// `fresh`.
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
            return Err(Fault::new(403, "sign-up is closed; ask an admin for an account"));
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

/// The connection as shown to managers, without the secret.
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
    /// If missing, the existing secret is kept.
    client_secret: Option<String>,
    grade: String,
    #[serde(default)]
    enforced: bool,
}

impl New {
    fn checked(self, api: &Api) -> Fallible<Self> {
        let long = |text: &str| text.trim().is_empty() || text.len() > LONGEST;
        if long(&self.issuer) || long(&self.client_id) || self.client_secret.as_deref().is_some_and(long) {
            return Err(Fault::new(
                400,
                format!("the issuer, client id and secret must have 1 to {LONGEST} characters"),
            ));
        }
        api.known_grade(&self.grade)?;
        Ok(self)
    }
}

/// Creates or changes the connection.
pub(super) async fn connect(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    let (caller, org) = (api.auth.anyone(&headers).await?, place(&given, "org"));
    api.manager_of(&mut api.engine.tx(), &caller, org).await?;
    let sign_ins = api.sign_ins.as_ref().ok_or_else(|| Fault::new(503, "APP_URL is not set on this server"))?;
    let new = body::<New>(&bytes)?.checked(&api)?;
    let tried = |mut tx: Tx| async move {
        let counted = count(&mut tx, &format!("provider {org}"), MOST_TRIED, HOUR_MS).await;
        counted.map_err(|_| Fault::new(429, "the provider was changed too often; try again later"))?;
        Ok((tx, ()))
    };
    api.engine.committed(tried).await?;
    sign_ins.of_orgs.is_there(&new.issuer).await.map_err(|error| {
        tracing::warn!(org, error, "the provider of an organization is not reachable");
        Fault::new(400, "there is no OpenID Connect provider at this issuer")
    })?;
    let secret = new.client_secret.as_ref().map(|secret| api.auth.signer.sealed(&sealed_as(org), secret));
    let secret =
        secret.map(|sealed| sealed.ok_or_else(|| Fault::new(500, "the secret could not be encrypted"))).transpose()?;
    let (api, caller, new, secret, fresh) = (&*api, &caller, &new, &secret, &new_id(api.engine.now()));
    let work = |mut tx: Tx| async move {
        api.manager_of(&mut tx, caller, org).await?;
        let was = connection_of(&mut tx, org).await?;
        let same = was.filter(|was| was.issuer == new.issuer && was.client == new.client_id);
        let id = same.as_ref().filter(|_| secret.is_none()).map_or(fresh, |was| &was.id).clone();
        let origin = same.as_ref().map_or(fresh, |was| &was.origin).clone();
        let secret = secret.clone().or_else(|| same.map(|was| was.secret));
        let secret = secret.ok_or_else(|| Fault::new(400, "`client_secret` is required for a new provider"))?;
        if new.enforced && caller.via.as_ref().is_none_or(|via| via.connection != id) {
            // Otherwise all members could be locked out.
            return Err(Fault::new(
                409,
                "save the provider with `enforced: false` and sign in with it before enforcing it",
            ));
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

/// Removes the connection and ends its sessions.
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
