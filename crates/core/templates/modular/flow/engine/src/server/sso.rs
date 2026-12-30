//! Signing in with a provider such as Google.
//!
//! 1. A client asks to sign in and gets the address of a page and a secret.
//! 2. The provider signs the person in there and sends their browser back here.
//! 3. The browser is sent on to the app with a token that holds for a moment.
//! 4. The client that asked trades it for a session, with the secret from the start.
//!
//! So a link that someone else began or ended signs nobody in, and it works the same for
//! a desktop or mobile app, whose browser is not its own. Nothing is stored on the way.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::{ACCOUNTS, Account, Auth, EMAILS, put, sound_email};
use super::http::{Answered, Shared, body, missing};
use super::oidc::{Asked, Identity, Oidc, Provider, sound_url};
use super::routes::Routes;
use crate::app::App;
use crate::engine::{Fallible, Fault, new_id};
use crate::spec::ADMIN;
use crate::sso::Sso;
use crate::store::Key;
use crate::tx::Tx;

/// Which account an identity at a provider belongs to.
const IDENTITIES: &str = "_identity";
/// How long someone may take at the provider.
const ASKED_MS: i64 = 10 * 60_000;
/// How long the app has to trade the token that the browser came back with.
const TRADED_MS: i64 = 2 * 60_000;

/// How many sign-ins are remembered that were answered.
const MOST_USED: usize = 10_000;

/// Why nobody was signed in, as the app is told.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Refused {
    /// They did not go through with it, or the provider did not let them.
    Cancelled,
    /// The provider does not say that the email is theirs.
    Unverified,
    /// They have no account, and only an admin opens one.
    Closed,
    Blocked,
    /// It is an admin's account, which no provider opens by its email alone.
    Admin,
    Failed,
}

impl Refused {
    fn code(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Unverified => "unverified",
            Self::Closed => "closed",
            Self::Blocked => "blocked",
            Self::Admin => "admin",
            Self::Failed => "failed",
        }
    }
}

/// The providers an app offers.
pub(super) struct SignIns {
    oidc: Oidc,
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
            if sso.name.is_empty() || !sso.name.chars().all(sound) {
                return Err(format!("`{}` is not a name for a provider: use a-z, 0-9 and `-`", sso.name));
            }
            sound_url(&sso.issuer)?;
            if let Some((id, secret)) = client(sso)? {
                offered.push((sso.clone(), Provider { issuer: sso.issuer.clone(), id, secret }));
            }
        }
        if offered.is_empty() {
            return Ok(None);
        }
        let (url, link) = (url.to_owned(), app.link.clone());
        Ok(Some(Self { oidc: Oidc::new()?, offered, url, link, used: Mutex::default() }))
    }

    fn provider(&self, name: &str) -> Fallible<&Provider> {
        let found = self.offered.iter().find(|(sso, _)| sso.name == name);
        found.map(|(_, provider)| provider).ok_or_else(|| missing("provider"))
    }

    /// Where the provider sends people back to. Each has its own, so that what one
    /// says is not taken for what another did.
    fn back(&self, name: &str) -> String {
        format!("{}/api/sso/{name}/callback", self.url)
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

impl Auth {
    /// The page to sign in at, and the secret to trade the answer with.
    async fn begin(&self, sign_ins: &SignIns, name: &str, to_app: bool) -> Fallible<Value> {
        let provider = sign_ins.provider(name)?;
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
        let page = sign_ins.oidc.page(provider, &state, &asked).await.map_err(|error| {
            eprintln!("sign-in with {name}: {error}");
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
        let provider = sign_ins.provider(name)?;
        let stale = || Fault::new(400, "this sign-in was not begun here; go back to the app and begin again");
        let said = self.signer.signed("sso", &answer.state).ok_or_else(stale)?;
        let began = Began::read(said).filter(|began| began.provider == name).ok_or_else(stale)?;
        let signed_in = self.identified(sign_ins, provider, said, &began, answer).await;
        let told = match signed_in {
            Ok((id, account)) => format!("sso={}", self.handed(&id, &account, began.secret)),
            Err(refused) => format!("sso-error={}", refused.code()),
        };
        Ok(sign_ins.onward(began.to_app, &told))
    }

    async fn identified(
        &self,
        sign_ins: &SignIns,
        provider: &Provider,
        said: &str,
        began: &Began<'_>,
        answer: &FromProvider,
    ) -> Result<(String, Account), Refused> {
        if answer.error.is_some() {
            return Err(Refused::Cancelled);
        }
        let other = answer.iss.as_ref().is_some_and(|iss| *iss != provider.issuer);
        let now = self.engine.now();
        let Some(code) = answer.code.as_ref().filter(|_| !other && began.until > now) else {
            return Err(Refused::Failed);
        };
        if !sign_ins.is_first(began.id, began.until, now) {
            return Err(Refused::Failed);
        }
        let (nonce, verifier) = self.kept_back(said);
        let asked = Asked { back: &sign_ins.back(began.provider), nonce: &nonce, verifier: &verifier };
        let identity = sign_ins.oidc.identity(provider, code, &asked).await.map_err(|error| {
            eprintln!("sign-in with {}: {error}", began.provider);
            Refused::Failed
        })?;
        self.account_of(&identity).await.unwrap_or_else(|fault| {
            eprintln!("sign-in with {}: {}", began.provider, fault.message);
            Err(Refused::Failed)
        })
    }

    /// The account of an identity: the one it had before, the one with its email, or a new one.
    pub(super) async fn account_of(&self, who: &Identity) -> Fallible<Result<(String, Account), Refused>> {
        let fresh = &new_id(self.engine.now());
        let work = |mut tx: Tx| async move {
            let place = Key::new(IDENTITIES, &format!("{} {}", who.issuer, who.subject));
            let known = tx.get(&place).await?.body.unwrap_or_default();
            if let Some(id) = known["account"].as_str() {
                let account = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
                let found = if account.blocked { Err(Refused::Blocked) } else { Ok((id.to_owned(), account)) };
                return Ok((tx, found));
            }
            let Some(email) = who.email.as_deref().and_then(|email| sound_email(email).ok()) else {
                return Ok((tx, Err(Refused::Unverified)));
            };
            let found = self.by_email(&mut tx, email, fresh).await?;
            if let Ok((id, account)) = &found {
                put(&mut tx, id, account).await?;
                tx.put(place, id, Some(json!({"account": id})), None).await?;
            }
            Ok((tx, found))
        };
        self.engine.committed(work).await
    }

    /// The account with `email`, which the provider says is theirs, or a new one called `fresh`.
    async fn by_email(&self, tx: &mut Tx, email: String, fresh: &str) -> Fallible<Result<(String, Account), Refused>> {
        let place = Key::new(EMAILS, &email);
        let known = tx.get(&place).await?.body.unwrap_or_default();
        let Some(id) = known["account"].as_str() else {
            if !self.engine.spec.signup {
                return Ok(Err(Refused::Closed));
            }
            tx.put(place, fresh, Some(json!({"account": fresh})), None).await?;
            let account = Account::new(email, String::new(), &self.engine.spec.roles[0]);
            return Ok(Ok((fresh.to_owned(), Account { confirmed: true, ..account })));
        };
        let was = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
        if was.blocked {
            return Ok(Err(Refused::Blocked));
        }
        if was.role == ADMIN {
            return Ok(Err(Refused::Admin));
        }
        if was.confirmed {
            return Ok(Ok((id.to_owned(), was)));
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
        Ok(Ok((id.to_owned(), account)))
    }

    /// What the browser takes to the app. It is worth nothing without the secret.
    fn handed(&self, id: &str, account: &Account, secret: &str) -> String {
        let said = format!("{id}.{}.{}.{secret}", account.epoch, self.engine.now() + TRADED_MS);
        format!("{said}.{}", self.signer.signature("sso session", &said))
    }

    /// The session for what `handed` made.
    async fn traded(&self, token: &str, secret: &str) -> Fallible<Value> {
        let stale = || Fault::new(400, "this sign-in does not hold any more; begin again");
        let said = self.signer.signed("sso session", token).ok_or_else(stale)?;
        let mut parts = said.split('.');
        let mut part = || parts.next().ok_or_else(stale);
        let (id, epoch, until, digest) = (part()?, part()?, part()?, part()?);
        let until = until.parse::<i64>().map_err(|_| stale())?;
        if until <= self.engine.now() || super::digest(secret) != digest {
            return Err(stale());
        }
        let account = Account::read(&self.engine.tx().get(&Key::new(ACCOUNTS, id)).await?).map_err(|_| stale())?;
        if account.blocked || account.epoch.to_string() != epoch {
            return Err(stale());
        }
        Ok(self.signed_in(id, &account))
    }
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
    sign_ins.provider(&name)?;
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
    Ok(Json(api.auth.traded(&token, &secret).await?).into_response())
}
