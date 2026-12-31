//! An attacker who signed up with the address of someone else and sends requests at the critical
//! moment.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use tokio::sync::Notify;

use super::tester::{Client, Tester};
use crate::app::App;
use crate::store::{Batch, Doc, Event, Key, Listed, Memory, Old, Store, Stored, Told};
use crate::usage::{Usage, UsageHour};

const ANN: &str = "ann@example.com";
const EVES: &str = "a password of Eve";

/// Blocks the nth read of an account until released.
#[derive(Default)]
struct Held {
    memory: Memory,
    nth: AtomicUsize,
    held: Notify,
    go: Notify,
}

impl Store for Held {
    fn get<'a>(&'a self, keys: &'a [Key]) -> Stored<'a, Vec<Doc>> {
        Box::pin(async move {
            let of_account = keys.iter().any(|key| key.kind == "_account");
            let counts = of_account && self.nth.load(Ordering::SeqCst) > 0;
            if counts && self.nth.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.held.notify_one();
                self.go.notified().await;
            }
            self.memory.get(keys).await
        })
    }
    fn commit(&self, batch: Batch) -> Stored<'_, bool> {
        self.memory.commit(batch)
    }
    fn list<'a>(&'a self, of: Listed<'a>) -> Stored<'a, Vec<(String, Doc)>> {
        self.memory.list(of)
    }
    fn due(&self, now: i64, limit: i64) -> Stored<'_, Vec<String>> {
        self.memory.due(now, limit)
    }
    fn events(&self, told: Told) -> Stored<'_, Vec<Event>> {
        self.memory.events(told)
    }
    fn remove<'a>(&'a self, old: Old<'a>) -> Stored<'a, i64> {
        self.memory.remove(old)
    }
    fn record(&self, usages: Vec<Usage>) -> Stored<'_, Vec<bool>> {
        self.memory.record(usages)
    }
    fn add_up(&self, now: i64, limit: i64) -> Stored<'_, i64> {
        self.memory.add_up(now, limit)
    }
    fn used<'a>(&'a self, owner: &'a str, metric: &'a str, since: i64) -> Stored<'a, i64> {
        self.memory.used(owner, metric, since)
    }
    fn hours(&self, changed: i64, limit: i64) -> Stored<'_, Vec<UsageHour>> {
        self.memory.hours(changed, limit)
    }
}

/// The response to Eve's request to `path` when Ann resets the password of the account during it.
async fn answered_across_a_reset(yaml: &str, path: &str, body: Value) -> u16 {
    let store = Arc::new(Held::default());
    let tester = Tester::with(App::new(yaml), Arc::<Held>::clone(&store));
    let anyone = tester.customer().await;
    let signed_up = anyone.post("/signup", json!({"email": ANN, "password": EVES})).await;
    let mut eve = anyone.with(&signed_up);
    if yaml.contains("orgs") {
        eve.post("/me/confirm", json!({"token": tester.link(ANN, "confirm").unwrap()})).await;
        let org = eve.post("/orgs", json!({"name": "Acme"})).await;
        eve = eve.within(org.body["id"].as_str().unwrap());
    }
    anyone.post("/password/forgot", json!({"email": ANN})).await;
    let link = json!({"token": tester.link(ANN, "reset").unwrap(), "password": "a password of Ann"});
    let path = path.replace("{org}", eve.org());
    // The first read sees Eve signed in. Ann resets the password before the second.
    store.nth.store(2, Ordering::SeqCst);
    let mut asks = pin!(eve.asked("POST", &path, &body, None));
    let over = tokio::select! {
        () = store.held.notified() => None,
        // The account was not read a second time.
        answer = &mut asks => Some(answer),
    };
    store.nth.store(0, Ordering::SeqCst);
    let reset = anyone.asked("POST", "/password/reset", &link, None).await.status();
    assert_eq!(reset, 200, "{path}");
    store.go.notify_one();
    let answer = match over {
        Some(answer) => answer,
        None => asks.await,
    };
    signs_in(&anyone, "a password of Ann").await;
    answer.status().as_u16()
}

async fn signs_in(anyone: &Client, password: &str) {
    let answer = anyone.post("/login", json!({"email": ANN, "password": password})).await;
    assert_eq!(answer.status, 200, "{answer:?}");
}

#[tokio::test]
async fn concurrent_password_reset_revokes_everything() {
    const ALONE: &str = "name: p\nroles: [user]\n";
    const ORGS: &str = "name: p\nroles: [user]\norgs: [owner, member]\n";
    let password = json!({"old": EVES, "new": "another of Eve"});
    for (yaml, path, body) in [
        (ALONE, "/password", password),
        (ALONE, "/api-keys", json!({"name": "later"})),
        (ORGS, "/orgs", json!({"name": "later"})),
        (ORGS, "/orgs/{org}/api-keys", json!({"name": "later", "grade": "owner"})),
        (ORGS, "/orgs/{org}/invites", json!({"grade": "owner"})),
        (ORGS, "/join", json!({"code": "any"})),
    ] {
        assert_eq!(answered_across_a_reset(yaml, path, body).await, 401, "{path}");
    }
}
