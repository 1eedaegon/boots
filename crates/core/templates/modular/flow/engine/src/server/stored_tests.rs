//! What version 0.2.1 kept, with runs that wait, goes on in this one.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use super::auth::{ACCOUNTS, Account};
use super::tester::{Client, Tester};
use crate::app::Signal;
use crate::run::RUNS;
use crate::store::{Key, Listed, Memory, Store};

#[path = "../../tests/common/mod.rs"]
#[allow(dead_code, reason = "not all of it is looked at here")]
mod shop;

const STORED: &str = include_str!("../../tests/stored-0.2.1.json");

async fn run_of(store: &Memory, flow: &str) -> (String, Value) {
    let runs = store.list(Listed { kind: RUNS, limit: 100, ..Listed::default() }).await.unwrap();
    let run = runs.into_iter().find(|(_, doc)| doc.body.as_ref().unwrap()["flow"] == flow);
    run.map(|(id, doc)| (id, doc.body.unwrap())).unwrap()
}

/// The person who started `run`, signed in again.
async fn starter(tester: &Tester, store: &Memory, run: &Value) -> Client {
    let id = run["by"].as_str().unwrap();
    let doc = store.get(&[Key::new(ACCOUNTS, id)]).await.unwrap().remove(0);
    tester.signed_in(id, &Account::read(&doc).unwrap())
}

#[tokio::test]
async fn runs_of_the_version_before_go_on_to_their_end() {
    let store = Arc::new(Memory::of(STORED).unwrap());
    let tester = Tester::with(shop::shop(&shop::Bank::default()), Arc::<Memory>::clone(&store));
    let (bought, buy) = run_of(&store, "buy").await;
    // As if no time went by since.
    let since = buy["started_at"].as_i64().unwrap() - tester.engine.now();
    tester.engine.ahead.store(since + 1_000, Ordering::SeqCst);
    let ann = starter(&tester, &store, &buy).await;

    tester.signal(Signal::new("payment.confirmed", &format!("pay-{bought}")).to("ok")).await;
    assert_eq!(ann.get(&format!("/runs/{bought}")).await.state(), "done");
    assert_eq!(ann.get(&format!("/order/{bought}")).await.body["state"], "shipped");

    let (raised, raise) = run_of(&store, "raise").await;
    let (clerk, other) = (starter(&tester, &store, &raise).await, tester.someone("clerk").await);
    assert_eq!(other.get("/tasks").await.body["items"][0]["run"], json!(raised));
    assert_eq!(other.post(&format!("/runs/{raised}/approve"), json!({})).await.status, 202);
    assert_eq!(clerk.post(&format!("/runs/{raised}/confirm"), json!({})).await.state(), "done");

    let (counted, _) = run_of(&store, "count").await;
    let again = ann.send("POST", "/count", json!({}), Some("once")).await;
    assert_eq!(again.body["id"], json!(counted), "the key still stands for the run it started");
}

#[tokio::test]
async fn an_app_without_organizations_keeps_the_same_as_before() {
    let (before, now) = (Memory::of(STORED).unwrap(), Arc::new(Memory::default()));
    let tester = Tester::with(shop::shop(&shop::Bank::default()), Arc::<Memory>::clone(&now));
    tester.someone("clerk").await.post("/raise", json!({})).await;
    let fields = |run: Value| run.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(fields(run_of(&now, "raise").await.1), fields(run_of(&before, "raise").await.1));
}

#[tokio::test]
async fn what_was_written_before_it_was_dated_counts_from_now_on() {
    let store = Memory::of(STORED).unwrap();
    let (_, run) = run_of(&store, "buy").await;
    let key = Key::new(ACCOUNTS, run["by"].as_str().unwrap());
    let doc = store.get(&[key]).await.unwrap().remove(0);
    assert!(doc.at > run["started_at"].as_i64().unwrap(), "{doc:?}");
}
