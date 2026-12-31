//! The app over HTTP: sign-in, records, flows, webhooks, and the web build if there is one.

#[cfg(test)]
mod access_tests;
mod auth;
mod connections;
#[cfg(test)]
mod connections_tests;
mod http;
mod keys;
mod letters;
mod logs;
mod oidc;
mod orgs;
mod postgres;
#[cfg(test)]
mod race_tests;
mod records;
mod requests;
#[cfg(test)]
mod requests_tests;
mod routes;
mod runs;
mod schema;
mod signed;
mod signer;
mod smtp;
mod sso;
#[cfg(test)]
mod sso_tests;
#[cfg(test)]
mod stored_tests;
mod tester;

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::http::HeaderMap;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::access::Caller;
use crate::app::App;
use crate::engine::{Engine, Fault};
use crate::sso::Sso;
use crate::store::{Key, Memory, Store, StoreError};
use crate::tx::Tx;
use crate::usage::{Usage, left};
use auth::Auth;
use letters::Letters;
use postgres::Postgres;
use signer::Signer;
use sso::SignIns;
pub use tester::{Answer, Client, Tester};

/// How often to look for due runs: interrupted ones, expired waits, and `every` flows.
const SWEEP: Duration = Duration::from_secs(1);
/// How long active requests can take after the process was told to stop.
const LAST_WORDS: Duration = Duration::from_secs(10);
/// The minimum length of the signing key.
const SHORTEST_KEY: usize = 32;

type Outcome<T> = Result<T, String>;

/// Runs the app according to its arguments. With `serve` or no argument it starts the server.
/// `check` prints the problems of `app.yaml`. `types [file]` and `openapi [file]` write the client
/// types and the API document. `answer` serves requests but leaves calls and timers to another process running
/// `serve`, for platforms that stop this one between requests.
pub fn main(app: App) -> ExitCode {
    main_with(app, |_| Router::new())
}

/// The running app, for custom routes that need the caller.
#[derive(Clone)]
pub struct Server(Arc<Auth>);

impl Server {
    /// The caller of a request, or an error response. If `x-org` names an organization,
    /// `caller.member` is their membership in it. Sessions of an organization's provider are always
    /// in that organization and have no role.
    pub async fn caller(&self, headers: &HeaderMap) -> Result<Caller, Fault> {
        self.0.caller_in(headers, None).await
    }

    /// The same, but also accepts API keys: then `caller.key` is the id of the key.
    pub async fn caller_or_key(&self, headers: &HeaderMap) -> Result<Caller, Fault> {
        let caller = self.0.caller_or_key(headers).await?;
        if caller.key.is_some() { Ok(caller) } else { self.0.caller_in(headers, None).await }
    }

    /// Records usage. Returns after it is stored, with whether its key is new: the same key of the
    /// same owner counts once. If this fails, record it again with the same key.
    pub async fn record(&self, usage: Usage) -> Result<bool, Fault> {
        self.0.engine.recorder.record(usage, self.0.engine.now()).await
    }

    /// Usage of `metric` by `owner` since the hour of `since`, in milliseconds since the epoch.
    pub async fn used(&self, owner: &str, metric: &str, since: i64) -> Result<i64, Fault> {
        Ok(self.0.engine.store.used(owner, metric, since).await?)
    }

    /// The remainder of `limit` since then, or a 402 response if nothing is left. Concurrent usage
    /// is not seen, so parallel requests can exceed the limit slightly.
    pub async fn within(&self, limit: i64, owner: &str, metric: &str, since: i64) -> Result<i64, Fault> {
        left(metric, self.used(owner, metric, since).await?, limit).map_err(|why| Fault::new(402, why))
    }
}

/// The same, with custom routes next to those of `app.yaml`. They are public by default: call
/// `Server::caller` first in each one that should not be.
pub fn main_with(app: App, routes: impl FnOnce(Server) -> Router) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args.as_slice() {
        [] | ["serve"] => serve(app, routes, true),
        ["answer"] => serve(app, routes, false),
        ["check"] => app.check().map(|spec| println!("app.yaml is valid: {} flows", spec.flows.len())).map_err(told),
        ["types", file @ ..] => app.check().map_err(told).and_then(|spec| write(file, schema::typescript(&spec))),
        ["openapi", file @ ..] => {
            app.check().map_err(told).and_then(|spec| write(file, format!("{:#}\n", schema::openapi(&spec))))
        }
        _ => Err("usage: [serve | answer | check | types [file] | openapi [file]]".to_owned()),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn told(problems: Vec<String>) -> String {
    format!("app.yaml is invalid:\n  {}", problems.join("\n  "))
}

/// Writes `text` to the given file if it changed, or prints it.
fn write(file: &[&str], text: String) -> Outcome<()> {
    let Some(file) = file.first() else {
        print!("{text}");
        return Ok(());
    };
    if std::fs::read_to_string(file).is_ok_and(|was| was == text) {
        return Ok(());
    }
    std::fs::write(file, text).map_err(|error| format!("{file}: {error}"))
}

fn address_in(name: &str, text: &str) -> Outcome<SocketAddr> {
    text.parse().map_err(|_| format!("{name}: `{text}` is not an address such as 0.0.0.0:8080"))
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn serve(mut app: App, routes: impl FnOnce(Server) -> Router, works: bool) -> Outcome<()> {
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let logs = logs::start(&app.name())?;
        let address = var("BIND_ADDRESS").unwrap_or_else(|| "127.0.0.1:8080".to_owned());
        let address = address_in("BIND_ADDRESS", &address)?;
        if !works && !var("DATABASE_URL").is_some_and(|url| url.starts_with("postgres")) {
            return Err(
                "`answer` needs another process that runs `serve` on the same PostgreSQL: set DATABASE_URL".to_owned()
            );
        }
        let (store, file) = store().await?;
        let key = token_key(address, &store).await?;
        if app.mailer.is_none() {
            app.mailer = smtp::from_env()?;
        }
        let signer = Signer::new(&key);
        let url = app_url()?;
        let sign_ins =
            url.as_deref().map(|url| SignIns::new(&app, url, client_of)).transpose()?.flatten().map(Arc::new);
        let (app, links) = with_letters(app, &signer, url);
        let hooks = app.hooks.clone();
        let engine = Engine::new(app, store).map_err(told)?;
        engine.works.store(works, Ordering::SeqCst);
        let auth = Arc::new(Auth::new(Arc::clone(&engine), signer, links));
        if let Some(admin) = var("APP_ADMIN") {
            let (email, password) = admin.split_once(':').ok_or("APP_ADMIN must have the form `email:password`")?;
            auth.ensure_admin(email, password).await.map_err(|fault| format!("APP_ADMIN: {}", fault.message))?;
        }
        let own = routes(Server(Arc::clone(&auth)));
        let router = http::router(Arc::clone(&engine), auth, sign_ins, hooks, own);
        let listener = tokio::net::TcpListener::bind(address).await.map_err(|error| format!("{address}: {error}"))?;
        tracing::info!("listening on http://{address}");
        if let Some(address) = var("METRICS_ADDRESS") {
            let address = address_in("METRICS_ADDRESS", &address)?;
            let listener =
                tokio::net::TcpListener::bind(address).await.map_err(|error| format!("{address}: {error}"))?;
            tracing::info!("metrics on http://{address}/metrics");
            tokio::spawn(axum::serve(listener, requests::metrics(Arc::clone(&engine))).into_future());
        }
        if works {
            tokio::spawn(look_after(Arc::clone(&engine), file.clone()));
        }
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let serving = tokio::spawn(async move {
            let ending = async {
                let _ = stopped.await;
            };
            axum::serve(listener, router).with_graceful_shutdown(ending).await
        });
        told_to_stop().await;
        let _ = stop.send(());
        engine.lives.stop();
        // An interrupted call is retried with the same key by another process.
        let last = async {
            let _ = serving.await;
            engine.quiet().await;
        };
        let _ = tokio::time::timeout(LAST_WORDS, last).await;
        logs.end();
        file.map_or(Ok(()), |file| file.save())
    })
}

/// `app` with its letters, and whether it can send them. That requires a mailer and `APP_URL`.
fn with_letters(app: App, signer: &Signer, url: Option<String>) -> (App, bool) {
    let Some(url) = url else {
        if app.mailer.is_some() {
            tracing::warn!("APP_URL is not set: mail for password resets, confirmation and invitations is off");
        }
        return (app, false);
    };
    let (words, able) = (app.words(), app.mailer.is_some());
    // Added even if this process cannot send mail, so that runs left by another process are retried
    // and fail like other mail.
    (letters::with(app, Letters { signer: signer.clone(), url, words }), able)
}

/// The address of the web app, without a `/` at the end.
fn app_url() -> Outcome<Option<String>> {
    let Some(url) = var("APP_URL") else {
        return Ok(None);
    };
    let url = url.trim_end_matches('/').to_owned();
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(format!("APP_URL: `{url}` is not the address of the web app, such as https://app.example.com"));
    }
    Ok(Some(url))
}

/// The client id and secret of a provider from the environment.
fn client_of(sso: &Sso) -> Outcome<Option<(String, String)>> {
    let name = sso.name.to_uppercase().replace('-', "_");
    let (id, secret) = (format!("SSO_{name}_ID"), format!("SSO_{name}_SECRET"));
    match (var(&id), var(&secret)) {
        (Some(id), Some(secret)) => Ok(Some((id, secret))),
        (None, None) => Ok(None),
        _ => Err(format!("set both {id} and {secret}, or neither")),
    }
}

/// Periodically looks for due runs and saves the data file.
async fn look_after(engine: Arc<Engine>, file: Option<Kept>) {
    loop {
        tokio::time::sleep(SWEEP).await;
        if let Err(fault) = engine.sweep().await {
            tracing::error!(error = fault.message, "due runs could not be processed");
        }
        if let Some(Err(error)) = file.as_ref().map(Kept::save) {
            tracing::error!(error, "the data file was not written");
        }
    }
}

/// A file with the in-memory data, for development. It can be up to one second behind, and only one
/// process can use it.
#[derive(Clone)]
struct Kept {
    path: PathBuf,
    memory: Arc<Memory>,
}

impl Kept {
    fn open(path: &str) -> Outcome<Self> {
        let memory = match std::fs::read_to_string(path) {
            Ok(text) => Memory::of(&text).map_err(|error| format!("{path}: {error}"))?,
            Err(error) if error.kind() == ErrorKind::NotFound => Memory::default(),
            Err(error) => return Err(format!("{path}: {error}")),
        };
        Ok(Self { path: path.into(), memory: Arc::new(memory) })
    }

    fn save(&self) -> Outcome<()> {
        let Some(text) = self.memory.told().map_err(|error| error.to_string())? else {
            return Ok(());
        };
        let new = self.path.with_extension("new");
        let dir = self.path.parent().map_or(Ok(()), std::fs::create_dir_all);
        let written = dir.and_then(|()| std::fs::write(&new, text));
        let written = written.and_then(|()| std::fs::rename(&new, &self.path));
        written.map_err(|error| format!("{}: {error}", self.path.display()))
    }
}

/// The store configured by `DATABASE_URL`.
async fn store() -> Outcome<(Arc<dyn Store>, Option<Kept>)> {
    let Some(url) = var("DATABASE_URL") else {
        tracing::warn!("DATABASE_URL is not set: data is kept in memory and lost when the server stops");
        return Ok((Arc::new(Memory::default()), None));
    };
    if let Some(path) = url.strip_prefix("file:") {
        let file = Kept::open(path)?;
        return Ok((Arc::clone(&file.memory) as Arc<dyn Store>, Some(file)));
    }
    let connections = match var("DATABASE_CONNECTIONS") {
        Some(count) => count.parse().ok().filter(|count| *count > 0).ok_or("DATABASE_CONNECTIONS is not a number")?,
        None => postgres::CONNECTIONS,
    };
    let store = Postgres::connect(&url, connections).await.map_err(|error| format!("DATABASE_URL: {error}"))?;
    Ok((Arc::new(store), None))
}

/// The key for signing tokens. On localhost, one is generated and saved in the store.
async fn token_key(address: SocketAddr, store: &Arc<dyn Store>) -> Outcome<Vec<u8>> {
    match var("APP_TOKEN_KEY") {
        Some(key) if key.len() < SHORTEST_KEY => {
            Err(format!("APP_TOKEN_KEY is shorter than {SHORTEST_KEY}; generate one with `openssl rand -hex 32`"))
        }
        Some(key) => Ok(key.into_bytes()),
        None if address.ip().is_loopback() => made_up_key(store).await.map_err(|error| error.to_string()),
        None => {
            Err("APP_TOKEN_KEY is required unless the server listens on localhost; generate one with `openssl rand -hex 32`"
                .to_owned())
        }
    }
}

async fn made_up_key(store: &Arc<dyn Store>) -> Result<Vec<u8>, StoreError> {
    let at = Key::new("_dev", "token key");
    loop {
        let mut tx = Tx::new(Arc::clone(store), 0);
        if let Some(key) = tx.get(&at).await?.body.as_ref().and_then(serde_json::Value::as_str) {
            return Ok(key.as_bytes().to_vec());
        }
        let mut key = [0_u8; SHORTEST_KEY];
        getrandom::fill(&mut key).map_err(|error| StoreError::Failed(error.to_string()))?;
        tx.put(at.clone(), "", Some(base64url(&key).into()), None).await?;
        // Read again: another process may have been first.
        tx.commit().await?;
    }
}

async fn told_to_stop() {
    let interrupted = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminated) = signal(SignalKind::terminate()) {
            tokio::select! {
                () = interrupted => {}
                _ = terminated.recv() => {}
            }
            return;
        }
    }
    interrupted.await;
}

/// 32 random bytes.
fn random() -> Outcome<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(base64url(&bytes))
}

/// The SHA-256 of `text`.
fn digest(text: &str) -> String {
    base64url(&Sha256::digest(text.as_bytes()))
}

fn base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}
