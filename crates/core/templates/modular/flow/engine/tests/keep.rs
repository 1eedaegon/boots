//! Tests for `keep` in `app.yaml`: old data is removed, but not before it is no longer needed.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use flow::{App, Client, Cx, Reply, Signal, Tester, Usage, WebhookEvent, json};

const YAML: &str = "
name: k
roles: [user, clerk]
orgs: [owner]
records:
  note: { fields: { title: text }, crud: user }
flows:
  add: { on: POST /add, as: user, steps: { note: } }
  buy:
    on: POST /buy
    as: user
    steps:
      order:
      paid: { after: order, wait: paid, of: order.ref }
      sure: { after: paid, ask: clerk }
  weekly: { on: every 7d, steps: { count: } }
  often: { on: every 1h, steps: { count: } }
  paid: { on: invoice.paid, steps: { count: } }
  pay:
    on: POST /pay
    of: org
    as: [owner]
    steps:
      order:
      paid: { after: order, wait: paid, of: order.ref, timeout: 1h }
  back: { on: run.late, of: org, steps: { count: } }
";

struct Shop {
    tester: Tester,
    ann: Client,
    /// The number of runs per flow.
    weekly: Arc<AtomicU32>,
    paid: Arc<AtomicU32>,
    back: Arc<AtomicU32>,
}

impl Shop {
    async fn new(keep: &str) -> Self {
        let [weekly, paid, back] = [(); 3].map(|()| Arc::new(AtomicU32::new(0)));
        let count = |counter: &Arc<AtomicU32>| {
            let counter = Arc::clone(counter);
            move |_: Cx| {
                counter.fetch_add(1, Ordering::SeqCst);
                async { Ok(Reply::done()) }
            }
        };
        let app = App::new(&format!("{YAML}{keep}"))
            .on("add.note", |cx: Cx| async move {
                cx.put("note", cx.id(), json!({"title": "added"})).await?;
                Ok(Reply::done())
            })
            .on("buy.order", |cx: Cx| async move { Ok(Reply::out(json!({"ref": cx.id()}))) })
            .on("weekly.count", count(&weekly))
            .on("often.count", |_| async { Ok(Reply::done()) })
            .on("paid.count", count(&paid))
            .on("pay.order", |cx: Cx| async move { Ok(Reply::out(json!({"ref": cx.id()}))) })
            .on("back.count", count(&back));
        let tester = match std::env::var("TEST_DATABASE_URL") {
            Ok(url) => Tester::over(app, &url).await,
            Err(_) => Tester::new(app),
        };
        let ann = tester.someone("user").await;
        Self { tester, ann, weekly, paid, back }
    }

    /// Starts `flow` with a key and returns the status and the run id.
    async fn start(&self, flow: &str, key: &str) -> (u16, String) {
        let answer = self.ann.send("POST", flow, json!({}), Some(key)).await;
        (answer.status, answer.body["id"].as_str().unwrap_or_default().to_owned())
    }

    async fn status(&self, run: &str) -> u16 {
        self.ann.get(&format!("/runs/{run}")).await.status
    }

    /// Advances the clock day by day.
    async fn days(&self, count: u32) {
        for _ in 0..count {
            self.tester.later("1d").await;
        }
    }
}

#[tokio::test]
async fn nothing_is_removed_by_default() {
    let shop = Shop::new("").await;
    let (_, run) = shop.start("/add", "once").await;
    shop.tester.later("4000d").await;
    let admin = shop.tester.admin().await;
    assert_eq!(admin.get(&format!("/runs/{run}")).await.state(), "done");
    assert!(admin.get("/events").await.body.to_string().contains("note.created"));
}

#[tokio::test]
async fn active_runs_are_not_removed() {
    let shop = Shop::new("keep: { runs: 3d, keys: 7d }").await;
    let (_, done) = shop.start("/add", "a").await;
    let (_, waits) = shop.start("/buy", "b").await;
    shop.days(2).await;
    assert_eq!((shop.status(&done).await, shop.status(&waits).await), (200, 200));
    shop.days(3).await;
    assert_eq!((shop.status(&done).await, shop.status(&waits).await), (404, 200));
    // A waiting run still receives its signal. Its age counts from its end.
    shop.days(7).await;
    shop.tester.signal(Signal::new("paid", &waits)).await;
    let clerk = shop.tester.someone("clerk").await;
    assert_eq!(clerk.post(&format!("/runs/{waits}/sure"), json!({})).await.state(), "done");
    shop.days(2).await;
    assert_eq!(shop.status(&waits).await, 200);
    shop.days(2).await;
    assert_eq!(shop.status(&waits).await, 404);
}

#[tokio::test]
async fn late_payments_are_reported_after_the_run_was_removed() {
    let shop = Shop::new("keep: { runs: 1d, keys: 7d }").await;
    let owner = shop.tester.org().await;
    let answer = owner.post("/pay", json!({})).await;
    let run = answer.body["id"].as_str().unwrap().to_owned();
    shop.tester.later("1h").await;
    shop.days(2).await;
    assert_eq!(owner.get(&format!("/runs/{run}")).await.status, 404);

    let paid = || Signal::new("paid", &run).with(json!({"amount": 5}));
    shop.tester.signal(paid()).await;
    shop.tester.signal(paid()).await;
    assert_eq!(shop.back.load(Ordering::SeqCst), 1, "a flow of the organization gives it back, once");
    let told = shop.tester.admin().await.get("/events").await;
    let told = told.body["items"].as_array().unwrap().iter().find(|event| event["name"] == "run.late").unwrap().clone();
    assert_eq!((&told["data"]["flow"], &told["data"]["ref"]), (&json!("pay"), &json!(run)));
    assert_eq!(told["data"]["told"]["data"]["amount"], 5);
}

#[tokio::test]
async fn repeated_requests_and_webhooks_are_ignored_while_their_key_is_kept() {
    let shop = Shop::new("keep: { runs: 1d, keys: 7d }").await;
    let paid = || WebhookEvent::new("invoice.paid", "in_1").once("evt_1");
    shop.tester.webhook("stripe", paid()).await;
    let (_, run) = shop.start("/add", "once").await;
    let (_, bought) = shop.start("/buy", "bought").await;
    shop.tester.signal(Signal::new("paid", &bought)).await;
    shop.days(5).await;
    assert_eq!(shop.status(&run).await, 404);
    assert_eq!(shop.start("/add", "once").await.0, 410, "it was done, and its run is gone");
    assert_eq!(shop.ann.get("/note").await.body["items"].as_array().unwrap().len(), 1);
    shop.tester.webhook("stripe", paid()).await;
    shop.tester.signal(Signal::new("paid", &bought)).await;
    assert_eq!(shop.paid.load(Ordering::SeqCst), 1);
    // After that, they count as new.
    shop.days(4).await;
    assert_eq!(shop.start("/add", "once").await.0, 200);
    shop.tester.webhook("stripe", paid()).await;
    assert_eq!(shop.paid.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn removing_runs_does_not_repeat_periodic_flows() {
    let shop = Shop::new("keep: { runs: 1d }").await;
    shop.days(15).await;
    // Fifteen days span at most three periods.
    let count = shop.weekly.load(Ordering::SeqCst);
    assert!((2..=3).contains(&count), "{count}");
}

#[tokio::test]
async fn events_have_their_own_retention() {
    let shop = Shop::new("keep: { runs: 1d, events: 10d }").await;
    let (_, run) = shop.start("/add", "a").await;
    let last = shop.start("/add", "b").await.1;
    let history = format!("/note/{run}/history");
    shop.days(5).await;
    assert_eq!(shop.status(&run).await, 404);
    assert_eq!(shop.ann.get(&history).await.body["items"].as_array().unwrap().len(), 1);
    shop.days(7).await;
    assert_eq!(shop.ann.get(&history).await.body["items"], json!([]));
    assert_eq!(shop.ann.get(&format!("/note/{run}")).await.status, 200, "the record itself stays");
    // A reader that continues after its last event finds the next one.
    let admin = shop.tester.admin().await;
    let seqs = async |note: &str| -> Vec<i64> {
        let history = admin.get(&format!("/note/{note}/history")).await;
        history.body["items"].as_array().unwrap().iter().map(|event| event["seq"].as_i64().unwrap()).collect()
    };
    let next = shop.start("/add", "c").await.1;
    assert!(seqs(&next).await[0] > 2, "{last} was the second");
}

#[tokio::test]
async fn usage_totals_remain_after_records_are_removed() {
    let shop = Shop::new("keep: { keys: 7d }").await;
    let usage = || Usage::new("acme", "tokens", 5, "once");
    shop.tester.record(usage()).await;
    // An old time, recorded only now.
    let late = || Usage::new("acme", "mails", 1, "late").at(3_600_000);
    shop.tester.record(late()).await;
    shop.days(5).await;
    assert!(!shop.tester.record(usage()).await && !shop.tester.record(late()).await);
    shop.days(4).await;
    assert_eq!(shop.tester.used("acme", "tokens", 0).await, 5);
    assert!(shop.tester.record(usage()).await, "the record itself is gone");
}

#[test]
fn keep_keys_has_a_minimum() {
    let wrong = |keep: &str| {
        App::new(&format!("name: a\nroles: [user]\nkeep: {{ {keep} }}\n")).check().map(|_| ()).unwrap_err().join("\n")
    };
    assert!(wrong("keys: 1d").contains("keep.keys: the minimum is 7d"));
    assert!(wrong("runs: ever").contains("keep.runs: `ever` is not a time"));
    assert!(wrong("run: 1d").contains("run"));
}
