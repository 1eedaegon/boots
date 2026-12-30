//! What is logged and counted of requests, and what is not.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use serde_json::{Value, json};
use tower::ServiceExt;
use tracing_subscriber::fmt::MakeWriter;

use super::tester::Tester;
use super::{http, logs, requests};
use crate::app::{App, Signal, Signed};
use crate::cx::{Cx, Reply, broken};
use crate::store::{Batch, Doc, Event, Key, Listed, Memory, Old, Store, StoreError, Stored, Told};
use crate::usage::{Usage, UsageHour};

const YAML: &str = "name: p
roles: [user]
orgs: [owner, member]
records:
  note: {fields: {title: text}, crud: user}
flows:
  pay: {on: POST /pay, of: org, as: [owner, member], input: {card: text}, steps: {charge: {call: true, retry: 1}}}
  hold: {on: POST /hold, as: user, steps: {order: , paid: {after: order, wait: paid, of: order.ref, then: [ok, no]}}}
";

/// What is logged meanwhile.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Log {
    type Writer = Self;

    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

impl Log {
    fn new() -> (Self, tracing::subscriber::DefaultGuard) {
        // `tracing` remembers for all threads which spans nobody wants. With this one, which wants all,
        // tests that run at the same time do not turn off each other's.
        static ALL: Once = Once::new();
        ALL.call_once(|| {
            let all = tracing_subscriber::fmt().with_max_level(tracing::Level::TRACE).with_writer(std::io::sink);
            tracing::subscriber::set_global_default(all.finish()).unwrap();
        });
        let log = Self::default();
        let lines = tracing_subscriber::fmt().json().with_max_level(tracing::Level::TRACE).with_writer(log.clone());
        (log.clone(), tracing::subscriber::set_default(lines.finish()))
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The lines that say `message`.
    fn lines(&self, message: &str) -> Vec<Value> {
        let all = self.text();
        let all = all.lines().map(|line| serde_json::from_str::<Value>(line).unwrap());
        all.filter(|line| line["fields"]["message"] == message).collect()
    }
}

/// Fails the first time.
fn app() -> App {
    let failed = Arc::new(AtomicBool::new(false));
    let reads = |body: Value| Some(Signal::new("paid", body["ref"].as_str()?).with(body));
    App::new(YAML)
        .hook("pay", Signed::Stripe("PAY_SECRET"), reads)
        .on("hold.order", |_| async { Ok(Reply::out(json!({"ref": "x"}))) })
        .on("pay.charge", move |_: Cx| {
            let first = !failed.swap(true, Ordering::SeqCst);
            async move {
                tracing::info!("the handler is at it");
                if first { Err(broken("the line was cut")) } else { Ok(Reply::done()) }
            }
        })
}

#[tokio::test]
async fn no_secret_is_logged() {
    let (log, _guard) = Log::new();
    let tester = Tester::new(app());
    let ann = tester.org().await;
    let mut secrets = vec!["a long password".to_owned(), "another password".to_owned(), "4242 4242".to_owned()];
    let anyone = ann.signed_out();
    let signed_up = anyone.post("/signup", json!({"email": "bob@example.com", "password": "a long password"})).await;
    let bob = anyone.with(&signed_up);
    anyone.post("/login", json!({"email": "bob@example.com", "password": "another password"})).await;
    bob.post("/password", json!({"old": "a long password", "new": "another password"})).await;
    anyone.post("/password/forgot", json!({"email": "bob@example.com"})).await;
    let key = ann.post(&format!("/orgs/{}/api-keys", ann.org()), json!({"name": "ci", "grade": "member"})).await;
    let invite = ann.post(&format!("/orgs/{}/invites", ann.org()), json!({"grade": "member"})).await;
    let key = key.body["key"].as_str().unwrap().to_owned();
    ann.with_key(&key).post("/pay", json!({"card": "4242 4242"})).await;
    ann.post("/note", json!({"title": "4242 4242", "odd": "4242 4242"})).await;
    ann.post("/note", json!({"title": "4242 4242"})).await;
    ann.get(&format!("/note?before={key}")).await;
    bob.post("/join", json!({"code": invite.body["code"]})).await;
    ann.post("/hold", json!({})).await;
    for outcome in ["ok", "no"] {
        tester.signal(Signal::new("paid", "x").to(outcome).with(json!({"card": "4242 4242"}))).await;
    }
    assert_eq!(log.lines("ignored a signal that came before, otherwise").len(), 1);
    tester.post_hook("pay", ("stripe-signature", "t=1,v1=c0ffee"), "{\"card\": \"4242 4242\"}").await;

    let more = [&signed_up.body["token"], &invite.body["code"]];
    secrets.extend(more.into_iter().map(|text| text.as_str().unwrap().to_owned()));
    secrets.extend([key, ann.token.clone(), "c0ffee".to_owned()]);
    let said = log.text();
    assert!(log.lines("answered").len() > 10, "{said}");
    for secret in secrets {
        assert!(secret.len() > 5 && !said.contains(&secret), "{secret} is in\n{said}");
    }
}

#[tokio::test]
async fn what_a_request_brings_about_is_logged_with_its_id() {
    let (log, _guard) = Log::new();
    let tester = Tester::new(app());
    let ann = tester.org().await;
    let ask = |id: &str| {
        Request::post("/api/pay")
            .header("authorization", format!("Bearer {}", ann.token))
            .header("x-org", ann.org())
            .header("x-request-id", id)
            .body(Body::from("{}"))
            .unwrap()
    };
    let answer = tester.router.clone().oneshot(ask("from-the-proxy.1")).await.unwrap();
    assert_eq!(answer.headers()["x-request-id"], "from-the-proxy.1");
    tester.engine.quiet().await;
    let failed = &log.lines("a call failed")[0];
    let fields = &failed["fields"];
    assert_eq!(
        (&fields["flow"], &fields["step"], &fields["org"]),
        (&json!("pay"), &json!("charge"), &json!(ann.org()))
    );
    assert_eq!(fields["error"], "the line was cut");
    // In a span of their own, as the request was answered before.
    for line in [failed, &log.lines("the handler is at it")[1]] {
        assert_eq!(line["spans"][0], json!({"name": "work", "request": "from-the-proxy.1"}), "{line}");
    }
    let answered = log.lines("answered").into_iter().find(|line| line["spans"][0]["id"] == "from-the-proxy.1").unwrap();
    assert_eq!(answered["spans"][0]["asked_org"], json!(ann.org()));
    let handler = &log.lines("the handler is at it")[1]["spans"][1];
    assert_eq!((&handler["name"], &handler["run"], &handler["attempt"]), (&json!("step"), &fields["run"], &json!(2)));

    // One that is no id is not taken into the log.
    let answer = tester.router.clone().oneshot(ask("{\"level\": \"x\"}")).await.unwrap();
    assert!(!answer.headers()["x-request-id"].to_str().unwrap().contains("level"));
}

#[tokio::test]
async fn what_is_counted_is_served_apart_from_the_app() {
    let tester = Tester::new(app());
    let ann = tester.org().await;
    ann.post("/pay", json!({"card": "1"})).await;
    ann.get("/note/made-up").await;
    for path in ["/metrics", "/api/metrics"] {
        let answer = tester.router.clone().oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(answer.status(), 404, "{path}");
    }
    let measured = requests::metrics(Arc::clone(&tester.engine));
    let answer = measured.oneshot(Request::get("/metrics").body(Body::empty()).unwrap()).await.unwrap();
    let text = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(text.to_vec()).unwrap();
    for line in [
        r#"flow_requests_total{method="POST",route="/api/pay",status="202"} 1"#,
        r#"flow_requests_total{method="GET",route="/api/note/{p1}",status="404"} 1"#,
        r#"flow_request_seconds_count{method="POST",route="/api/pay"} 1"#,
        r#"flow_runs_total{flow="pay",result="done"} 1"#,
        r#"flow_retries_total{flow="pay",step="charge"} 1"#,
        "flow_runs_overdue 0",
        "flow_database_up 1",
        "flow_races_total ",
    ] {
        assert!(text.contains(line), "{line} is not in\n{text}");
    }
    assert!(!text.contains("made-up"));
}

/// A database that can be cut off.
#[derive(Default)]
struct Cut(Memory, AtomicBool);

impl Cut {
    fn up(&self) -> Result<&Memory, StoreError> {
        if self.1.load(Ordering::SeqCst) { Err(StoreError::Failed("it is gone".to_owned())) } else { Ok(&self.0) }
    }
}

macro_rules! passed_on {
    ($self:ident, $call:ident($($given:expr),*)) => {
        match $self.up() {
            Ok(memory) => memory.$call($($given),*),
            Err(error) => Box::pin(async { Err(error) }),
        }
    };
}

impl Store for Cut {
    fn get<'a>(&'a self, keys: &'a [Key]) -> Stored<'a, Vec<Doc>> {
        passed_on!(self, get(keys))
    }
    fn commit(&self, batch: Batch) -> Stored<'_, bool> {
        passed_on!(self, commit(batch))
    }
    fn list<'a>(&'a self, of: Listed<'a>) -> Stored<'a, Vec<(String, Doc)>> {
        passed_on!(self, list(of))
    }
    fn due(&self, now: i64, limit: i64) -> Stored<'_, Vec<String>> {
        passed_on!(self, due(now, limit))
    }
    fn events(&self, told: Told) -> Stored<'_, Vec<Event>> {
        passed_on!(self, events(told))
    }
    fn remove<'a>(&'a self, old: Old<'a>) -> Stored<'a, i64> {
        passed_on!(self, remove(old))
    }
    fn record(&self, usages: Vec<Usage>) -> Stored<'_, Vec<bool>> {
        passed_on!(self, record(usages))
    }
    fn add_up(&self, now: i64, limit: i64) -> Stored<'_, i64> {
        passed_on!(self, add_up(now, limit))
    }
    fn used<'a>(&'a self, owner: &'a str, metric: &'a str, since: i64) -> Stored<'a, i64> {
        passed_on!(self, used(owner, metric, since))
    }
    fn hours(&self, changed: i64, limit: i64) -> Stored<'_, Vec<UsageHour>> {
        passed_on!(self, hours(changed, limit))
    }
}

#[tokio::test]
async fn the_server_is_ready_while_its_database_answers() {
    let store = Arc::new(Cut::default());
    let tester = Tester::with(app(), Arc::<Cut>::clone(&store));
    let status = async |path: &str| {
        // Longer than an answer counts.
        tokio::time::sleep(requests::COUNTS_FOR).await;
        let request = Request::get(path).body(Body::empty()).unwrap();
        tester.router.clone().oneshot(request).await.unwrap().status()
    };
    assert_eq!(status("/ready").await, StatusCode::OK);
    store.1.store(true, Ordering::SeqCst);
    assert_eq!(status("/ready").await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(status("/health").await, StatusCode::OK, "it is not started again for that");
    store.1.store(false, Ordering::SeqCst);
    assert_eq!(status("/ready").await, StatusCode::OK);
}

#[tokio::test]
async fn an_org_that_is_not_an_id_is_not_logged() {
    let (log, _guard) = Log::new();
    let tester = Tester::new(app());
    for request in
        [Request::get("/api/orgs/a-pasted-token/note"), Request::get("/api/runs").header("x-org", "a-pasted-token")]
    {
        tester.router.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    }
    assert!(log.lines("answered").len() == 2 && !log.text().contains("a-pasted-token"), "{}", log.text());
}

#[tokio::test]
async fn a_request_that_was_cancelled_is_logged_and_counted() {
    let (log, _guard) = Log::new();
    let tester = Tester::new(app());
    let slow = Router::new().route("/slow", get(|| async { tokio::time::sleep(Duration::from_secs(60)).await }));
    let slow = slow.layer(axum::middleware::from_fn_with_state(Arc::clone(&tester.engine), requests::watched));
    let asked = slow.oneshot(Request::get("/slow").body(Body::empty()).unwrap());
    assert!(tokio::time::timeout(Duration::from_millis(20), asked).await.is_err());
    assert_eq!(log.lines("cancelled")[0]["spans"][0]["route"], "/slow");
    assert!(tester.engine.meter.text().unwrap().contains(r#"route="/slow",status="cancelled"} 1"#));
}

#[tokio::test]
async fn an_app_keeps_its_own_ready_route() {
    async fn never() -> StatusCode {
        panic!("no handler is run")
    }
    let own = |path: &str| Router::<()>::new().route(path, get(never));
    assert!(requests::has_ready(&own("/ready")));
    assert!(!requests::has_ready(&own("/{*rest}")) && !requests::has_ready(&own("/other")));
    assert!(!requests::has_ready(&Router::new()));

    let tester = Tester::new(app());
    let own = || Router::new().route("/ready", get(|| async { "mine" }));
    let (engine, auth) = (Arc::clone(&tester.engine), Arc::clone(&tester.auth));
    let router = http::router(engine, auth, None, HashMap::new(), own());
    let answer = router.oneshot(Request::get("/ready").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(axum::body::to_bytes(answer.into_body(), 10).await.unwrap(), "mine");
}

#[test]
fn libraries_are_quiet_unless_they_are_named() {
    let logs = |asked: Option<&str>, target: &str, level: tracing::Level| {
        logs::filter(asked).unwrap().would_enable(target, &level)
    };
    use tracing::Level;
    assert!(logs(None, "flow", Level::INFO) && !logs(None, "flow", Level::DEBUG));
    assert!(logs(Some("trace"), "desk_core", Level::TRACE) && !logs(Some("trace"), "hyper::proto", Level::INFO));
    assert!(logs(Some("info,sqlx=debug"), "sqlx::query", Level::DEBUG));
    assert!(!logs(Some("error"), "sqlx::query", Level::WARN));
    assert!(logs::filter(Some("flow=loud")).is_err());
}
