//! What is logged and counted of each request, and whether the server is ready for them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::FutureExt;
use serde_json::json;
use tokio::sync::Mutex;
use tower::ServiceExt;
use tracing::Instrument;

use super::auth::IN_ORG;
use crate::background::REQUEST;
use crate::engine::{Engine, is_id, new_id};
use crate::store::Key;

/// Names a request, in the log and in its answer. A proxy in front may have given it one.
pub(super) const REQUEST_ID: &str = "x-request-id";
const LONGEST_ID: usize = 100;
/// How long the database has to answer.
const ANSWERS_WITHIN: Duration = Duration::from_secs(3);
/// How long an answer of it counts, so that nobody has it asked with each request.
pub(super) const COUNTS_FOR: Duration = Duration::from_secs(1);
/// How late a run is before it is counted as overdue, and how many are counted.
const LATE_MS: i64 = 30_000;
const MOST_COUNTED: i64 = 1_000;

/// `text` if it is what an id looks like. Anyone can send anything here, and it goes to the log.
fn sound(text: &str) -> Option<&str> {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    (!text.is_empty() && text.len() <= LONGEST_ID && text.chars().all(plain)).then_some(text)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().and_then(sound)
}

/// Logs and counts a request by its route. The path, the query and the headers may hold secrets
/// and are left out, as is the body.
pub(super) async fn watched(State(engine): State<Arc<Engine>>, request: Request, next: Next) -> Response {
    let id = header(request.headers(), REQUEST_ID).map_or_else(|| new_id(engine.now()), str::to_owned);
    let route = request.extensions().get::<MatchedPath>().map_or("other", MatchedPath::as_str).to_owned();
    let method = known(request.method());
    let in_path = request.uri().path().strip_prefix("/api/orgs/").and_then(|rest| rest.split('/').next());
    // Only what was asked for: access is checked later.
    let asked_org = in_path.or_else(|| header(request.headers(), IN_ORG)).filter(|org| is_id(org));
    let span = tracing::error_span!("request", id, method, route, asked_org);

    let mut answering = Answering { engine, span: span.clone(), method, route, since: Instant::now(), status: None };
    let mut response = REQUEST.scope(id.clone(), next.run(request)).instrument(span).await;
    answering.status = Some(response.status());
    drop(answering);
    if let Ok(id) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(HeaderName::from_static(REQUEST_ID), id);
    }
    response
}

/// A request in progress. Logged and counted on drop, so that one whose client disconnected is
/// included.
struct Answering {
    engine: Arc<Engine>,
    span: tracing::Span,
    method: &'static str,
    route: String,
    since: Instant,
    status: Option<StatusCode>,
}

impl Drop for Answering {
    fn drop(&mut self) {
        let (took, route) = (self.since.elapsed(), self.route.as_str());
        let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        self.span.in_scope(|| match self.status.map(|status| status.as_u16()) {
            None if std::thread::panicking() => tracing::error!(ms, "panicked"),
            None => tracing::warn!(ms, "cancelled"),
            Some(status) if status >= 500 => tracing::error!(status, ms, "answered"),
            Some(status) if route == "/health" || route == "/ready" => tracing::debug!(status, ms, "answered"),
            Some(status) => tracing::info!(status, ms, "answered"),
        });
        let unanswered = if std::thread::panicking() { "panicked" } else { "cancelled" };
        let status = self.status.as_ref().map_or(unanswered, StatusCode::as_str);
        self.engine.meter.requests.with_label_values(&[self.method, route, status]).inc();
        self.engine.meter.seconds.with_label_values(&[self.method, route]).observe(took.as_secs_f64());
    }
}

/// Its name if it is one of the usual: a sender can make up any.
fn known(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        _ => "other",
    }
}

/// Whether the app has a route `/ready`, for any method. It then replaces the one of the engine, as two of the
/// same path cannot be merged. No handler is run to find out.
pub(super) fn has_ready(own: &Router) -> bool {
    if !own.has_routes() {
        return false;
    }
    let found = async |request: Request, _: Next| {
        let path = request.extensions().get::<MatchedPath>().map(MatchedPath::as_str);
        if path == Some("/ready") { StatusCode::OK } else { StatusCode::NOT_FOUND }
    };
    let asked = own.clone().route_layer(axum::middleware::from_fn(found)).fallback(StatusCode::NOT_FOUND);
    let answer = asked.oneshot(axum::http::Request::get("/ready").body(Body::empty()).expect("the request is valid"));
    answer.now_or_never().is_some_and(|answer| answer.is_ok_and(|answer| answer.status() == StatusCode::OK))
}

/// Whether the database answered lately.
#[derive(Default)]
pub(super) struct Ready(Mutex<Option<(Instant, bool)>>);

impl Ready {
    /// One asks, and the others that come meanwhile get the same answer.
    pub async fn is(&self, engine: &Engine) -> bool {
        let mut last = self.0.lock().await;
        if let Some((_, was)) = last.filter(|(at, _)| at.elapsed() < COUNTS_FOR) {
            return was;
        }
        let ready = answers(engine).await;
        *last = Some((Instant::now(), ready));
        ready
    }

    pub async fn answer(&self, engine: &Engine) -> Response {
        if self.is(engine).await {
            Json(json!({"status": "ready"})).into_response()
        } else {
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "the database does not answer"}))).into_response()
        }
    }
}

async fn answers(engine: &Engine) -> bool {
    let key = [Key::new("_ready", "")];
    match tokio::time::timeout(ANSWERS_WITHIN, engine.store.get(&key)).await {
        Ok(Ok(_)) => true,
        Ok(Err(error)) => {
            tracing::error!(%error, "not ready");
            false
        }
        Err(_) => {
            tracing::error!("not ready: the database does not answer in time");
            false
        }
    }
}

/// What `METRICS_ADDRESS` serves. It is not among the routes of the app, as it is for nobody
/// on the internet.
pub(super) fn metrics(engine: Arc<Engine>) -> Router {
    Router::new().route("/metrics", get(measured)).with_state(engine)
}

async fn measured(State(engine): State<Arc<Engine>>) -> Response {
    let late = tokio::time::timeout(ANSWERS_WITHIN, engine.store.due(engine.now() - LATE_MS, MOST_COUNTED)).await;
    let late = late.ok().and_then(Result::ok);
    engine.meter.database.set(i64::from(late.is_some()));
    if let Some(late) = late {
        engine.meter.overdue.set(i64::try_from(late.len()).unwrap_or(i64::MAX));
    }
    match engine.meter.text() {
        Ok(text) => ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response(),
        Err(error) => {
            tracing::error!(%error, "the metrics were not written");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
