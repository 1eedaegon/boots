//! The whole app in memory, for its tests.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::auth::{Account, Auth, IN_ORG};
use super::http;
use super::letters::{self, Letters};
use super::oidc::Identity;
use super::postgres::Postgres;
use super::signer::Signer;
use super::sso::SignIns;
use crate::app::{App, Signal, WebhookEvent};
use crate::engine::Engine;
use crate::mail::{Mail, Mailer};
use crate::spec::{ADMIN, duration_ms};
use crate::store::{Memory, Store};
use crate::usage::Usage;

/// What links in mail begin with.
const TEST_URL: &str = "https://app.test";

/// Runs an app as it is served, without a network or a database. Each call ends
/// once nothing more is being done, so a test never waits or sleeps.
pub struct Tester {
    pub(super) engine: Arc<Engine>,
    pub(super) auth: Arc<Auth>,
    pub(super) router: Router,
    mails: Outbox,
}

/// Keeps mail instead of sending it.
#[derive(Clone, Default)]
struct Outbox(Arc<Mutex<Vec<Mail>>>);

impl Mailer for Outbox {
    fn send(&self, mail: Mail) -> BoxFuture<'_, crate::Result<()>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(mail);
        Box::pin(async { Ok(()) })
    }
}

/// Someone signed in.
pub struct Client {
    pub id: String,
    pub(super) token: String,
    /// The organization it asks for; empty if none.
    org: String,
    engine: Arc<Engine>,
    router: Router,
}

/// What a request was answered: for a flow, how its run stands by now.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl Tester {
    /// Panics with every problem of the app, if it has any.
    pub fn new(app: App) -> Self {
        Self::with(app, Arc::new(Memory::default()))
    }

    /// The same over the PostgreSQL database at `url`, in a schema of its own
    /// that is left there to look at.
    pub async fn over(app: App, url: &str) -> Self {
        let store = Postgres::connect_apart(url).await;
        Self::with(app, Arc::new(store.unwrap_or_else(|error| panic!("{url}: {error}"))))
    }

    pub(super) fn with(app: App, store: Arc<dyn Store>) -> Self {
        let mails = Outbox::default();
        let app = app.mailer(mails.clone());
        let signer = Signer::new(b"only for tests");
        let letters = Letters { signer: signer.clone(), url: TEST_URL.to_owned(), words: app.words() };
        let app = letters::with(app, letters);
        let sign_ins = SignIns::new(&app, TEST_URL, |_| Ok(Some(("test".to_owned(), "a secret".to_owned()))));
        let sign_ins = sign_ins.unwrap_or_else(|problem| panic!("{problem}")).map(Arc::new);
        let hooks = app.hooks.clone();
        let engine = Engine::new(app, store).unwrap_or_else(|problems| panic!("{}", super::told(problems)));
        engine.hurried.store(true, Ordering::SeqCst);
        let auth = Arc::new(Auth::new(Arc::clone(&engine), signer, true));
        let router = http::router(Arc::clone(&engine), Arc::clone(&auth), sign_ins, hooks, Router::new());
        Self { engine, auth, router, mails }
    }

    /// Someone new, with the first role of the app.
    pub async fn customer(&self) -> Client {
        self.someone(&self.engine.spec.roles[0].clone()).await
    }

    pub async fn admin(&self) -> Client {
        self.someone(ADMIN).await
    }

    /// Someone new with this role.
    pub async fn someone(&self, role: &str) -> Client {
        let email = format!("{}@test.example", crate::engine::new_id(self.engine.now()));
        let account = Account { confirmed: true, ..Account::new(email, String::new(), role) };
        let opened = self.auth.open_as(&account, false).await;
        let id = opened.unwrap_or_else(|fault| panic!("{}", fault.message));
        self.signed_in(&id, &account)
    }

    /// Whoever signs in with a provider that says that `email` is theirs. Panics if they may not.
    pub async fn sso(&self, email: &str) -> Client {
        let (issuer, subject) = ("https://sso.test".to_owned(), email.to_owned());
        let who = Identity { issuer, subject, email: Some(email.to_owned()), verified: true };
        let found = self.auth.account_of(&who).await;
        let (id, account) = found.unwrap_or_else(|fault| panic!("{email}: {}", fault.message));
        self.engine.quiet().await;
        self.signed_in(&id, &account)
    }

    pub(super) fn signed_in(&self, id: &str, account: &Account) -> Client {
        let signed_in = self.auth.signed_in(id, account);
        Client {
            id: id.to_owned(),
            token: signed_in["token"].as_str().unwrap_or_default().to_owned(),
            org: String::new(),
            engine: Arc::clone(&self.engine),
            router: self.router.clone(),
        }
    }

    /// Someone new who made an organization, and asks for it.
    pub async fn org(&self) -> Client {
        let maker = self.customer().await;
        let made = maker.post("/orgs", json!({"name": "test"})).await;
        maker.within(made.body["id"].as_str().unwrap_or_else(|| panic!("{made:?}")))
    }

    /// Someone new who joined the organization of `manager` with this grade.
    pub async fn member(&self, manager: &Client, grade: &str) -> Client {
        let invited = manager.post(&format!("/orgs/{}/invites", manager.org), json!({"grade": grade})).await;
        let someone = self.customer().await.within(&manager.org);
        let joined = someone.post("/join", json!({"code": invited.body["code"]})).await;
        assert_eq!(joined.status, 201, "{invited:?} {joined:?}");
        someone
    }

    /// Records what was used, as `Server::record` does, and says whether its key is new.
    pub async fn record(&self, usage: Usage) -> bool {
        let done = self.engine.recorder.record(usage, self.engine.now()).await;
        done.unwrap_or_else(|fault| panic!("{}", fault.message))
    }

    /// What `owner` used of `metric` since the hour of `since`.
    pub async fn used(&self, owner: &str, metric: &str, since: i64) -> i64 {
        self.engine.store.used(owner, metric, since).await.unwrap_or_else(|error| panic!("{error}"))
    }

    /// Tells what a step waits for: `Signal::new("payment.confirmed", reference).to("ok")`.
    pub async fn signal(&self, signal: Signal) {
        let told = http::tell(&self.engine, signal).await;
        told.unwrap_or_else(|fault| panic!("{}", fault.message));
        self.engine.quiet().await;
    }

    /// Delivers an event as the webhook `hook` would: `WebhookEvent::new("subscription.changed", id)`.
    pub async fn webhook(&self, hook: &str, event: WebhookEvent) {
        let received = http::receive(&self.engine, hook, &event).await;
        received.unwrap_or_else(|fault| panic!("{}", fault.message));
        self.engine.quiet().await;
    }

    /// Sends `body` to `POST /api/hooks/<hook>` and returns the status.
    #[cfg(test)]
    pub(super) async fn post_hook(&self, hook: &str, header: (&str, &str), body: &str) -> u16 {
        let request = Request::post(format!("/api/hooks/{hook}")).header(header.0, header.1);
        let request = request.body(Body::from(body.to_owned())).unwrap();
        let Ok(response) = self.router.clone().oneshot(request).await;
        self.engine.quiet().await;
        response.status().as_u16()
    }

    /// The mail the app sent so far to `address`, oldest first. None of it is
    /// really sent, whatever `App::mailer` says.
    pub fn mails(&self, address: &str) -> Vec<Mail> {
        let mails = self.mails.0.lock().unwrap_or_else(PoisonError::into_inner);
        mails.iter().filter(|mail| mail.to == address).cloned().collect()
    }

    /// The token of the newest link of this kind (`reset`, `confirm`, `invite`) that was mailed to `address`.
    pub fn link(&self, address: &str, kind: &str) -> Option<String> {
        let begins = format!("{TEST_URL}/#{kind}=");
        let of =
            |mail: &Mail| mail.text.split_whitespace().find_map(|word| Some(word.strip_prefix(&begins)?.to_owned()));
        self.mails(address).iter().rev().find_map(of)
    }

    /// Lets time go by, such as `"3d"`: what ran out by then does.
    pub async fn later(&self, time: &str) {
        let ms = duration_ms(time).unwrap_or_else(|| panic!("`{time}` is not a time such as 3d"));
        self.engine.ahead.fetch_add(ms, Ordering::SeqCst);
        // What comes up may leave more that is due.
        for _ in 0..3 {
            let swept = self.engine.sweep().await;
            swept.unwrap_or_else(|fault| panic!("{}", fault.message));
            self.engine.quiet().await;
        }
    }
}

impl Client {
    /// The same person with the token of `signed_in`, the answer to `/login`,
    /// `/signup` or `/password`.
    pub fn with(&self, signed_in: &Answer) -> Self {
        let said = |field: &serde_json::Value| field.as_str().unwrap_or_default().to_owned();
        Self {
            id: said(&signed_in.body["account"]["id"]),
            token: said(&signed_in.body["token"]),
            org: self.org.clone(),
            engine: Arc::clone(&self.engine),
            router: self.router.clone(),
        }
    }

    /// Requests with an API key: the `key` that `/api-keys` answered.
    pub fn with_key(&self, key: &str) -> Self {
        Self { token: key.to_owned(), ..self.within("") }
    }

    /// The same person, asking for the organization `org` or, if empty, for none.
    pub fn within(&self, org: &str) -> Self {
        Self {
            id: self.id.clone(),
            token: self.token.clone(),
            org: org.to_owned(),
            engine: Arc::clone(&self.engine),
            router: self.router.clone(),
        }
    }

    /// The same without a token that holds.
    #[cfg(test)]
    pub(super) fn signed_out(&self) -> Self {
        Self { token: String::new(), ..self.within(&self.org) }
    }

    /// The id of the organization it asks for.
    pub fn org(&self) -> &str {
        &self.org
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.send("GET", path, Value::Null, None).await
    }

    pub async fn post(&self, path: &str, body: impl Serialize) -> Answer {
        self.send("POST", path, body, None).await
    }

    pub async fn patch(&self, path: &str, body: impl Serialize) -> Answer {
        self.send("PATCH", path, body, None).await
    }

    pub async fn delete(&self, path: &str) -> Answer {
        self.send("DELETE", path, Value::Null, None).await
    }

    /// Sends `body` to `path` (as in app.yaml, without `/api`), with an idempotency
    /// key if given.
    pub async fn send(&self, method: &str, path: &str, body: impl Serialize, key: Option<&str>) -> Answer {
        let sent = self.ask(method, path, serde_json::to_value(body).unwrap_or_default(), key).await;
        self.engine.quiet().await;
        // A run that goes on has gone on by now.
        match sent.body["id"].as_str().filter(|_| sent.status == 202) {
            Some(id) => Answer { status: 202, ..self.ask("GET", &format!("/runs/{id}"), Value::Null, None).await },
            None => sent,
        }
    }

    async fn ask(&self, method: &str, path: &str, body: Value, key: Option<&str>) -> Answer {
        let response = self.asked(method, path, &body, key).await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap_or_default();
        Answer { status, body: serde_json::from_slice(&bytes).unwrap_or_default() }
    }

    /// The response to a request, whose body may still go on.
    pub(super) async fn asked(&self, method: &str, path: &str, body: &Value, key: Option<&str>) -> Response {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api{path}"))
            .header("authorization", format!("Bearer {}", self.token));
        if !self.org.is_empty() {
            request = request.header(IN_ORG, &self.org);
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        let body = if body.is_null() { Body::empty() } else { Body::from(body.to_string()) };
        let request = request.body(body).unwrap_or_else(|error| panic!("{method} {path}: {error}"));
        let Ok(response) = self.router.clone().oneshot(request).await;
        response
    }
}

impl Answer {
    /// The body as `T`; panics with what it was if it does not read.
    pub fn read<T: DeserializeOwned>(&self) -> T {
        serde_json::from_value(self.body.clone())
            .unwrap_or_else(|error| panic!("{} {}: {error}", self.status, self.body))
    }

    /// How the run stands: `done`, `waiting`, `running`, `failed`.
    pub fn state(&self) -> &str {
        self.body["state"].as_str().unwrap_or("not a run")
    }

    /// What the run is about: the id of the record it made.
    pub fn about(&self) -> &str {
        self.body["about"].as_str().unwrap_or_default()
    }

    /// Why it was turned down or failed.
    pub fn error(&self) -> &str {
        self.body["error"].as_str().unwrap_or_default()
    }
}
