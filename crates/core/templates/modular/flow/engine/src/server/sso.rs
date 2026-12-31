//! Sign-in with a provider such as Google. The flow:
//!
//! 1. A client requests a sign-in and gets the address of the provider's page and a secret.
//! 2. The provider signs the user in and redirects the browser back here.
//! 3. The browser is redirected to the app with a short-lived token.
//! 4. The client exchanges the token and the secret for a session. Only then is an account created
//!    or changed.
//!
//! A sign-in that someone else started or completed therefore has no effect. It works the same for
//! desktop and mobile apps, which use a separate browser. Nothing is written to the store during
//! the flow.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::auth::{ACCOUNTS, Account, Auth, EMAILS, put, sound_email};
use super::http::{Answered, Shared, body, missing};
use super::oidc::{Asked, Identity, Oidc, Provider, sound_url};
use super::routes::Routes;
use crate::access::Via;
use crate::app::App;
use crate::engine::{Fallible, Fault, new_id};
use crate::spec::ADMIN;
use crate::sso::Sso;
use crate::store::Key;
use crate::tx::Tx;

/// The account of an identity at a provider.
const IDENTITIES: &str = "_identity";
/// The name prefix of organizations' providers, followed by the organization id.
pub(super) const OF_ORG: &str = "org-";
/// The maximum time for signing in at the provider.
const ASKED_MS: i64 = 10 * 60_000;
/// How long the token from the redirect can be exchanged.
const TRADED_MS: i64 = 2 * 60_000;

/// The maximum number of remembered completed sign-ins.
const MOST_USED: usize = 10_000;

/// Sign-in errors, as shown to the app.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Refused {
    /// The user cancelled, or the provider refused.
    Cancelled,
    Failed,
}

/// The signed-in user, passed through the browser.
#[derive(Serialize, Deserialize)]
struct Vouched {
    who: Identity,
    /// The organization, if it is the provider of one.
    via: Option<Via>,
    until: i64,
    /// The digest of the client's secret.
    secret: String,
}

/// The sign-in providers of the app.
pub(super) struct SignIns {
    oidc: Oidc,
    /// For providers of organizations.
    pub of_orgs: Oidc,
    offered: Vec<(Sso, Provider)>,
    /// The address of the web app, which also serves `/api`.
    url: String,
    /// Opens the desktop and mobile apps; see `App::app_link`.
    link: Option<String>,
    /// Completed sign-ins and their expiry.
    used: Mutex<HashMap<String, i64>>,
}

impl SignIns {
    /// Enables the providers for which `client` returns an id and a secret.
    pub fn new(
        app: &App,
        url: &str,
        client: impl Fn(&Sso) -> Result<Option<(String, String)>, String>,
    ) -> Result<Option<Self>, String> {
        let mut offered = Vec::new();
        for sso in &app.sso {
            let sound = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
            if sso.name.is_empty() || !sso.name.chars().all(sound) || sso.name.starts_with(OF_ORG) {
                return Err(format!(
                    "`{}` is not a valid provider name: use a-z, 0-9 and `-`, and do not start with `{OF_ORG}`",
                    sso.name
                ));
            }
            sound_url(&sso.issuer)?;
            if let Some((id, secret)) = client(sso)? {
                offered.push((sso.clone(), Provider { issuer: sso.issuer.clone(), id, secret }));
            }
        }
        if offered.is_empty() && !app.has_orgs() {
            return Ok(None);
        }
        // During development, an organization's provider can also run on localhost.
        let here = sound_url(url).is_ok_and(|url| url.scheme() == "http");
        let of_orgs = if here || cfg!(test) { Oidc::new()? } else { Oidc::guarded()? };
        let (url, link) = (url.to_owned(), app.link.clone());
        Ok(Some(Self { oidc: Oidc::new()?, of_orgs, offered, url, link, used: Mutex::default() }))
    }

    /// The redirect URI. Each provider has its own, so that a response of one cannot be used for
    /// another.
    pub fn back(&self, name: &str) -> String {
        format!("{}/api/sso/{name}/callback", self.url)
    }

    /// The sign-in link of an organization.
    pub fn link(&self, org: &str) -> String {
        format!("{}/#org={org}", self.url)
    }

    /// Whether this is the first response for the sign-in `id`. Each one causes a request to the
    /// provider with the app's secret, so repeats are ignored.
    fn is_first(&self, id: &str, until: i64, now: i64) -> bool {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        if used.len() >= MOST_USED {
            used.retain(|_, until| *until > now);
        }
        if used.len() >= MOST_USED {
            used.clear();
        }
        used.insert(id.to_owned(), until).is_none()
    }

    /// Whether the app offers a provider for all users, which can confirm an address.
    pub fn offers(&self) -> bool {
        !self.offered.is_empty()
    }

    /// The address to return to: the web app or the installed app.
    fn onward(&self, to_app: bool, said: &str) -> String {
        match self.link.as_ref().filter(|_| to_app) {
            // After `#`, so that it is not sent to the web server if no app opens.
            Some(link) if link.contains("://") => format!("{link}#{said}"),
            Some(scheme) => format!("{scheme}://sso?{said}"),
            None => format!("{}/#{said}", self.url),
        }
    }
}

/// The state sent through the provider: the provider, the target app, the expiry, and the digest of
/// the client's secret.
struct Began<'a> {
    provider: &'a str,
    to_app: bool,
    until: i64,
    id: &'a str,
    secret: &'a str,
}

impl<'a> Began<'a> {
    fn read(said: &'a str) -> Option<Self> {
        let mut parts = said.split('.');
        let (provider, to, until) = (parts.next()?, parts.next()?, parts.next()?.parse().ok()?);
        let (id, secret) = (parts.next()?, parts.next()?);
        Some(Self { provider, to_app: to == "app", until, id, secret })
    }
}

/// A provider and its owner.
struct Found<'a> {
    provider: Provider,
    oidc: &'a Oidc,
    /// The organization, or none for a provider of the app.
    via: Option<Via>,
}

impl Auth {
    async fn provider<'a>(&self, sign_ins: &'a SignIns, name: &str) -> Fallible<Found<'a>> {
        if let Some(org) = name.strip_prefix(OF_ORG) {
            let (via, provider) = self.connected(org).await?.ok_or_else(|| missing("provider"))?;
            return Ok(Found { provider, oidc: &sign_ins.of_orgs, via: Some(via) });
        }
        let found = sign_ins.offered.iter().find(|(sso, _)| sso.name == name);
        let (_, provider) = found.ok_or_else(|| missing("provider"))?;
        Ok(Found { provider: provider.clone(), oidc: &sign_ins.oidc, via: None })
    }

    /// The address of the sign-in page, and the secret for the exchange.
    async fn begin(&self, sign_ins: &SignIns, name: &str, to_app: bool) -> Fallible<Value> {
        let found = self.provider(sign_ins, name).await?;
        if to_app && sign_ins.link.is_none() {
            return Err(Fault::new(400, "this app has no `app_link`"));
        }
        let secret = super::random().map_err(|error| Fault::new(500, error))?;
        let now = self.engine.now();
        let to = if to_app { "app" } else { "web" };
        let said = format!("{name}.{to}.{}.{}.{}", now + ASKED_MS, new_id(now), super::digest(&secret));
        let state = format!("{said}.{}", self.signer.signature("sso", &said));
        let (nonce, verifier) = self.kept_back(&said);
        let asked = Asked { back: &sign_ins.back(name), nonce: &nonce, verifier: &verifier };
        let page = found.oidc.page(&found.provider, &state, &asked).await.map_err(|error| {
            tracing::warn!(provider = name, error, "a sign-in could not be started");
            Fault::new(502, "the provider cannot be reached; try again later")
        })?;
        Ok(json!({"url": page, "secret": secret}))
    }

    /// The nonce and the PKCE verifier of a sign-in. Only this app can derive them.
    fn kept_back(&self, said: &str) -> (String, String) {
        (self.signer.signature("sso nonce", said), self.signer.signature("sso verifier", said))
    }

    /// Handles the redirect from the provider and returns the next address.
    async fn came_back(&self, sign_ins: &SignIns, name: &str, answer: &FromProvider) -> Fallible<String> {
        let found = self.provider(sign_ins, name).await?;
        let stale = || Fault::new(400, "this sign-in was not started here; go back to the app and start again");
        let said = self.signer.signed("sso", &answer.state).ok_or_else(stale)?;
        let began = Began::read(said).filter(|began| began.provider == name).ok_or_else(stale)?;
        let told = match self.identified(sign_ins, &found, said, &began, answer).await {
            Ok(who) => {
                let (until, secret) = (self.engine.now() + TRADED_MS, began.secret.to_owned());
                let vouched = self.vouched(&Vouched { who, via: found.via, until, secret })?;
                format!("sso={vouched}")
            }
            Err(Refused::Cancelled) => "sso-error=cancelled".to_owned(),
            Err(Refused::Failed) => "sso-error=failed".to_owned(),
        };
        Ok(sign_ins.onward(began.to_app, &told))
    }

    async fn identified(
        &self,
        sign_ins: &SignIns,
        found: &Found<'_>,
        said: &str,
        began: &Began<'_>,
        answer: &FromProvider,
    ) -> Result<Identity, Refused> {
        if answer.error.is_some() {
            return Err(Refused::Cancelled);
        }
        let other = answer.iss.as_ref().is_some_and(|iss| *iss != found.provider.issuer);
        let now = self.engine.now();
        let Some(code) = answer.code.as_ref().filter(|_| !other && began.until > now) else {
            return Err(Refused::Failed);
        };
        if !sign_ins.is_first(began.id, began.until, now) {
            return Err(Refused::Failed);
        }
        let (nonce, verifier) = self.kept_back(said);
        let asked = Asked { back: &sign_ins.back(began.provider), nonce: &nonce, verifier: &verifier };
        found.oidc.identity(&found.provider, code, &asked).await.map_err(|error| {
            tracing::warn!(provider = began.provider, error, "a sign-in failed");
            Refused::Failed
        })
    }

    /// The account of an identity: the linked one, the one with its email, or a new one.
    pub(super) async fn account_of(&self, who: &Identity) -> Fallible<(String, Account)> {
        let fresh = &new_id(self.engine.now());
        let work = |mut tx: Tx| async move {
            let place = Key::new(IDENTITIES, &format!("{} {}", who.issuer, who.subject));
            let known = tx.get(&place).await?.body.unwrap_or_default();
            if let Some(id) = known["account"].as_str() {
                let account = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
                let found = if account.blocked { Err(blocked()) } else { Ok((tx, (id.to_owned(), account))) };
                return found;
            }
            let email = who.email.as_deref().filter(|_| who.verified).and_then(|email| sound_email(email).ok());
            let email = email.ok_or_else(|| Fault::new(403, "the provider has not verified this email"))?;
            let (id, account) = self.by_email(&mut tx, email, fresh).await?;
            put(&mut tx, &id, &account).await?;
            tx.put(place, &id, Some(json!({"account": id})), None).await?;
            Ok((tx, (id, account)))
        };
        self.engine.committed(work).await
    }

    /// The account with the verified `email`, or a new one with the id `fresh`.
    async fn by_email(&self, tx: &mut Tx, email: String, fresh: &str) -> Fallible<(String, Account)> {
        let place = Key::new(EMAILS, &email);
        let known = tx.get(&place).await?.body.unwrap_or_default();
        let Some(id) = known["account"].as_str() else {
            if !self.engine.spec.signup {
                return Err(Fault::new(403, "there is no account with this email address; ask an admin for one"));
            }
            tx.put(place, fresh, Some(json!({"account": fresh})), None).await?;
            let account = Account::new(email, String::new(), &self.engine.spec.roles[0]);
            return Ok((fresh.to_owned(), Account { confirmed: true, ..account }));
        };
        let was = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
        if was.blocked {
            return Err(blocked());
        }
        if was.role == ADMIN {
            return Err(Fault::new(403, "admin accounts have to sign in with a password"));
        }
        if was.confirmed {
            return Ok((id.to_owned(), was));
        }
        // If the address was not confirmed, someone else may have signed up with it: the password,
        // sessions and API keys are revoked.
        let account = Account {
            password: String::new(),
            epoch: was.epoch + 1,
            standing: was.standing + 1,
            confirmed: true,
            signed_out: Vec::new(),
            ..was
        };
        Ok((id.to_owned(), account))
    }

    /// The token that the browser passes to the app. It is useless without the secret, and
    /// encrypted because it contains the identity.
    fn vouched(&self, vouched: &Vouched) -> Fallible<String> {
        let text = serde_json::to_string(vouched).map_err(|error| Fault::new(500, error.to_string()))?;
        self.signer.sealed("vouched", &text).ok_or_else(|| Fault::new(500, "encryption failed"))
    }

    /// The content of the token from `vouched`, if `secret` belongs to the sign-in.
    fn unsealed(&self, sealed: &str, secret: &str) -> Fallible<Vouched> {
        let vouched = self.signer.unsealed("vouched", sealed);
        let vouched = vouched.and_then(|text| serde_json::from_str::<Vouched>(&text).ok());
        let now = self.engine.now();
        vouched.filter(|one| one.until > now && super::digest(secret) == one.secret).ok_or_else(stale)
    }
}

/// For an expired sign-in, or one started by another client.
pub(super) fn stale() -> Fault {
    Fault::new(400, "this sign-in has expired; start again")
}

fn blocked() -> Fault {
    Fault::new(403, "this account is blocked")
}

pub(super) fn routes(routes: Routes) -> Routes {
    routes.add("GET", "/sso", offered).add("POST", "/sso", trade).add("POST", "/sso/{provider}", begin).add(
        "GET",
        "/sso/{provider}/callback",
        came_back,
    )
}

async fn offered(State(api): Shared) -> Json<Value> {
    let offered = api.sign_ins.iter().flat_map(|sign_ins| &sign_ins.offered);
    let items: Vec<Value> = offered.map(|(sso, _)| json!({"name": sso.name, "label": sso.label})).collect();
    Json(json!({"items": items}))
}

async fn begin(State(api): Shared, Path(name): Path<String>, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct From {
        /// Whether the request comes from the desktop or mobile app.
        #[serde(default)]
        app: bool,
    }
    let sign_ins = api.sign_ins.as_ref().ok_or_else(|| missing("provider"))?;
    api.auth.provider(sign_ins, &name).await?;
    let From { app } = body(&bytes)?;
    Ok(Json(api.auth.begin(sign_ins, &name, app).await?).into_response())
}

/// The query parameters of the redirect.
#[derive(Deserialize)]
struct FromProvider {
    #[serde(default)]
    state: String,
    code: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

async fn came_back(State(api): Shared, Path(name): Path<String>, Query(answer): Query<FromProvider>) -> Answered {
    let sign_ins: &Arc<SignIns> = api.sign_ins.as_ref().ok_or_else(|| missing("provider"))?;
    let onward = api.auth.came_back(sign_ins, &name, &answer).await?;
    Ok((StatusCode::SEE_OTHER, [(header::LOCATION, onward), (header::CACHE_CONTROL, "no-store".to_owned())])
        .into_response())
}

async fn trade(State(api): Shared, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Back {
        token: String,
        secret: String,
    }
    let Back { token, secret } = body(&bytes)?;
    let Vouched { who, via, .. } = api.auth.unsealed(&token, &secret)?;
    let signed_in = match via {
        Some(via) => api.let_in(&via, &who).await?,
        None => {
            let (id, account) = api.auth.account_of(&who).await?;
            api.auth.signed_in(&id, &account)
        }
    };
    Ok(Json(signed_in).into_response())
}
