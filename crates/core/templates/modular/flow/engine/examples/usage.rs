//! Measures how fast usage is recorded for one organization, and checks that the total is
//! right after the server is killed and everything is sent again:
//!
//! ```sh
//! DATABASE_URL=postgres://... cargo run --release -p flow --example usage --features load
//! ```
//!
//! It takes about 40 seconds, ends with an error if something is not as it should be, and
//! leaves its records in the database.

use std::process::{Child, Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::Path;
use axum::routing::{get, post};
use flow::{App, Server, Usage};

const ADDRESS: &str = "127.0.0.1:18099";
const EACH: Duration = Duration::from_secs(8);
const KILLED_AFTER: Duration = Duration::from_secs(3);

type Outcome<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("serve") {
        return flow::main_with(App::new("name: load\nroles: [user]\n"), routes);
    }
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    match runtime.block_on(measure()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Without signing in, so only for this machine.
fn routes(server: Server) -> axum::Router {
    let reads = server.clone();
    let record = move |Path((owner, key)): Path<(String, String)>| async move {
        server.record(Usage::new(&owner, "tokens", 7, &key)).await.map(|new| new.to_string())
    };
    let used = move |Path(owner): Path<String>| async move {
        reads.used(&owner, "tokens", 0).await.map(|used| used.to_string())
    };
    axum::Router::new().route("/load/{owner}/{key}", post(record)).route("/load/{owner}", get(used))
}

struct Serving(Child);

impl Serving {
    async fn start() -> Outcome<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        let serving = Self(command.arg("serve").env("BIND_ADDRESS", ADDRESS).spawn()?);
        for _ in 0..100 {
            if reqwest::get(format!("http://{ADDRESS}/health")).await.is_ok_and(|answer| answer.status().is_success()) {
                return Ok(serving);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err("the server does not answer".into())
    }

    /// As a crash would: SIGKILL, with requests under way.
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Whether it was recorded, and new; an error if it may be either.
async fn record(client: &reqwest::Client, owner: &str, key: u64) -> Outcome<bool> {
    let answer = client.post(format!("http://{ADDRESS}/load/{owner}/{key}")).send().await?.error_for_status()?;
    Ok(answer.text().await? == "true")
}

async fn used(owner: &str) -> Outcome<u64> {
    Ok(reqwest::get(format!("http://{ADDRESS}/load/{owner}")).await?.error_for_status()?.text().await?.parse()?)
}

/// Records for `time` with `at_once` requests at a time, and says how long each took.
async fn load(owner: &str, at_once: usize, time: Duration) -> Outcome<Vec<Duration>> {
    let (next, client) = (Arc::new(AtomicU64::new(0)), reqwest::Client::new());
    let until = Instant::now() + time;
    let workers = (0..at_once).map(|_| {
        let (next, client, owner) = (Arc::clone(&next), client.clone(), owner.to_owned());
        tokio::spawn(async move {
            let mut took = Vec::new();
            while Instant::now() < until {
                let since = Instant::now();
                record(&client, &owner, next.fetch_add(1, Ordering::SeqCst)).await?;
                took.push(since.elapsed());
            }
            Outcome::Ok(took)
        })
    });
    let mut all = Vec::new();
    for worker in workers.collect::<Vec<_>>() {
        all.extend(worker.await??);
    }
    all.sort();
    Ok(all)
}

async fn measure() -> Outcome<()> {
    if !std::env::var("DATABASE_URL").is_ok_and(|url| url.starts_with("postgres")) {
        return Err("set DATABASE_URL to a PostgreSQL database to measure with".into());
    }
    let run = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let serving = Serving::start().await?;
    println!("at once   records/s   half within   99% within");
    let mut rates = Vec::new();
    for at_once in [1, 16, 64] {
        let owner = format!("load-{run}-{at_once}");
        let took = load(&owner, at_once, EACH).await?;
        let rate = took.len() as f64 / EACH.as_secs_f64();
        let within = |part: usize| took[(took.len() - 1) * part / 100];
        println!("{at_once:>7}   {rate:>9.0}   {:>11.1?}   {:>10.1?}", within(50), within(99));
        if used(&owner).await? != took.len() as u64 * 7 {
            return Err("the total is not what was recorded".into());
        }
        rates.push(rate);
    }
    if rates[2] < rates[0] {
        return Err("64 at once are slower than one".into());
    }
    killed(serving, &format!("load-{run}-killed")).await
}

/// Kills the server while it records, sends all of it again and looks at the total.
async fn killed(mut serving: Serving, owner: &str) -> Outcome<()> {
    let (next, stop) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
    let answered = Arc::new(Mutex::new(Vec::new()));
    let client = reqwest::Client::new();
    let workers: Vec<_> = (0..64)
        .map(|_| {
            let (next, stop, answered) = (Arc::clone(&next), Arc::clone(&stop), Arc::clone(&answered));
            let (client, owner) = (client.clone(), owner.to_owned());
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    let key = next.fetch_add(1, Ordering::SeqCst);
                    if record(&client, &owner, key).await.is_err() {
                        return;
                    }
                    answered.lock().unwrap().push(key);
                }
            })
        })
        .collect();
    tokio::time::sleep(KILLED_AFTER).await;
    serving.kill();
    stop.store(true, Ordering::SeqCst);
    for worker in workers {
        worker.await?;
    }
    let (sent, answered) = (next.load(Ordering::SeqCst), answered.lock().unwrap().clone());

    let _serving = Serving::start().await?;
    let kept = used(owner).await? / 7;
    println!("killed: {sent} sent, {} answered, {kept} kept", answered.len());
    for key in answered.iter().take(1_000) {
        if record(&client, owner, *key).await? {
            return Err(format!("{key} was answered and not kept").into());
        }
    }
    for part in (0..sent).collect::<Vec<_>>().chunks(64) {
        let again = part.iter().map(|key| record(&client, owner, *key));
        for done in futures_util::future::join_all(again).await {
            done?;
        }
    }
    let total = used(owner).await?;
    println!("sent again: {total} used, {} expected", sent * 7);
    if kept < answered.len() as u64 || total != sent * 7 {
        return Err("the total is not what was sent".into());
    }
    Ok(())
}
