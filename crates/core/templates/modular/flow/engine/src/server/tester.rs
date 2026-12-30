//! The whole app in memory, for its tests.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tower::ServiceExt;

use super::auth::Auth;
use super::http;
use super::postgres::Postgres;
use crate::app::{App, Signal, WebhookEvent};
use crate::engine::Engine;
use crate::spec::{ADMIN, duration_ms};
use crate::store::{Memory, Store};

/// Runs an app as it is served, without a network or a database. Each call ends
/// once nothing more is being done, so a test never waits or sleeps.
pub struct Tester {
    engine: Arc<Engine>,
    auth: Arc<Auth>,
    router: Router,
}

/// Someone signed in.
pub struct Client {
    pub id: String,
    token: String,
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

    fn with(app: App, store: Arc<dyn Store>) -> Self {
        let hooks = app.hooks.clone();
        let engine = Engine::new(app, store).unwrap_or_else(|problems| panic!("{}", super::told(problems)));
        engine.hurried.store(true, Ordering::SeqCst);
        let auth = Arc::new(Auth::new(Arc::clone(&engine), b"only for tests".to_vec()));
        let router = http::router(Arc::clone(&engine), Arc::clone(&auth), hooks, Router::new());
        Self { engine, auth, router }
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
        let opened = self.auth.open_hashed(email, String::new(), role).await;
        let (id, account) = opened.unwrap_or_else(|fault| panic!("{}", fault.message));
        let signed_in = self.auth.signed_in(&id, &account);
        Client {
            id,
            token: signed_in["token"].as_str().unwrap_or_default().to_owned(),
            engine: Arc::clone(&self.engine),
            router: self.router.clone(),
        }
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
            engine: Arc::clone(&self.engine),
            router: self.router.clone(),
        }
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
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api{path}"))
            .header("authorization", format!("Bearer {}", self.token));
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        let body = if body.is_null() { Body::empty() } else { Body::from(body.to_string()) };
        let request = request.body(body).unwrap_or_else(|error| panic!("{method} {path}: {error}"));
        let Ok(response) = self.router.clone().oneshot(request).await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap_or_default();
        Answer { status, body: serde_json::from_slice(&bytes).unwrap_or_default() }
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
