//! What organizations use is counted once, added up and limited.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use flow::{Cx, Result, Tester, Usage, broken, json};
use futures_util::future::join_all;

#[path = "common/billing.rs"]
mod billing;

use billing::{MeterEvent, meter};

const HOUR: i64 = 3_600_000;

fn asked(cx: &Cx) -> Result<i64> {
    Ok(cx.input::<HashMap<String, i64>>()?["tokens"])
}

async fn open(app: flow::App) -> Tester {
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => Tester::over(app, &url).await,
        Err(_) => Tester::new(app),
    }
}

async fn tester() -> Tester {
    open(flow::App::new("name: p\nroles: [user]\n")).await
}

#[tokio::test]
async fn a_key_counts_once_for_its_owner_however_often_it_is_recorded() {
    let tester = tester().await;
    let once = Usage::new("acme", "tokens", 5, "request 1");
    assert!(tester.record(once.clone()).await);
    assert!(!tester.record(once.clone()).await);
    // Not even with another amount, or after it was added up.
    tester.later("1h").await;
    assert!(!tester.record(Usage { amount: 7, ..once.clone() }).await);
    assert!(tester.record(Usage { owner: "other".to_owned(), ..once }).await);
    assert_eq!(tester.used("acme", "tokens", 0).await, 5);
    assert_eq!((tester.used("other", "tokens", 0).await, tester.used("acme", "mails", 0).await), (5, 0));
}

#[tokio::test]
async fn many_at_once_are_all_counted_while_they_are_added_up() {
    let tester = tester().await;
    // Each key twice, in the same write or not.
    let all = (0..600).map(|nth| tester.record(Usage::new("acme", "tokens", 3, &format!("r{}", nth % 300))));
    let (new, ()) = tokio::join!(join_all(all), async {
        for _ in 0..5 {
            tester.later("1s").await;
        }
    });
    assert_eq!(new.into_iter().filter(|new| *new).count(), 300);
    assert_eq!(tester.used("acme", "tokens", 0).await, 900);
    tester.later("1s").await;
    assert_eq!(tester.used("acme", "tokens", 0).await, 900);
}

#[tokio::test]
async fn what_comes_late_counts_for_the_hour_it_was_in() {
    let tester = tester().await;
    let at = |hour: i64, key: &str| Usage::new("acme", "tokens", 10, key).at(hour * HOUR + 5);
    tester.record(at(100, "a")).await;
    tester.record(at(102, "b")).await;
    tester.later("1h").await;
    let since = async |hour: i64| tester.used("acme", "tokens", hour * HOUR + 7).await;
    assert_eq!((since(100).await, since(101).await), (20, 10));
    tester.record(at(100, "c")).await;
    assert_eq!((since(100).await, since(101).await), (30, 10));
    tester.later("1h").await;
    assert_eq!((since(100).await, since(101).await, since(103).await), (30, 10, 0));
}

#[tokio::test]
async fn a_retry_is_not_counted_again_and_who_used_up_the_limit_is_refused() {
    let tries = Arc::new(AtomicU32::new(0));
    let answers = move |cx: &Cx| {
        // The first try fails after the model answered.
        if tries.fetch_add(1, Ordering::SeqCst) == 0 { Err(broken("the line was cut")) } else { asked(cx) }
    };
    let tester = open(meter(answers, |_| async { Ok(()) })).await;
    let ann = tester.org().await;
    // Else what they use is tried to be billed again and again.
    ann.post("/setup", json!({})).await;
    let ask = async |tokens: i64| ann.post("/ask", json!({"tokens": tokens})).await;
    ask(999).await;
    tester.later("1m").await;
    assert_eq!(tester.used(ann.org(), "tokens", 0).await, 999);
    // There is one left, and what it takes more is known only afterwards.
    ask(50).await;
    assert_eq!(tester.used(ann.org(), "tokens", 0).await, 1_049);
    let refused = ask(1).await;
    assert_eq!((refused.status, refused.error()), (422, "the limit of 1000 tokens is used up"));
    // Another organization has its own.
    assert_eq!(tester.org().await.post("/ask", json!({"tokens": 1})).await.status, 202);
}

#[tokio::test]
async fn a_step_records_a_metric_once_and_only_outside_the_transaction() {
    let yaml =
        "name: p\nroles: [user]\nflows:\n  twice: {on: POST /twice, as: user, steps: {a: {call: true, retry: 0}}}
  inside: {on: POST /inside, as: user, steps: {a: }}\n";
    let app = flow::App::new(yaml)
        .on("twice.a", |cx: Cx| async move {
            cx.record("tokens", 1).await?;
            cx.record("mails", 1).await?;
            cx.record("tokens", 1).await?;
            Ok(flow::Reply::done())
        })
        .on("inside.a", |cx: Cx| async move {
            cx.record("tokens", 1).await?;
            Ok(flow::Reply::done())
        });
    let tester = open(app).await;
    let ann = tester.customer().await;
    for path in ["/twice", "/inside"] {
        assert_eq!(ann.post(path, json!({})).await.state(), "failed", "{path}");
    }
    assert_eq!((tester.used(&ann.id, "tokens", 0).await, tester.used(&ann.id, "mails", 0).await), (1, 1));
}

#[tokio::test]
async fn more_hours_than_are_looked_at_at_once_are_billed_as_well() {
    let count = Arc::new(AtomicU32::new(0));
    let stripe = {
        let count = Arc::clone(&count);
        move |event: MeterEvent| {
            count.fetch_add(u32::try_from(event.value).unwrap(), Ordering::SeqCst);
            async { Ok(()) }
        }
    };
    let tester = open(meter(asked, stripe)).await;
    let ann = tester.org().await;
    ann.post("/setup", json!({})).await;
    let hours = billing::AT_ONCE * 2 + 10;
    let all =
        (0..hours).map(|hour| tester.record(Usage::new(ann.org(), "tokens", 1, &hour.to_string()).at(hour * HOUR)));
    join_all(all).await;
    tester.later("10m").await;
    tester.later("10m").await;
    assert_eq!(i64::from(count.load(Ordering::SeqCst)), hours);
}

#[tokio::test]
async fn each_use_is_billed_once_even_if_it_comes_late_or_the_service_fails() {
    let (told, fails) = (Arc::new(Mutex::new(Vec::<MeterEvent>::new())), Arc::new(AtomicU32::new(2)));
    let stripe = {
        let told = Arc::clone(&told);
        move |event: MeterEvent| {
            let (told, fails) = (Arc::clone(&told), Arc::clone(&fails));
            async move {
                let mut told = told.lock().unwrap();
                // It takes the event and the answer is lost; then it knows it by its identifier.
                if !told.iter().any(|one| one.identifier == event.identifier) {
                    told.push(event);
                }
                let failed = fails.load(Ordering::SeqCst) > 0;
                if failed {
                    fails.fetch_sub(1, Ordering::SeqCst);
                }
                if failed { Err(broken("the line was cut")) } else { Ok(()) }
            }
        }
    };
    let tester = open(meter(asked, stripe)).await;
    let ann = tester.org().await;
    assert_eq!(ann.post("/setup", json!({})).await.status, 200);
    let used = |amount, key: &str| Usage::new(ann.org(), "tokens", amount, key).at(100 * HOUR);
    let values = || told.lock().unwrap().iter().map(|event| event.value).collect::<Vec<_>>();
    tester.record(used(10, "a")).await;
    tester.record(used(5, "b")).await;
    tester.later("10m").await;
    tester.later("10m").await;
    assert_eq!(values(), [15]);
    tester.record(used(4, "late")).await;
    tester.later("10m").await;
    tester.later("10m").await;
    tester.later("10m").await;
    assert_eq!(values(), [15, 4]);
    let last = told.lock().unwrap()[1].clone();
    assert_eq!((last.name.as_str(), last.customer.as_str(), last.timestamp), ("tokens", "cus_1", 360_000));
    assert!(last.identifier.len() <= 100, "{}", last.identifier);
}
