//! The routes: those every app has, those of its records, and those its flows
//! are started by.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};

use super::auth::{ACCOUNTS, Account, Auth, Change, Credentials, IN_ORG};
use super::requests::{REQUEST_ID, Ready, has_ready, watched};
use super::routes::{Given, Routes};
use super::sso::SignIns;
use super::{keys, letters, orgs, records, runs, schema, sso};
use crate::access::Caller;
use crate::app::{Incoming, Reads, Signal, Signed, WebhookEvent};
use crate::engine::{Engine, Fallible, Fault, NO_ORG};
use crate::spec::{Kind, Spec, Step, Trigger};
use crate::store::{Key, Listed, Told};

/// The largest body of a request, and so of what a client can have kept at once.
const LARGEST_BODY: usize = 64 * 1024;
const LARGEST_HOOK: usize = 1024 * 1024;
const PAGE: i64 = 50;
const LARGEST_PAGE: i64 = 200;
/// Where the desktop and mobile apps come from.
const NATIVE_ORIGINS: [&str; 3] = ["tauri://localhost", "http://tauri.localhost", "https://tauri.localhost"];

pub(super) struct Api {
    pub engine: Arc<Engine>,
    pub auth: Arc<Auth>,
    /// The providers to sign in with, if any can be.
    pub sign_ins: Option<Arc<SignIns>>,
    hooks: HashMap<String, (Signed, Reads)>,
    /// How many runs each account watches.
    pub watching: Mutex<HashMap<String, usize>>,
    ready: Ready,
}

pub(super) type Shared = State<Arc<Api>>;
pub(super) type Answered = Result<Response, Fault>;

impl Api {
    /// Who asks. For what is of an organization, within the one that the path or
    /// `x-org` names; only an admin may name none.
    pub async fn caller_for(&self, of_org: bool, headers: &HeaderMap, given: &Given) -> Fallible<Caller> {
        if let Some(key) = self.auth.key_in(headers, of_org, given.org()).await? {
            return Ok(key);
        }
        if !of_org {
            return self.auth.caller(headers).await;
        }
        let caller = self.auth.caller_in(headers, given.org()).await?;
        if caller.member.is_none() && !caller.is_admin() {
            return Err(Fault::new(400, NO_ORG));
        }
        Ok(caller)
    }
}

pub(super) fn missing(what: &str) -> Fault {
    Fault::new(404, format!("there is no such {what}"))
}

impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if self.status == 500 {
            tracing::error!(error = self.message, "something went wrong");
            return (status, Json(json!({"error": "something went wrong"}))).into_response();
        }
        (status, Json(json!({"error": self.message}))).into_response()
    }
}

pub(super) fn router(
    engine: Arc<Engine>,
    auth: Arc<Auth>,
    sign_ins: Option<Arc<SignIns>>,
    hooks: HashMap<String, (Signed, Reads)>,
    own: Router,
) -> Router {
    let watching = Arc::clone(&engine);
    let ready = async |State(api): Shared| api.ready.answer(&api.engine).await;
    let router = if has_ready(&own) { Router::new() } else { Router::new().route("/ready", get(ready)) };
    let router = router
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .merge(routes(&engine.spec).router)
        .route("/api/{*rest}", axum::routing::any(|| async { Fault::new(404, "there is nothing here") }))
        .layer(DefaultBodyLimit::max(LARGEST_BODY))
        .with_state(Arc::new(Api {
            engine,
            auth,
            sign_ins,
            hooks,
            watching: Mutex::default(),
            ready: Ready::default(),
        }));
    let router = match super::var("WEB_DIR") {
        Some(web) => {
            let page = ServeFile::new(format!("{web}/index.html"));
            router.fallback_service(ServeDir::new(web).fallback(page))
        }
        None => router,
    };
    let router = router.merge(own).layer(axum::middleware::map_response(guarded)).layer(cors());
    router.layer(axum::middleware::from_fn_with_state(watching, watched))
}

/// Every route under `/api`.
pub(super) fn routes(spec: &Spec) -> Routes {
    let orgs = !spec.grades.is_empty();
    let mut routes = Routes::new()
        .add("GET", "/openapi.json", async |State(api): Shared| Json(schema::openapi(&api.engine.spec)))
        .add("POST", "/signup", sign_up)
        .add("POST", "/login", sign_in)
        .add("POST", "/logout", sign_out)
        .add("POST", "/password", new_password)
        .add("GET", "/me", me)
        .add("GET", "/accounts", accounts)
        .add("POST", "/accounts", open_account)
        .add("PATCH", "/accounts/{id}", change_account)
        .add("GET", "/events", events)
        .add("POST", "/signals", signal)
        .add_large("POST", "/hooks/{name}", LARGEST_HOOK, hook);
    routes = keys::routes(runs::routes(sso::routes(letters::routes(routes)), orgs), orgs);
    if orgs {
        routes = orgs::routes(routes);
    }
    for (name, record) in &spec.records {
        routes = records::routes(routes, name, record);
    }
    for (name, flow) in &spec.flows {
        routes = runs::flow_route(routes, name, flow);
    }
    routes
}

/// Tells browsers what never to do with an answer of ours.
async fn guarded(mut response: Response) -> Response {
    const SAID: [(HeaderName, &str); 4] = [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::REFERRER_POLICY, "strict-origin-when-cross-origin"),
        (
            header::CONTENT_SECURITY_POLICY,
            "script-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'",
        ),
    ];
    for (name, value) in SAID {
        response.headers_mut().entry(name).or_insert(HeaderValue::from_static(value));
    }
    response
}

fn cors() -> CorsLayer {
    let more = super::var("APP_ORIGINS").unwrap_or_default();
    let more = more.split(',').map(|origin| origin.trim().trim_end_matches('/'));
    let origins = NATIVE_ORIGINS.into_iter().chain(more).filter(|origin| !origin.is_empty());
    CorsLayer::new()
        .allow_origin(origins.filter_map(|origin| HeaderValue::from_str(origin).ok()).collect::<Vec<_>>())
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::PATCH, Method::DELETE])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("idempotency-key"),
            HeaderName::from_static(IN_ORG),
        ])
        .expose_headers([HeaderName::from_static(REQUEST_ID)])
        .max_age(Duration::from_secs(3_600))
}

pub(super) fn body<T: DeserializeOwned>(bytes: &Bytes) -> Fallible<T> {
    let bytes: &[u8] = if bytes.is_empty() { b"null" } else { bytes };
    serde_json::from_slice(bytes).map_err(|error| Fault::new(400, format!("the body does not read: {error}")))
}

fn admin_only(caller: &Caller) -> Fallible<()> {
    if caller.is_admin() { Ok(()) } else { Err(Fault::new(403, "this is for an admin")) }
}

#[derive(Deserialize)]
pub(super) struct Page {
    before: Option<String>,
    pub after: Option<i64>,
    limit: Option<i64>,
    /// Only the caller's own, of records everyone may read.
    pub mine: Option<bool>,
}

impl Page {
    pub fn before(&self) -> Option<&str> {
        self.before.as_deref().filter(|id| !id.contains('\0'))
    }

    pub fn limit(&self) -> i64 {
        self.limit.unwrap_or(PAGE).clamp(1, LARGEST_PAGE)
    }

    pub fn listed<'a>(&'a self, kind: &'a str, owner: Option<&'a str>) -> Listed<'a> {
        Listed { kind, owner, having: None, before: self.before(), limit: self.limit() }
    }

    /// `items`, and the id to ask for more before, if there may be more.
    pub fn of(&self, items: Vec<Value>) -> Response {
        let full = i64::try_from(items.len()).is_ok_and(|length| length == self.limit());
        let next = items.last().filter(|_| full).map(|last| last["id"].clone());
        Json(json!({"items": items, "next": next})).into_response()
    }
}

// Accounts.

async fn sign_up(State(api): Shared, bytes: Bytes) -> Answered {
    let signed_in = api.auth.sign_up(body(&bytes)?).await?;
    Ok((StatusCode::CREATED, Json(signed_in)).into_response())
}

async fn sign_in(State(api): Shared, bytes: Bytes) -> Answered {
    Ok(Json(api.auth.sign_in(body(&bytes)?).await?).into_response())
}

/// Signs out this device; the others stay.
async fn sign_out(State(api): Shared, headers: HeaderMap) -> Answered {
    api.auth.sign_out(&headers).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn new_password(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answered {
    Ok(Json(api.auth.new_password(&headers, body(&bytes)?).await?).into_response())
}

async fn me(State(api): Shared, headers: HeaderMap) -> Answered {
    let caller = api.auth.anyone(&headers).await?;
    let doc = api.engine.tx().get(&Key::new(ACCOUNTS, &caller.account)).await?;
    let mut seen = Account::read(&doc)?.seen(&caller.account);
    seen["via"] = json!(caller.via.map(|via| via.org));
    Ok(Json(seen).into_response())
}

async fn accounts(State(api): Shared, headers: HeaderMap, Query(page): Query<Page>) -> Answered {
    admin_only(&api.auth.caller(&headers).await?)?;
    let found = api.engine.store.list(page.listed(ACCOUNTS, None)).await?;
    let seen = found.iter().map(|(id, doc)| Ok(Account::read(doc)?.seen(id)));
    Ok(page.of(seen.collect::<Fallible<_>>()?))
}

async fn open_account(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct New {
        email: String,
        password: String,
        role: String,
    }
    admin_only(&api.auth.caller(&headers).await?)?;
    let New { email, password, role } = body(&bytes)?;
    let (id, account) = api.auth.open(Credentials { email, password, device: None }, &role).await?;
    Ok((StatusCode::CREATED, Json(account.seen(&id))).into_response())
}

async fn change_account(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answered {
    admin_only(&api.auth.caller(&headers).await?)?;
    let change: Change = body(&bytes)?;
    Ok(Json(api.auth.change(&id, change).await?.seen(&id)).into_response())
}

/// Everything that happened, for an admin to look into.
async fn events(State(api): Shared, headers: HeaderMap, Query(page): Query<Page>) -> Answered {
    admin_only(&api.auth.caller(&headers).await?)?;
    let told = Told { of: None, after: page.after.unwrap_or(0), limit: page.limit() };
    Ok(Json(json!({"items": api.engine.store.events(told).await?})).into_response())
}

// What comes from outside.

/// A signal from a service of our own, signed as Standard Webhooks are, or from
/// an admin.
async fn signal(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answered {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Told {
        // In the body, so that it is signed as well.
        name: String,
        #[serde(rename = "ref")]
        reference: String,
        outcome: Option<String>,
        #[serde(default)]
        data: Value,
    }
    if headers.contains_key("authorization") {
        admin_only(&api.auth.caller(&headers).await?)?;
    } else {
        Signed::Standard("APP_SIGNAL_SECRET").check(&headers, &bytes, api.engine.now())?;
    }
    let Told { name, reference, outcome, data } = body(&bytes)?;
    tell(&api.engine, Signal { name, reference, outcome, data }).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn hook(State(api): Shared, headers: HeaderMap, Path(name): Path<String>, bytes: Bytes) -> Answered {
    let (signed, reads) = api.hooks.get(&name).ok_or_else(|| Fault::new(404, "there is nothing here"))?;
    signed.check(&headers, &bytes, api.engine.now())?;
    match reads(body(&bytes)?) {
        Some(Incoming::Signal(signal)) => tell(&api.engine, signal).await?,
        Some(Incoming::Event(event)) => receive(&api.engine, &name, &event).await?,
        None => {}
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(super) async fn receive(engine: &Arc<Engine>, hook: &str, event: &WebhookEvent) -> Fallible<()> {
    let on = Trigger::Event(event.name.clone());
    if !engine.spec.flows.values().any(|flow| flow.on == on) {
        tracing::warn!(hook, event = event.name, "no flow is on the event of a webhook");
        return Err(Fault::new(404, format!("no flow is on `{}`", event.name)));
    }
    if event.about.is_empty() {
        return Err(Fault::new(400, "the event has no id"));
    }
    engine.received(hook, event).await
}

pub(super) async fn tell(engine: &Arc<Engine>, signal: Signal) -> Fallible<()> {
    let steps = engine.spec.flows.values().flat_map(|flow| &flow.steps);
    let waiting = |step: &&Step| matches!(&step.kind, Kind::Wait { signal: name, .. } if *name == signal.name);
    let waiting: Vec<&Step> = steps.filter(waiting).collect();
    if waiting.is_empty() {
        return Err(Fault::new(404, format!("no flow waits for `{}`", signal.name)));
    }
    if !waiting.iter().any(|step| step.takes(signal.outcome.as_deref())) {
        let given = signal.outcome.as_deref().unwrap_or("nothing");
        return Err(Fault::new(400, format!("`{}` does not come out as `{given}`", signal.name)));
    }
    if signal.reference.is_empty() {
        return Err(Fault::new(400, "`ref` is empty"));
    }
    let told = json!({"outcome": signal.outcome, "data": signal.data});
    engine.signal(&signal.name, &signal.reference, told).await
}
