//! Signing in with a provider such as Google.
//!
//! 1. A client asks to sign in and gets the address of a page and a secret.
//! 2. The provider signs the person in there and sends their browser back here.
//! 3. The browser is sent on to the app with a token that holds for a moment.
//! 4. The client that asked trades it for a session, with the secret from the start.
//!    Only then is an account made or changed.
//!
//! So a link that someone else began or ended does nothing, and it works the same for
//! a desktop or mobile app, whose browser is not its own. Nothing is stored on the way.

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

/// Which account an identity at a provider belongs to.
const IDENTITIES: &str = "_identity";
/// What the names of the providers of organizations begin with, before the id of the organization.
pub(super) const OF_ORG: &str = "org-";
/// How long someone may take at the provider.
const ASKED_MS: i64 = 10 * 60_000;
/// How long the app has to trade the token that the browser came back with.
const TRADED_MS: i64 = 2 * 60_000;

/// How many sign-ins are remembered that were answered.
const MOST_USED: usize = 10_000;

/// Why nobody was signed in, as the app is told.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Refused {
    /// They did not go through with it, or the provider did not let them.
    Cancelled,
    Failed,
}

/// Who signed in with a provider, on the way through the browser.
#[derive(Serialize, Deserialize)]
struct Vouched {
    who: Identity,
    /// The organization, if the provider is one's.
    via: Option<Via>,
    until: i64,
    /// The digest of the secret that the client has.
    secret: String,
}

/// The providers an app offers.
pub(super) struct SignIns {
    oidc: Oidc,
    /// For the providers of organizations.
    pub of_orgs: Oidc,
    offered: Vec<(Sso, Provider)>,
    /// The address of the web app, which `/api` is under as well.
    url: String,
    /// What opens the desktop and mobile apps: see `App::app_link`.
    link: Option<String>,
    /// The sign-ins whose answer was taken to the provider, and until when they hold.
    used: Mutex<HashMap<String, i64>>,
}

impl SignIns {
    /// Offers those that `client` has an id and a secret for, if there are any.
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
                    "`{}` is not a name for a provider: use a-z, 0-9 and `-`, and do not begin with `{OF_ORG}`",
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
        // On a machine to develop on, that of an organization may run there too.
        let here = sound_url(url).is_ok_and(|url| url.scheme() == "http");
        let of_orgs = if here || cfg!(test) { Oidc::new()? } else { Oidc::guarded()? };
        let (url, link) = (url.to_owned(), app.link.clone());
        Ok(Some(Self { oidc: Oidc::new()?, of_orgs, offered, url, link, used: Mutex::default() }))
    }

    /// Where the provider sends people back to. Each has its own, so that what one
    /// says is not taken for what another did.
    pub fn back(&self, name: &str) -> String {
        format!("{}/api/sso/{name}/callback", self.url)
    }

    /// The link to sign in to an organization by.
    pub fn link(&self, org: &str) -> String {
        format!("{}/#org={org}", self.url)
    }

    /// Whether the answer to the sign-in `id` is the first. Each goes to the provider with
    /// the secret of this app, so one sign-in is not to make it ask many times.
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

    /// Whether the app itself offers one, by which an address can be confirmed.
    pub fn offers(&self) -> bool {
        !self.offered.is_empty()
    }

    /// Where the app goes on: the web app, or the one that is installed.
    fn onward(&self, to_app: bool, said: &str) -> String {
        match self.link.as_ref().filter(|_| to_app) {
            // After `#`, so that it is not sent to the server of the address if no app opens.
            Some(link) if link.contains("://") => format!("{link}#{said}"),
            Some(scheme) => format!("{scheme}://sso?{said}"),
            None => format!("{}/#{said}", self.url),
        }
    }
}

/// What goes to the provider and comes back: whose page it was, where to go on, until
/// when, and the digest of the secret that the client has.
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

/// A provider to sign in with, and whose it is.
struct Found<'a> {
    provider: Provider,
    oidc: &'a Oidc,
    /// The organization, if it is not one of the app.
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

    /// The page to sign in at, and the secret to trade the answer with.
    async fn begin(&self, sign_ins: &SignIns, name: &str, to_app: bool) -> Fallible<Value> {
        let found = self.provider(sign_ins, name).await?;
        if to_app && sign_ins.link.is_none() {
            return Err(Fault::new(400, "this app has no `app_link`, so nothing leads back to it"));
        }
        let secret = super::random().map_err(|error| Fault::new(500, error))?;
        let now = self.engine.now();
        let to = if to_app { "app" } else { "web" };
        let said = format!("{name}.{to}.{}.{}.{}", now + ASKED_MS, new_id(now), super::digest(&secret));
        let state = format!("{said}.{}", self.signer.signature("sso", &said));
        let (nonce, verifier) = self.kept_back(&said);
        let asked = Asked { back: &sign_ins.back(name), nonce: &nonce, verifier: &verifier };
        let page = found.oidc.page(&found.provider, &state, &asked).await.map_err(|error| {
            tracing::warn!(provider = name, error, "a sign-in did not begin");
            Fault::new(502, "the provider cannot be reached; try again later")
        })?;
        Ok(json!({"url": page, "secret": secret}))
    }

    /// The nonce and the PKCE verifier of a sign-in. Only this app can tell them.
    fn kept_back(&self, said: &str) -> (String, String) {
        (self.signer.signature("sso nonce", said), self.signer.signature("sso verifier", said))
    }

    /// Where the browser goes on from the provider's answer.
    async fn came_back(&self, sign_ins: &SignIns, name: &str, answer: &FromProvider) -> Fallible<String> {
        let found = self.provider(sign_ins, name).await?;
        let stale = || Fault::new(400, "this sign-in was not begun here; go back to the app and begin again");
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

    /// The account of an identity: the one it had before, the one with its email, or a new one.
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
            let email = email.ok_or_else(|| Fault::new(403, "the provider does not say that this email is yours"))?;
            let (id, account) = self.by_email(&mut tx, email, fresh).await?;
            put(&mut tx, &id, &account).await?;
            tx.put(place, &id, Some(json!({"account": id})), None).await?;
            Ok((tx, (id, account)))
        };
        self.engine.committed(work).await
    }

    /// The account with `email`, which the provider says is theirs, or a new one called `fresh`.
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
            return Err(Fault::new(403, "this is the account of an admin; sign in with its password"));
        }
        if was.confirmed {
            return Ok((id.to_owned(), was));
        }
        // Whoever signed up with an address that they did not show to be theirs keeps
        // neither the password nor a session nor an API key.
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

    /// What the browser takes to the app. It is worth nothing without the secret, and is
    /// sealed because it says who someone is.
    fn vouched(&self, vouched: &Vouched) -> Fallible<String> {
        let text = serde_json::to_string(vouched).map_err(|error| Fault::new(500, error.to_string()))?;
        self.signer.sealed("vouched", &text).ok_or_else(|| Fault::new(500, "nothing could be sealed"))
    }

    /// What `vouched` sealed, if `secret` is that of the sign-in.
    fn unsealed(&self, sealed: &str, secret: &str) -> Fallible<Vouched> {
        let vouched = self.signer.unsealed("vouched", sealed);
        let vouched = vouched.and_then(|text| serde_json::from_str::<Vouched>(&text).ok());
        let now = self.engine.now();
        vouched.filter(|one| one.until > now && super::digest(secret) == one.secret).ok_or_else(stale)
    }
}

/// For a sign-in that ran out, or that this client did not begin.
pub(super) fn stale() -> Fault {
    Fault::new(400, "this sign-in does not hold any more; begin again")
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
        /// Whether it is the desktop or mobile app that asks.
        #[serde(default)]
        app: bool,
    }
    let sign_ins = api.sign_ins.as_ref().ok_or_else(|| missing("provider"))?;
    api.auth.provider(sign_ins, &name).await?;
    let From { app } = body(&bytes)?;
    Ok(Json(api.auth.begin(sign_ins, &name, app).await?).into_response())
}

/// What the provider adds to the address it sends people back to.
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
