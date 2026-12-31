//! Mail with links: to reset a password, confirm an address or join an organization.
//!
//! It is sent by a flow of the engine, so it is retried like any call. The run and the store
//! contain the purpose of the link but never the link itself, which is signed with the key of the
//! app when the mail is sent.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::auth::{ACCOUNTS, Account, Auth, DAY_MS, EMAILS, put, sound_email};
use super::http::{Answered, Shared, body};
use super::orgs::invited;
use super::routes::Routes;
use super::signer::Signer;
use crate::app::{App, Words};
use crate::cx::{Cx, Reply};
use crate::engine::{Fallible, Fault};
use crate::letter::Letter;
use crate::spec::{CALL_TIMEOUT_MS, Flow, Kind, Step, Trigger};
use crate::store::Key;
use crate::tx::{Author, Tx};

/// The flow that sends letters, and its only step. Names of app flows cannot start with `_`.
const FLOW: &str = "_mail";
const STEP: &str = "send";
/// The event that starts it.
const DUE: &str = "_mail.due";
/// Recently sent letters per address and kind.
pub(crate) const SENT: &str = "_sent";
pub(super) const HOUR_MS: i64 = 3_600_000;
/// Validity of a password reset link.
const RESET_MS: i64 = HOUR_MS;
/// Validity of a confirmation link.
const CONFIRM_MS: i64 = DAY_MS;
/// The maximum number of letters of a kind per address and hour. Every link is valid for
/// at least an hour.
const MOST_AN_HOUR: u64 = 3;

/// A letter to be sent.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(super) enum Due {
    /// To the account with this email, if there is one.
    Reset {
        email: String,
        /// Expiry of the link. Set here, so that a retry sends the same link.
        until: i64,
    },
    Confirm {
        account: String,
        until: i64,
    },
    /// By its id.
    Invite {
        invite: String,
    },
}

impl Due {
    pub fn confirm(account: &str, now: i64) -> Self {
        Self::Confirm { account: account.to_owned(), until: now + CONFIRM_MS }
    }
}

/// What is needed to create letters.
pub(super) struct Letters {
    pub signer: Signer,
    /// The address of the web app, used in links.
    pub url: String,
    pub words: Words,
}

/// Adds the letter flow to `app`.
pub(super) fn with(app: App, letters: Letters) -> App {
    let step = Step {
        name: STEP.to_owned(),
        kind: Kind::Call,
        after: Vec::new(),
        any: false,
        then: Vec::new(),
        undo: false,
        retry: 5,
        timeout_ms: Some(CALL_TIMEOUT_MS),
        shows: Vec::new(),
    };
    let flow = Flow {
        on: Trigger::Event(DUE.to_owned()),
        of_org: false,
        roles: Vec::new(),
        about: None,
        input: indexmap::IndexMap::new(),
        steps: vec![step],
    };
    let letters = Arc::new(letters);
    app.built_in(FLOW, flow, STEP, move |cx| {
        let letters = Arc::clone(&letters);
        async move { letters.send(&cx).await }
    })
}

/// Sends a letter after `tx` is committed.
pub(super) fn tell_due(tx: &mut Tx, due: Due, by: &str) {
    let data = serde_json::to_value(due).unwrap_or_default();
    let author = Author { by: by.to_owned(), ..Author::default() };
    tx.tell(DUE.to_owned(), &Key::new(FLOW, ""), data, &author);
}

/// Increments the counter `what`, or fails if there were already `most` within `window`.
pub(super) async fn count(tx: &mut Tx, what: &str, most: u64, window: i64) -> Fallible<()> {
    let key = Key::new(SENT, what);
    let kept = tx.get(&key).await?.body.unwrap_or_default();
    let since = kept["since"].as_i64().filter(|since| since + window > tx.now);
    let count = since.map_or(0, |_| kept["count"].as_u64().unwrap_or(0));
    if count >= most {
        return Err(Fault::new(429, "too much mail was sent; try again later"));
    }
    let kept = json!({"since": since.unwrap_or(tx.now), "count": count + 1});
    Ok(tx.put(key, "", Some(kept), None).await?)
}

/// Increments the counter of letters of `kind` to `email`.
pub(super) async fn count_to(tx: &mut Tx, kind: &str, email: &str) -> Fallible<()> {
    count(tx, &format!("{kind} {email}"), MOST_AN_HOUR, HOUR_MS).await
}

impl Letters {
    async fn send(&self, cx: &Cx) -> crate::Result {
        let due: Due = cx.input()?;
        let found = self.addressed(&mut *cx.tx.lock().await, due).await;
        let found = found.map_err(|fault| crate::broken(fault.message))?;
        if let Some((to, letter, link)) = found {
            let mail = (self.words)(&to, &letter, &format!("{}/#{link}", self.url));
            cx.send(crate::Mail { to, ..mail }).await?;
        }
        Ok(Reply::done())
    }

    /// The recipient and the link of a letter, or none if it is no longer needed.
    async fn addressed(&self, tx: &mut Tx, due: Due) -> Fallible<Option<(String, Letter, String)>> {
        match due {
            Due::Reset { email, until } => {
                let kept = tx.get(&Key::new(EMAILS, &email)).await?.body.unwrap_or_default();
                let id = kept["account"].as_str().unwrap_or_default();
                let account = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?).ok();
                Ok(account
                    .filter(|account| !account.blocked)
                    .map(|account| (email, Letter::Reset, format!("reset={}", self.signer.reset(id, &account, until)))))
            }
            Due::Confirm { account: id, until } => {
                let account = Account::read(&tx.get(&Key::new(ACCOUNTS, &id)).await?).ok();
                Ok(account.filter(|account| !account.blocked && !account.confirmed).map(|account| {
                    let link = format!("confirm={}", self.signer.confirm(&id, &account.email, until));
                    (account.email, Letter::Confirm, link)
                }))
            }
            Due::Invite { invite } => invited(tx, &self.signer, &invite).await,
        }
    }
}

/// The content of a link: account and expiry.
struct Said<'a> {
    account: &'a str,
    until: i64,
}

impl<'a> Said<'a> {
    fn read(said: &'a str) -> Option<Self> {
        let (account, until) = said.split_once('.')?;
        Some(Self { account, until: until.parse().ok()? })
    }
}

impl Signer {
    /// The signature includes the epoch, which a new password increments, so the link works once.
    fn reset(&self, id: &str, account: &Account, until: i64) -> String {
        let said = format!("{id}.{until}");
        format!("{said}.{}", self.signature("reset", &format!("{said} {}", account.epoch)))
    }

    fn confirm(&self, id: &str, email: &str, until: i64) -> String {
        let said = format!("{id}.{until}");
        format!("{said}.{}", self.signature("confirm", &format!("{said} {email}")))
    }
}

fn gone() -> Fault {
    Fault::new(400, "this link is no longer valid; request a new one")
}

impl Auth {
    pub(super) fn sends_links(&self) -> Fallible<()> {
        if self.links { Ok(()) } else { Err(Fault::new(503, "this server cannot send mail")) }
    }

    /// Sends a link to `email`. The account is looked up later in the flow, so neither the response
    /// nor its duration reveals whether it exists.
    async fn forgot(&self, email: &str) -> Fallible<()> {
        self.sends_links()?;
        let email = &sound_email(email)?;
        let work = |mut tx: Tx| async move {
            count_to(&mut tx, "reset", email).await?;
            let due = Due::Reset { email: email.clone(), until: tx.now + RESET_MS };
            tell_due(&mut tx, due, "");
            Ok((tx, ()))
        };
        self.engine.committed(work).await
    }

    /// Sets a new password with a mailed link and ends all sessions.
    async fn reset(&self, token: &str, password: String) -> Fallible<serde_json::Value> {
        let (said, signature) = token.rsplit_once('.').ok_or_else(gone)?;
        let Said { account: id, until } = Said::read(said).ok_or_else(gone)?;
        let holds = |account: &Account, now: i64| {
            let signed = self.signer.is_signature("reset", &format!("{said} {}", account.epoch), signature);
            signed && until > now && !account.blocked
        };
        let mut tx = self.engine.tx();
        let account = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?).map_err(|_| gone())?;
        if !holds(&account, tx.now) {
            return Err(gone());
        }
        // Hashed only now, because it is slow.
        let (password, holds) = (&self.hashed(password).await?, &holds);
        let work = |mut tx: Tx| async move {
            let was = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
            if !holds(&was, tx.now) {
                return Err(gone());
            }
            let account = Account {
                password: password.clone(),
                epoch: was.epoch + 1,
                // If someone signed up with an address that was not theirs, their API keys are
                // revoked too.
                standing: was.standing + i64::from(!was.confirmed),
                confirmed: true,
                signed_out: Vec::new(),
                ..was
            };
            put(&mut tx, id, &account).await?;
            Ok((tx, account))
        };
        let account = self.engine.committed(work).await?;
        self.clear_tries(&account.email).await?;
        Ok(self.signed_in(id, &account))
    }

    async fn send_confirm(&self, headers: &HeaderMap) -> Fallible<()> {
        self.sends_links()?;
        let id = &self.caller(headers).await?.account;
        let work = |mut tx: Tx| async move {
            let account = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
            if account.confirmed {
                return Err(Fault::new(409, "this address is already confirmed"));
            }
            count_to(&mut tx, "confirm", &account.email).await?;
            let due = Due::confirm(id, tx.now);
            tell_due(&mut tx, due, id);
            Ok((tx, ()))
        };
        self.engine.committed(work).await
    }

    /// Confirms the address of the caller. They must be signed in, because the recipient of the
    /// mail may not be the person who signed up.
    async fn confirm(&self, headers: &HeaderMap, token: &str) -> Fallible<serde_json::Value> {
        let id = &self.caller(headers).await?.account;
        let (said, signature) = token.rsplit_once('.').ok_or_else(gone)?;
        let Said { account: of, until } = Said::read(said).ok_or_else(gone)?;
        if of != id {
            return Err(Fault::new(403, "this link is for another account; sign in with that one"));
        }
        let work = |mut tx: Tx| async move {
            let was = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
            let signed = self.signer.is_signature("confirm", &format!("{said} {}", was.email), signature);
            if !signed || until <= tx.now || was.confirmed {
                return Err(gone());
            }
            let account = Account { confirmed: true, ..was };
            put(&mut tx, id, &account).await?;
            Ok((tx, account.seen(id)))
        };
        self.engine.committed(work).await
    }
}

pub(super) fn routes(routes: Routes) -> Routes {
    routes
        .add("POST", "/password/forgot", forgot)
        .add("POST", "/password/reset", reset)
        .add("POST", "/me/confirm", confirm)
        .add("POST", "/me/confirm/send", send_confirm)
}

async fn forgot(State(api): Shared, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Whose {
        email: String,
    }
    api.auth.forgot(&body::<Whose>(&bytes)?.email).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn reset(State(api): Shared, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct New {
        token: String,
        password: String,
    }
    let New { token, password } = body(&bytes)?;
    Ok(Json(api.auth.reset(&token, password).await?).into_response())
}

async fn send_confirm(State(api): Shared, headers: HeaderMap) -> Answered {
    api.auth.send_confirm(&headers).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn confirm(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Link {
        token: String,
    }
    // The caller is checked first, so that errors about the body are not shown to others.
    api.auth.caller(&headers).await?;
    Ok(Json(api.auth.confirm(&headers, &body::<Link>(&bytes)?.token).await?).into_response())
}
