//! Webhooks that start flows, over memory and (with TEST_DATABASE_URL) over PostgreSQL.

use flow::{App, Client, Cx, Reply, Result, Signed, Tester, Value, WebhookEvent, json};

const YAML: &str = r"
name: plans
records:
  plan:
    fields: { status: text!, changed: int!, runs: int! }
    read: all
flows:
  sync:
    on: subscription.changed
    steps: { write: }
";

/// Webhooks may arrive out of order, so an older change does not replace a newer one.
async fn write(cx: Cx) -> Result {
    let event: Value = cx.input()?;
    let was: Option<Value> = cx.get("plan", cx.id()).await?;
    let count = |field: &str| was.as_ref().and_then(|was| was[field].as_i64());
    let changed = event["created"].as_i64().unwrap_or(0);
    let newer = count("changed").is_none_or(|before| before <= changed);
    let (status, at) = match &was {
        Some(was) if !newer => (was["status"].clone(), was["changed"].clone()),
        _ => (event["status"].clone(), json!(changed)),
    };
    let runs = count("runs").unwrap_or(0) + 1;
    cx.put("plan", cx.id(), json!({"status": status, "changed": at, "runs": runs})).await?;
    Ok(Reply::done())
}

fn app() -> App {
    App::new(YAML).on("sync.write", write).hook("stripe", Signed::Stripe("UNSET"), |_: Value| None::<WebhookEvent>)
}

async fn testers() -> Vec<Tester> {
    let mut testers = vec![Tester::new(app())];
    if let Ok(url) = std::env::var("TEST_DATABASE_URL") {
        testers.push(Tester::over(app(), &url).await);
    }
    testers
}

fn event(id: &str, status: &str, created: i64) -> WebhookEvent {
    let data = json!({"status": status, "created": created});
    WebhookEvent::new("subscription.changed", "sub_1").once(id).with(data)
}

async fn plan(client: &Client) -> (String, i64) {
    let plan = client.get("/plan/sub_1").await.body;
    (plan["status"].as_str().unwrap().to_owned(), plan["runs"].as_i64().unwrap())
}

#[tokio::test]
async fn a_canceled_subscription_changes_the_plan() {
    for tester in testers().await {
        let customer = tester.customer().await;
        tester.webhook("stripe", event("evt_1", "active", 1)).await;
        assert_eq!(plan(&customer).await, ("active".to_owned(), 1));
        tester.webhook("stripe", event("evt_2", "canceled", 2)).await;
        assert_eq!(plan(&customer).await, ("canceled".to_owned(), 2));
    }
}

#[tokio::test]
async fn a_cancellation_that_arrives_first_is_the_final_state() {
    for tester in testers().await {
        tester.webhook("stripe", event("evt_2", "canceled", 2)).await;
        tester.webhook("stripe", event("evt_1", "active", 1)).await;
        assert_eq!(plan(&tester.customer().await).await, ("canceled".to_owned(), 2));
    }
}

#[tokio::test]
async fn the_same_webhook_sent_20_times_at_once_starts_the_flow_once() {
    for tester in testers().await {
        let sent = (0..20).map(|_| tester.webhook("stripe", event("evt_1", "active", 1)));
        futures_util::future::join_all(sent).await;
        assert_eq!(plan(&tester.customer().await).await, ("active".to_owned(), 1));
        // Another hook may use the same id.
        tester.webhook("other", event("evt_1", "active", 1)).await;
        assert_eq!(plan(&tester.customer().await).await, ("active".to_owned(), 2));
    }
}
