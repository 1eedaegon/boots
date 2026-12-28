//! What flows promise, over memory and (with TEST_DATABASE_URL) over PostgreSQL.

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

/// A shop with an item of which there are `stock`, over each store there is.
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
async fn an_order_is_shipped_once_it_is_paid() {
    for shop in shops(10).await {
        let bought = shop.buy(3, "good").await;
        assert_eq!((bought.status, bought.state()), (202, "waiting"), "{bought:?}");
        assert_eq!(shop.stock().await, 7);
        // Only what the flow shows is told to who may not know the rest.
        assert_eq!(bought.body["steps"]["reserve"]["out"], json!({"left": 7}));
        shop.paid(&bought, "ok").await;
        assert_eq!(shop.state(bought.about()).await, "shipped");
        // Told again, nothing happens again.
        shop.paid(&bought, "ok").await;
        assert_eq!(shop.bank.calls("pay:"), (1, 1));
        assert_eq!(shop.stock().await, 7);
    }
}

#[tokio::test]
async fn a_refusal_keeps_nothing_and_says_why() {
    for shop in shops(2).await {
        let bought = shop.buy(3, "good").await;
        assert_eq!((bought.status, bought.state(), bought.error()), (422, "failed", "out of stock"));
        assert_eq!(shop.stock().await, 2);
        assert_eq!(shop.state(bought.about()).await, "none");
        assert_eq!(shop.bank.calls("pay:"), (0, 0));
    }
}

#[tokio::test]
async fn a_call_is_made_again_under_the_same_key() {
    for shop in shops(10).await {
        let bought = shop.buy(1, "flaky").await;
        assert_eq!(bought.state(), "waiting", "{bought:?}");
        assert_eq!(shop.bank.calls("pay:"), (1, 3), "one key, three attempts");
    }
}

#[tokio::test]
async fn what_was_done_is_undone_when_a_later_step_fails() {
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
        // Paid for, then declined: the payment is taken back as well.
        let bought = shop.buy(4, "good").await;
        shop.paid(&bought, "declined").await;
        assert_eq!(shop.state(bought.about()).await, "cancelled");
        assert_eq!(shop.bank.calls("unpay:"), (1, 1));
        assert_eq!(shop.stock().await, 10);
    }
}

#[tokio::test]
async fn an_unknown_payment_is_left_for_a_person_to_look_at() {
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
        assert!(stuck, "nobody is told of the payment that may have gone through");
    }
}

#[tokio::test]
async fn a_wait_that_nobody_answers_ends_the_run_and_undoes_it() {
    for shop in shops(10).await {
        let bought = shop.buy(2, "good").await;
        shop.tester.later("4d").await;
        let run = shop.customer.get(&format!("/runs/{}", bought.body["id"].as_str().unwrap())).await;
        assert_eq!((run.state(), run.error()), ("failed", "`paid` was not answered in time"));
        assert_eq!(shop.stock().await, 10);
        // Too late: it changes nothing any more.
        shop.paid(&bought, "ok").await;
        assert_eq!(shop.state(bought.about()).await, "cancelled");
    }
}

#[tokio::test]
async fn a_signal_may_come_before_anyone_waits_for_it() {
    for shop in shops(10).await {
        // The payment service of a real app may well be faster than we are.
        let code = format!("parcel-{}", shop.item);
        shop.tester.signal(Signal::new("parcel.ready", &code).with(json!({"shelf": 4}))).await;
        let collected = shop.customer.post("/collect", json!({"code": code})).await;
        assert_eq!((collected.status, collected.state()), (200, "done"));
        assert_eq!(collected.body["steps"]["ready"]["out"], json!({"shelf": 4}));
        // It was for that run, not for each that names the same parcel.
        let again = shop.customer.post("/collect", json!({"code": code})).await;
        assert_eq!((again.state(), again.error()), ("failed", "another run has what `ready` waits by"));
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
        // It is the caller's own: another's key is another key.
        let other = shop.tester.customer().await.send("POST", "/buy", &body, Some("k1")).await;
        assert_ne!(other.body["id"], first);
    }
}

#[tokio::test]
async fn nothing_is_lost_or_sold_twice_when_many_buy_at_once() {
    for shop in shops(5).await {
        let bought = futures_util::future::join_all((0..20).map(|_| shop.buy(1, "good"))).await;
        let sold = bought.iter().filter(|one| one.state() == "waiting").count();
        assert_eq!((sold, shop.stock().await), (5, 0));
        let counted = futures_util::future::join_all((0..30).map(|_| shop.customer.post("/count", json!({})))).await;
        assert!(counted.iter().all(|one| one.status == 200), "{counted:?}");
    }
}

#[tokio::test]
async fn what_was_only_read_still_holds_when_it_is_committed() {
    for shop in shops(1).await {
        for day in 0..40 {
            let leave = async |who: &str| shop.customer.post(&format!("/leave/{day}/{who}"), json!({})).await.status;
            let (ann, bob) = futures_util::future::join(leave("ann"), leave("bob")).await;
            assert_eq!((ann.min(bob), ann.max(bob)), (200, 422), "day {day}");
        }
    }
}

#[tokio::test]
async fn a_person_is_asked_and_only_who_may_answers() {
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
async fn an_event_starts_its_flows_once_and_a_loop_of_them_ends() {
    for shop in shops(1).await {
        let note = shop.customer.post("/note", json!({"title": "hello"})).await;
        let id = note.body["id"].as_str().unwrap();
        assert_eq!(shop.state(&format!("of-{id}")).await, "welcome");
        let history = shop.customer.get(&format!("/order/of-{id}/history")).await;
        assert_eq!(history.body["items"].as_array().unwrap().len(), 1, "{history:?}");
        // Each mail makes another, which would never end.
        assert_eq!(shop.customer.post("/chain", json!({})).await.status, 200);
        let mails = shop.customer.get("/mail").await;
        assert_eq!(mails.body["items"].as_array().unwrap().len(), 17, "the first and one for each event after");
    }
}

#[tokio::test]
async fn a_flow_runs_every_so_often_and_once_each_time() {
    let shop = shops(1).await.remove(0);
    let admin = shop.tester.admin().await;
    shop.tester.later("1h").await;
    shop.tester.later("1h").await;
    let totals = admin.get("/total?limit=200").await;
    let tidied =
        totals.body["items"].as_array().unwrap().iter().filter(|one| one["id"].as_str().unwrap().starts_with("tidy-"));
    assert_eq!(tidied.count(), 2, "{totals:?}");
}
