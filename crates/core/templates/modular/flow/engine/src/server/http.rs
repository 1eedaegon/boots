//! The routes: those every app has, those of its records, and those its flows
//! are started by.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::sse::{Event as Sent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodFilter, get, on, patch, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use indexmap::IndexMap;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::Sender;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};

use super::auth::{ACCOUNTS, Account, Auth, Change, Credentials};
use super::schema;
use crate::app::{Incoming, Reads, Signal, Signed, WebhookEvent};
use crate::cx::Reply;
use crate::engine::{Caller, Engine, Fallible, Fault, RACES, Start, TASKS, load, lost, new_id};
use crate::fields::fitted;
use crate::run::{Run, State as RunState};
use crate::spec::{ADMIN, Flow, Kind, PAGED, Record, Spec, Step, Trigger};
use crate::steps::visible;
use crate::store::{Doc, Key, Listed, Told};
use crate::tx::{Author, whole};

/// The largest body of a request, and so of what a client can have kept at once.
const LARGEST_BODY: usize = 64 * 1024;
const LARGEST_HOOK: usize = 1024 * 1024;
/// How many runs an account may watch at once from one process, and for how
/// long: whoever still may see the run then connects again.
const MOST_WATCHED: usize = 20;
const LONGEST_WATCH: Duration = Duration::from_secs(300);
const PAGE: i64 = 50;
const LARGEST_PAGE: i64 = 200;
const LONGEST_KEY: usize = 200;
/// How often a watched run is looked at when nothing is heard of it, as when
/// another process works on it.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// Where the desktop and mobile apps come from.
const NATIVE_ORIGINS: [&str; 3] = ["tauri://localhost", "http://tauri.localhost", "https://tauri.localhost"];

pub(super) struct Api {
    engine: Arc<Engine>,
    auth: Arc<Auth>,
    hooks: HashMap<String, (Signed, Reads)>,
    watching: Mutex<HashMap<String, usize>>,
}

type Shared = State<Arc<Api>>;
type Answered = Result<Response, Fault>;

impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if self.status == 500 {
            eprintln!("{}", self.message);
            return (status, Json(json!({"error": "something went wrong"}))).into_response();
        }
        (status, Json(json!({"error": self.message}))).into_response()
    }
}

pub(super) fn router(
    engine: Arc<Engine>,
    auth: Arc<Auth>,
    hooks: HashMap<String, (Signed, Reads)>,
    own: Router,
) -> Router {
    let mut router = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/api/openapi.json", get(|State(api): Shared| async move { Json(schema::openapi(&api.engine.spec)) }))
        .route("/api/signup", post(sign_up))
        .route("/api/login", post(sign_in))
        .route("/api/logout", post(sign_out))
        .route("/api/password", post(new_password))
        .route("/api/me", get(me))
        .route("/api/accounts", get(accounts).post(open_account))
        .route("/api/accounts/{id}", patch(change_account))
        .route("/api/events", get(events))
        .route("/api/tasks", get(tasks))
        .route("/api/runs/{id}", get(run))
        .route("/api/runs/{id}/watch", get(watch))
        .route("/api/runs/{id}/{step}", post(answer))
        .route("/api/signals", post(signal))
        .route("/api/hooks/{name}", post(hook).layer(DefaultBodyLimit::max(LARGEST_HOOK)));
    for (name, record) in &engine.spec.records {
        router = record_routes(router, name, record);
    }
    for (name, flow) in &engine.spec.flows {
        router = flow_route(router, name, flow);
    }
    let router = router
        .route("/api/{*rest}", axum::routing::any(|| async { Fault::new(404, "there is nothing here") }))
        .layer(DefaultBodyLimit::max(LARGEST_BODY))
        .with_state(Arc::new(Api { engine, auth, hooks, watching: Mutex::default() }));
    let router = match super::var("WEB_DIR") {
        Some(web) => {
            let page = ServeFile::new(format!("{web}/index.html"));
            router.fallback_service(ServeDir::new(web).fallback(page))
        }
        None => router,
    };
    router.merge(own).layer(axum::middleware::map_response(guarded)).layer(cors())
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
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, HeaderName::from_static("idempotency-key")])
        .max_age(Duration::from_secs(3_600))
}

fn body<T: DeserializeOwned>(bytes: &Bytes) -> Fallible<T> {
    let bytes: &[u8] = if bytes.is_empty() { b"null" } else { bytes };
    serde_json::from_slice(bytes).map_err(|error| Fault::new(400, format!("the body does not read: {error}")))
}

fn admin_only(caller: &Caller) -> Fallible<()> {
    if caller.role == ADMIN { Ok(()) } else { Err(Fault::new(403, "this is for an admin")) }
}

#[derive(Deserialize)]
struct Page {
    before: Option<String>,
    after: Option<i64>,
    limit: Option<i64>,
    /// Only the caller's own, of records everyone may read.
    mine: Option<bool>,
}

impl Page {
    fn before(&self) -> Option<&str> {
        self.before.as_deref().filter(|id| !id.contains('\0'))
    }

    fn limit(&self) -> i64 {
        self.limit.unwrap_or(PAGE).clamp(1, LARGEST_PAGE)
    }

    fn listed<'a>(&'a self, kind: &'a str, owner: Option<&'a str>) -> Listed<'a> {
        Listed { kind, owner, having: None, before: self.before(), limit: self.limit() }
    }

    /// `items`, and the id to ask for more before, if there may be more.
    fn of(&self, items: Vec<Value>) -> Response {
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
    let caller = api.auth.caller(&headers).await?;
    let doc = api.engine.tx().get(&Key::new(ACCOUNTS, &caller.account)).await?;
    Ok(Json(Account::read(&doc)?.seen(&caller.account)).into_response())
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

// Records.

fn record_routes(router: Router<Arc<Api>>, name: &str, record: &Record) -> Router<Arc<Api>> {
    let (all, one) = (format!("/api/{name}"), format!("/api/{name}/{{p1}}"));
    let kind: Arc<str> = Arc::from(name);
    // Each handler takes the record's name along with what the request says.
    macro_rules! with {
        ($handler:ident $(, $arg:ident: $type:ty)*) => {{
            let kind = Arc::clone(&kind);
            move |State(api): Shared, headers: HeaderMap $(, $arg: $type)*| async move {
                let caller = api.auth.caller(&headers).await?;
                $handler(&api, &caller, &kind $(, $arg)*).await
            }
        }};
    }
    let router = router
        .route(&all, get(with!(list_records, page: Query<Page>, all: Query<BTreeMap<String, String>>)))
        .route(&one, get(with!(read_record, id: Path<String>)))
        .route(&format!("{one}/history"), get(with!(record_history, id: Path<String>, page: Query<Page>)));
    if record.crud.is_empty() {
        return router;
    }
    router.route(&all, post(with!(create_record, bytes: Bytes))).route(
        &one,
        patch(with!(update_record, id: Path<String>, bytes: Bytes)).delete(with!(delete_record, id: Path<String>)),
    )
}

impl Api {
    fn record(&self, kind: &str) -> Fallible<&Record> {
        self.engine.spec.records.get(kind).ok_or_else(|| Fault::new(404, "no such record"))
    }

    fn may_write(&self, kind: &str, caller: &Caller) -> Fallible<()> {
        if Spec::allows(&self.record(kind)?.crud, &caller.role) {
            return Ok(());
        }
        Err(Fault::new(403, format!("your role does not write a {kind}")))
    }

    /// Puts what `change` makes of the record in its place (none deletes it),
    /// over again if it lost a race.
    async fn write(
        &self,
        caller: &Caller,
        key: &Key,
        change: impl Fn(&Doc) -> Fallible<Option<Value>>,
    ) -> Fallible<Value> {
        let author = Author { by: caller.account.clone(), run: None };
        for race in 0..RACES {
            let mut tx = self.engine.tx();
            let body = change(&tx.get(key).await?)?;
            tx.put_record(key.clone(), body, &author).await?;
            let made = whole(&key.id, &tx.get(key).await?);
            let started = self.engine.start_told(&mut tx, 0).await?;
            if tx.commit().await? {
                self.engine.take_up(started);
                return Ok(made);
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }
}

fn missing(kind: &str) -> Fault {
    Fault::new(404, format!("there is no such {kind}"))
}

async fn list_records(
    api: &Api,
    caller: &Caller,
    kind: &str,
    Query(page): Query<Page>,
    Query(all): Query<BTreeMap<String, String>>,
) -> Answered {
    let record = api.record(kind)?;
    // Whatever else is asked for is a field and what it holds.
    let asked = all.iter().filter(|(name, _)| !PAGED.contains(&name.as_str()));
    let having = asked.map(|(name, text)| {
        let field = record.fields.get(name);
        let value = field.and_then(|field| field.kind.asked(text));
        let value = value.ok_or_else(|| Fault::new(400, format!("a {kind} is not found by `{name}={text}`")))?;
        Ok((name.clone(), value))
    });
    let having: Map<String, Value> = having.collect::<Fallible<_>>()?;
    let owner = (!record.read_by(&caller.role) || page.mine == Some(true)).then_some(caller.account.as_str());
    let of = Listed { having: Some(&having).filter(|having| !having.is_empty()), ..page.listed(kind, owner) };
    let found = api.engine.store.list(of).await?;
    Ok(page.of(found.iter().map(|(id, doc)| whole(id, doc)).collect()))
}

async fn read_record(api: &Api, caller: &Caller, kind: &str, Path(id): Path<String>) -> Answered {
    let doc = api.engine.tx().get(&Key::new(kind, &id)).await?;
    if doc.body.is_none() || !(api.record(kind)?.read_by(&caller.role) || caller.may_see(&doc.owner)) {
        return Err(missing(kind));
    }
    Ok(Json(whole(&id, &doc)).into_response())
}

async fn record_history(
    api: &Api,
    caller: &Caller,
    kind: &str,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Answered {
    let doc = api.engine.tx().get(&Key::new(kind, &id)).await?;
    // It names who did what, so it is for the owner even if all may read the record.
    if doc.version == 0 || !caller.may_see(&doc.owner) {
        return Err(missing(kind));
    }
    let told = Told { of: Some(Key::new(kind, &id)), after: page.after.unwrap_or(0), limit: page.limit() };
    Ok(Json(json!({"items": api.engine.store.events(told).await?})).into_response())
}

async fn create_record(api: &Api, caller: &Caller, kind: &str, bytes: Bytes) -> Answered {
    api.may_write(kind, caller)?;
    let given = fitted(&api.record(kind)?.fields, body(&bytes)?, true).map_err(|why| Fault::new(400, why))?;
    let key = Key::new(kind, &new_id(api.engine.now()));
    let made = api.write(caller, &key, |_| Ok(Some(given.clone()))).await?;
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

/// Sets the fields given; one given as null is taken away.
async fn update_record(api: &Api, caller: &Caller, kind: &str, Path(id): Path<String>, bytes: Bytes) -> Answered {
    api.may_write(kind, caller)?;
    let given = fitted(&api.record(kind)?.fields, body(&bytes)?, false).map_err(|why| Fault::new(400, why))?;
    let change = |doc: &Doc| {
        let Some(Value::Object(mut fields)) = doc.body.clone().filter(|_| caller.may_see(&doc.owner)) else {
            return Err(missing(kind));
        };
        for (name, value) in given.as_object().into_iter().flatten() {
            if value.is_null() {
                fields.remove(name);
            } else {
                fields.insert(name.clone(), value.clone());
            }
        }
        Ok(Some(Value::Object(fields)))
    };
    Ok(Json(api.write(caller, &Key::new(kind, &id), change).await?).into_response())
}

async fn delete_record(api: &Api, caller: &Caller, kind: &str, Path(id): Path<String>) -> Answered {
    api.may_write(kind, caller)?;
    let change = |doc: &Doc| match &doc.body {
        Some(_) if caller.may_see(&doc.owner) => Ok(None),
        _ => Err(missing(kind)),
    };
    api.write(caller, &Key::new(kind, &id), change).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// Flows and runs.

fn flow_route(router: Router<Arc<Api>>, name: &str, flow: &Flow) -> Router<Arc<Api>> {
    let Trigger::Http { method, path } = &flow.on else {
        return router;
    };
    let Ok(method) =
        Method::from_bytes(method.as_bytes()).map_err(|_| ()).and_then(|m| MethodFilter::try_from(m).map_err(|_| ()))
    else {
        return router;
    };
    // The router wants one name for each place; ours differ from flow to flow.
    let mut names = Vec::new();
    let placed = path.split('/').enumerate().map(|(nth, part)| {
        match part.strip_prefix('{').and_then(|part| part.strip_suffix('}')) {
            Some(param) => {
                let place = format!("p{}", nth - 1);
                names.push((place.clone(), param.to_owned()));
                format!("{{{place}}}")
            }
            None => part.to_owned(),
        }
    });
    let route = format!("/api{}", placed.collect::<Vec<_>>().join("/"));
    let (flow, names) = (name.to_owned(), Arc::new(names));
    let handler = move |State(api): Shared,
                        headers: HeaderMap,
                        Path(given): Path<HashMap<String, String>>,
                        bytes: Bytes| async move {
        let params = names.iter().filter_map(|(place, name)| Some((name.clone(), given.get(place)?.clone())));
        start(&api, &headers, flow, params.collect(), &bytes).await
    };
    router.route(&route, on(method, handler))
}

async fn start(
    api: &Api,
    headers: &HeaderMap,
    flow: String,
    params: IndexMap<String, String>,
    bytes: &Bytes,
) -> Answered {
    let caller = api.auth.caller(headers).await?;
    let spec = api.engine.spec.flows.get(&flow).ok_or_else(|| Fault::new(404, "no such flow"))?;
    if !Spec::allows(&spec.roles, &caller.role) {
        return Err(Fault::new(403, format!("this is for: {}", spec.roles.join(", "))));
    }
    let input = fitted(&spec.input, body(bytes)?, true).map_err(|why| Fault::new(400, why))?;
    let key = match headers.get("idempotency-key") {
        None => None,
        Some(key) => {
            let key = key.to_str().ok().filter(|key| !key.is_empty() && key.len() <= LONGEST_KEY);
            Some(key.ok_or_else(|| Fault::new(400, "the idempotency key is empty, too long or not text"))?.to_owned())
        }
    };
    let (id, run) = api.engine.start(Start { flow, caller: caller.clone(), params, input, key }).await?;
    Ok(run_answer(&id, &run, &caller))
}

/// 200 for a run that is done, 202 for one that goes on, 422 for one that failed.
fn run_answer(id: &str, run: &Run, caller: &Caller) -> Response {
    let status = match run.state {
        RunState::Done => StatusCode::OK,
        RunState::Failed | RunState::Undoing => StatusCode::UNPROCESSABLE_ENTITY,
        RunState::Running | RunState::Waiting => StatusCode::ACCEPTED,
    };
    (status, Json(seen_run(id, run, caller))).into_response()
}

/// The run as `caller` may see it: of what steps handed on, only what the flow
/// `shows`, unless they are an admin.
fn seen_run(id: &str, run: &Run, caller: &Caller) -> Value {
    let steps = run.steps.iter().map(|(name, step)| {
        let shows = run.plan.iter().find(|one| one.name == *name).map(|one| one.shows.as_slice()).unwrap_or_default();
        let out = match &step.out {
            out if caller.role == ADMIN => out.clone(),
            Value::Object(out) => {
                out.iter().filter(|(field, _)| shows.contains(field)).map(|(k, v)| (k.clone(), v.clone())).collect()
            }
            _ => Value::Null,
        };
        (name.clone(), json!({"state": step.state, "outcome": step.outcome, "out": out}))
    });
    json!({
        "id": id,
        "flow": run.flow,
        "about": run.about,
        "state": run.state,
        "error": run.error,
        "steps": steps.collect::<serde_json::Map<_, _>>(),
    })
}

/// The run, if `caller` may see it.
async fn visible_run(api: &Api, caller: &Caller, id: &str) -> Fallible<Run> {
    let run = load(&mut api.engine.tx(), id).await?;
    run.filter(|run| visible(run, caller)).ok_or_else(|| missing("run"))
}

/// Counts what an account watches, until it is dropped.
struct Watching(Arc<Api>, String);

impl Watching {
    fn new(api: &Arc<Api>, account: &str) -> Fallible<Self> {
        let mut watching = api.watching.lock().map_err(|_| Fault::new(500, "poisoned"))?;
        let count = watching.entry(account.to_owned()).or_default();
        if *count >= MOST_WATCHED {
            return Err(Fault::new(429, "you watch too many runs at once"));
        }
        *count += 1;
        Ok(Self(Arc::clone(api), account.to_owned()))
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let Ok(mut watching) = self.0.watching.lock() else { return };
        if let Some(count) = watching.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                watching.remove(&self.1);
            }
        }
    }
}

async fn run(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let run = visible_run(&api, &caller, &id).await?;
    Ok(Json(seen_run(&id, &run, &caller)).into_response())
}

/// Sends the run and what it emits to `sender`, for as long as it goes on.
async fn tell_of(api: &Api, caller: &Caller, id: &str, sender: &Sender<(&'static str, Value)>) {
    let (mut told, mut last) = (Value::Null, 0);
    while !api.engine.lives.stopped() {
        let (sent, mut live) = api.engine.lives.watch(id);
        let Ok(run) = visible_run(api, caller, id).await else {
            return;
        };
        let seen = seen_run(id, &run, caller);
        if seen != told {
            if sender.send(("run", seen.clone())).await.is_err() {
                return;
            }
            told = seen;
        }
        if run.state.ended() {
            return;
        }
        for (number, data) in sent.into_iter().filter(|(number, _)| *number > last).collect::<Vec<_>>() {
            if sender.send(("data", data)).await.is_err() {
                return;
            }
            last = number;
        }
        loop {
            let data = tokio::select! {
                () = sender.closed() => return,
                data = tokio::time::timeout(LOOK_AGAIN, live.recv()) => data,
            };
            match data {
                Ok(Ok((number, data))) => {
                    if sender.send(("data", data)).await.is_err() {
                        return;
                    }
                    last = number;
                }
                // It stopped working here, or this one fell behind: what was missed is still kept.
                Ok(Err(RecvError::Closed | RecvError::Lagged(_))) => break,
                Err(_) => {
                    // Nothing heard: it may go on elsewhere.
                    let Ok(run) = visible_run(api, caller, id).await else {
                        return;
                    };
                    if seen_run(id, &run, caller) != told {
                        break;
                    }
                }
            }
        }
    }
}

/// Sends the run whenever it changes (`run`) and what its steps emit (`data`),
/// until it ends.
async fn watch(
    State(api): Shared,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Sent, Infallible>>>, Fault> {
    let caller = api.auth.caller(&headers).await?;
    visible_run(&api, &caller, &id).await?;
    let watching = Watching::new(&api, &caller.account)?;
    let (sender, receiver) = tokio::sync::mpsc::channel(64);
    tokio::spawn(async move {
        // It ends with the run, when nobody listens, or when its time is up.
        let _ = tokio::time::timeout(LONGEST_WATCH, tell_of(&api, &caller, &id, &sender)).await;
        drop(watching);
    });
    let stream = stream::unfold(receiver, |mut receiver| async move {
        let (name, data) = receiver.recv().await?;
        Some((Ok(Sent::default().event(name).data(data.to_string())), receiver))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// What waits for the caller, or for someone of their role other than who
/// started it.
async fn tasks(State(api): Shared, headers: HeaderMap, Query(page): Query<Page>) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let (store, limit) = (&api.engine.store, page.limit());
    if caller.role == ADMIN {
        let found = store.list(page.listed(TASKS, None)).await?;
        return Ok(page.of(found.iter().map(|(id, doc)| whole(id, doc)).collect()));
    }
    let (theirs, own) = (store.list(page.listed(TASKS, Some(&caller.role))), Some(caller.account.as_str()));
    let mut found = theirs.await?;
    found.extend(store.list(page.listed(TASKS, own)).await?);
    found.sort_by(|(one, _), (other, _)| other.cmp(one));
    found.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let full = i64::try_from(found.len()).is_ok_and(|length| length == limit);
    let next = found.last().filter(|_| full).map(|(id, _)| id.clone());
    // What they started themselves waits for another of their role.
    let others = |doc: &Doc| {
        doc.owner == caller.account || doc.body.as_ref().is_some_and(|task| task["by"] != json!(caller.account))
    };
    let items: Vec<Value> = found.iter().filter(|(_, doc)| others(doc)).map(|(id, doc)| whole(id, doc)).collect();
    Ok(Json(json!({"items": items, "next": next})).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Said {
    outcome: Option<String>,
    #[serde(default)]
    data: Value,
}

async fn answer(
    State(api): Shared,
    headers: HeaderMap,
    Path((id, step)): Path<(String, String)>,
    bytes: Bytes,
) -> Answered {
    let caller = api.auth.caller(&headers).await?;
    let said: Said = body(&bytes)?;
    let reply = Reply { outcome: said.outcome, out: said.data };
    let run = api.engine.answer(&id, &step, &caller, reply).await?;
    Ok(run_answer(&id, &run, &caller))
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
        eprintln!("webhook {hook}: no flow is on `{}`", event.name);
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
