//! Tests for flows, in memory and (with TEST_DATABASE_URL) on PostgreSQL.

mod common;

use common::{Bank, shop};
use flow::{Answer, Client, Signal, Tester, json};

struct Shop {
    tester: Tester,
    bank: Bank,
    customer: Client,
    clerk: Client,
    item: String,
}

/// A shop with an item with this `stock`, on each available store.
async fn shops(stock: i64) -> Vec<Shop> {
    let bank = Bank::default();
    let mut testers = vec![(Tester::new(shop(&bank)), bank)];
    if let Ok(url) = std::env::var("TEST_DATABASE_URL") {
        let bank = Bank::default();
        testers.push((Tester::over(shop(&bank), &url).await, bank));
    }
    let mut shops = Vec::new();
    for (tester, bank) in testers {
        let (customer, clerk) = (tester.customer().await, tester.someone("clerk").await);
        let item = clerk.post("/item", json!({"name": "tea", "stock": stock})).await;
        assert_eq!(item.status, 201, "{item:?}");
        let item = item.body["id"].as_str().unwrap().to_owned();
        shops.push(Shop { tester, bank, customer, clerk, item });
    }
    shops
}

impl Shop {
    async fn buy(&self, count: i64, card: &str) -> Answer {
        self.customer.post("/buy", json!({"item": self.item, "count": count, "card": card})).await
    }

    async fn stock(&self) -> i64 {
        self.customer.get(&format!("/item/{}", self.item)).await.body["stock"].as_i64().unwrap()
    }

    async fn state(&self, order: &str) -> String {
        let order = self.customer.get(&format!("/order/{order}")).await;
        order.body["state"].as_str().unwrap_or("none").to_owned()
    }

    async fn paid(&self, bought: &Answer, outcome: &str) {
        let payment = bought.body["steps"]["pay"]["out"]["payment"].as_str().unwrap();
        self.tester.signal(Signal::new("payment.confirmed", payment).to(outcome)).await;
    }
}

#[tokio::test]
async fn paid_orders_are_shipped() {
    for shop in shops(10).await {
        let bought = shop.buy(3, "good").await;
        assert_eq!((bought.status, bought.state()), (202, "waiting"), "{bought:?}");
        assert_eq!(shop.stock().await, 7);
        // Others only see the output fields in `shows`.
        assert_eq!(bought.body["steps"]["reserve"]["out"], json!({"left": 7}));
        shop.paid(&bought, "ok").await;
        assert_eq!(shop.state(bought.about()).await, "shipped");
        // A repeated signal has no effect.
        shop.paid(&bought, "ok").await;
        assert_eq!(shop.bank.calls("pay:"), (1, 1));
        assert_eq!(shop.stock().await, 7);
    }
}

#[tokio::test]
async fn refusals_discard_writes_and_return_the_reason() {
    for shop in shops(2).await {
        let bought = shop.buy(3, "good").await;
        assert_eq!((bought.status, bought.state(), bought.error()), (422, "failed", "out of stock"));
        assert_eq!(shop.stock().await, 2);
        assert_eq!(shop.state(bought.about()).await, "none");
        assert_eq!(shop.bank.calls("pay:"), (0, 0));
    }
}

#[tokio::test]
async fn calls_are_retried_with_the_same_key() {
    for shop in shops(10).await {
        let bought = shop.buy(1, "flaky").await;
        assert_eq!(bought.state(), "waiting", "{bought:?}");
        assert_eq!(shop.bank.calls("pay:"), (1, 3), "one key, three attempts");
    }
}

#[tokio::test]
async fn earlier_steps_are_undone_after_a_failure() {
    for shop in shops(10).await {
        for (card, error) in
            [("stolen", "the card is stolen"), ("dead", "something went wrong"), ("panics", "something went wrong")]
        {
            let bought = shop.buy(4, card).await;
            assert_eq!((bought.state(), bought.error()), ("failed", error), "{card}");
            assert_eq!(shop.stock().await, 10, "{card}");
            assert_eq!(shop.state(bought.about()).await, "cancelled", "{card}");
        }
        let bought = shop.buy(4, "writes").await;
        assert!(bought.error().contains("cannot write"), "{bought:?}");
        // Paid, then declined: the payment is refunded as well.
        let bought = shop.buy(4, "good").await;
        shop.paid(&bought, "declined").await;
        assert_eq!(shop.state(bought.about()).await, "cancelled");
        assert_eq!(shop.bank.calls("unpay:"), (1, 1));
        assert_eq!(shop.stock().await, 10);
    }
}

#[tokio::test]
async fn payments_with_unknown_result_are_marked_stuck() {
    for shop in shops(10).await {
        let bought = shop.buy(1, "dead").await;
        let admin = shop.tester.admin().await;
        let run = bought.body["id"].as_str().unwrap();
        let mut after = 0;
        let stuck = loop {
            let events = admin.get(&format!("/events?limit=200&after={after}")).await;
            let items = events.body["items"].as_array().unwrap().clone();
            let found = items.iter().any(|event| event["name"] == "run.stuck" && event["id"] == run);
            if found || items.is_empty() {
                break found;
            }
            after = items.last().unwrap()["seq"].as_i64().unwrap();
        };
        assert!(stuck, "the payment with an unknown result was not reported");
    }
}

#[tokio::test]
async fn expired_waits_fail_and_undo_the_run() {
    for shop in shops(10).await {
        let bought = shop.buy(2, "good").await;
        shop.tester.later("4d").await;
        let run = shop.customer.get(&format!("/runs/{}", bought.body["id"].as_str().unwrap())).await;
        assert_eq!((run.state(), run.error()), ("failed", "`paid` timed out"));
        assert_eq!(shop.stock().await, 10);
        // Too late, so it has no effect.
        shop.paid(&bought, "ok").await;
        assert_eq!(shop.state(bought.about()).await, "cancelled");
    }
}

#[tokio::test]
async fn signals_can_arrive_before_the_wait() {
    for shop in shops(10).await {
        // A real payment service can send the signal before the run waits for it.
        let code = format!("parcel-{}", shop.item);
        shop.tester.signal(Signal::new("parcel.ready", &code).with(json!({"shelf": 4}))).await;
        let collected = shop.customer.post("/collect", json!({"code": code})).await;
        assert_eq!((collected.status, collected.state()), (200, "done"));
        assert_eq!(collected.body["steps"]["ready"]["out"], json!({"shelf": 4}));
        // It was for that run only, not for others with the same parcel.
        let again = shop.customer.post("/collect", json!({"code": code})).await;
        assert_eq!(
            (again.state(), again.error()),
            ("failed", "another run already waits for the reference of `ready`")
        );
    }
}

#[tokio::test]
async fn the_same_idempotency_key_starts_one_run() {
    for shop in shops(10).await {
        let body = json!({"item": shop.item, "count": 1});
        let sends = (0..8).map(|_| shop.customer.send("POST", "/buy", &body, Some("k1")));
        let answers = futures_util::future::join_all(sends).await;
        let first = answers[0].body["id"].as_str().unwrap();
        assert!(answers.iter().all(|answer| answer.body["id"] == first), "{answers:?}");
        assert_eq!(shop.stock().await, 9);
        let other = shop.customer.send("POST", "/buy", json!({"item": shop.item, "count": 2}), Some("k1")).await;
        assert_eq!(other.status, 409);
        // Keys are scoped to the caller.
        let other = shop.tester.customer().await.send("POST", "/buy", &body, Some("k1")).await;
        assert_ne!(other.body["id"], first);
    }
}

#[tokio::test]
async fn concurrent_orders_keep_the_stock_correct() {
    for shop in shops(5).await {
        let bought = futures_util::future::join_all((0..20).map(|_| shop.buy(1, "good"))).await;
        let sold = bought.iter().filter(|one| one.state() == "waiting").count();
        assert_eq!((sold, shop.stock().await), (5, 0));
        let counted = futures_util::future::join_all((0..30).map(|_| shop.customer.post("/count", json!({})))).await;
        assert!(counted.iter().all(|one| one.status == 200), "{counted:?}");
    }
}

#[tokio::test]
async fn changes_to_read_documents_prevent_the_commit() {
    for shop in shops(1).await {
        for day in 0..40 {
            let leave = async |who: &str| shop.customer.post(&format!("/leave/{day}/{who}"), json!({})).await.status;
            let (ann, bob) = futures_util::future::join(leave("ann"), leave("bob")).await;
            assert_eq!((ann.min(bob), ann.max(bob)), (200, 422), "day {day}");
        }
    }
}

#[tokio::test]
async fn only_the_asked_role_can_answer() {
    for shop in shops(100).await {
        let small = shop.buy(2, "good").await;
        shop.paid(&small, "ok").await;
        let refund = shop.customer.post(&format!("/order/{}/refund", small.about()), json!({})).await;
        assert_eq!((refund.status, refund.state()), (200, "done"));
        assert_eq!(shop.state(small.about()).await, "refunded");

        let large = shop.buy(8, "good").await;
        shop.paid(&large, "ok").await;
        let refund = shop.customer.post(&format!("/order/{}/refund", large.about()), json!({})).await;
        assert_eq!(refund.state(), "waiting");
        let answer = format!("/runs/{}/review", refund.body["id"].as_str().unwrap());
        assert_eq!(shop.customer.post(&answer, json!({"outcome": "approve"})).await.status, 403);
        assert_eq!(shop.clerk.post(&answer, json!({"outcome": "maybe"})).await.status, 400);
        let tasks = shop.clerk.get("/tasks").await;
        let asked = |tasks: &Answer| {
            tasks.body["items"].as_array().unwrap().iter().any(|task| task["run"] == refund.body["id"])
        };
        assert!(asked(&tasks), "{tasks:?}");
        assert!(!asked(&shop.customer.get("/tasks").await));
        assert_eq!(shop.clerk.post(&answer, json!({"outcome": "approve"})).await.state(), "done");
        assert_eq!(shop.state(large.about()).await, "refunded");
        assert_eq!(shop.clerk.post(&answer, json!({"outcome": "reject"})).await.status, 409);
        assert!(!asked(&shop.clerk.get("/tasks").await));

        let slow = shop.customer.post(&format!("/order/{}/refund", large.about()), json!({})).await;
        assert_eq!(slow.state(), "waiting");
        shop.tester.later("3d").await;
        assert_eq!(shop.state(large.about()).await, "kept: timeout");
    }
}

#[tokio::test]
async fn events_start_flows_once_and_loops_end() {
    for shop in shops(1).await {
        let note = shop.customer.post("/note", json!({"title": "hello"})).await;
        let id = note.body["id"].as_str().unwrap();
        assert_eq!(shop.state(&format!("of-{id}")).await, "welcome");
        let history = shop.customer.get(&format!("/order/of-{id}/history")).await;
        assert_eq!(history.body["items"].as_array().unwrap().len(), 1, "{history:?}");
        // Each mail creates another one, an endless loop.
        assert_eq!(shop.customer.post("/chain", json!({})).await.status, 200);
        let mails = shop.customer.get("/mail").await;
        assert_eq!(mails.body["items"].as_array().unwrap().len(), 17, "the first and one for each event after");
    }
}

#[tokio::test]
async fn periodic_flows_run_once_per_period() {
    let shop = shops(1).await.remove(0);
    let admin = shop.tester.admin().await;
    shop.tester.later("1h").await;
    shop.tester.later("1h").await;
    let totals = admin.get("/total?limit=200").await;
    let tidied =
        totals.body["items"].as_array().unwrap().iter().filter(|one| one["id"].as_str().unwrap().starts_with("tidy-"));
    assert_eq!(tidied.count(), 2, "{totals:?}");
}
