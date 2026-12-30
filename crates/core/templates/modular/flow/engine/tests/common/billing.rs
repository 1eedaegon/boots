//! Bills what organizations used at Stripe: a flow finds the hours that changed, and another
//! sends each. Copy the handlers and what `usage.yaml` says of them into an app.

use std::future::Future;

use flow::{App, Cx, Reply, Result, json, refuse};
use serde::Deserialize;

const YAML: &str = include_str!("../usage.yaml");
const LIMIT: i64 = 1_000;
/// How many hours are looked at in one run.
pub const AT_ONCE: i64 = 100;

#[derive(Deserialize)]
struct Amount {
    amount: i64,
}

#[derive(Deserialize)]
struct Cursor {
    changed: i64,
}

/// What a meter at Stripe is told, as `POST /v1/billing/meter_events` takes it.
#[derive(Clone, Debug, PartialEq)]
pub struct MeterEvent {
    /// `event_name`, the one of the meter.
    pub name: String,
    /// `payload[stripe_customer_id]` and `payload[value]`.
    pub customer: String,
    pub value: i64,
    /// Stripe takes one with the same `identifier` once in 24 hours.
    pub identifier: String,
    /// In seconds, and no more than 35 days ago.
    pub timestamp: i64,
}

/// `answers` is a language model, or anything else that says how much was used.
pub fn meter<A, S, Sent>(answers: A, stripe: S) -> App
where
    A: Fn(&Cx) -> Result<i64> + Clone + Send + Sync + 'static,
    S: Fn(MeterEvent) -> Sent + Clone + Send + Sync + 'static,
    Sent: Future<Output = Result<()>> + Send + 'static,
{
    App::new(YAML)
        .on("ask.allow", |cx: Cx| async move {
            // Since the period began; here, since ever.
            let left = cx.within(LIMIT, "tokens", 0).await?;
            Ok(Reply::out(json!({"left": left})))
        })
        .on("ask.answer", move |cx: Cx| {
            let answers = answers.clone();
            async move {
                let tokens = answers(&cx)?;
                cx.record("tokens", tokens).await?;
                Ok(Reply::done())
            }
        })
        .on("setup.save", |cx: Cx| async move {
            // In an app, once Stripe made the customer.
            cx.put("customer", cx.org(), json!({"stripe": "cus_1"})).await?;
            Ok(Reply::done())
        })
        .on("report.find", find)
        .on("more.find", find)
        .on("bill.send", move |cx: Cx| {
            let stripe = stripe.clone();
            async move {
                let due: Due = cx.input()?;
                stripe(due.event(&cx).await?).await?;
                Ok(Reply::done())
            }
        })
}

#[derive(Deserialize)]
struct Due {
    owner: String,
    metric: String,
    hour: i64,
    value: i64,
}

impl Due {
    async fn event(self, cx: &Cx) -> Result<MeterEvent> {
        #[derive(Deserialize)]
        struct Customer {
            stripe: String,
        }
        // Without one it is tried again, and billed once there is.
        let customer: Option<Customer> = cx.get("customer", &self.owner).await?;
        let customer = customer.ok_or_else(|| flow::broken("the organization is no customer at Stripe"))?;
        let (name, timestamp) = (self.metric, self.hour / 1000);
        Ok(MeterEvent { name, customer: customer.stripe, value: self.value, identifier: cx.key(), timestamp })
    }
}

/// Tells what is new of each hour that changed. What was found is kept with what is told, so
/// nothing is told twice or left out, whatever stops the server.
async fn find(cx: Cx) -> Result {
    let cursor: Option<Cursor> = cx.get("cursor", "all").await?;
    let hours = cx.usage_since(cursor.map_or(0, |cursor| cursor.changed), AT_ONCE).await?;
    let Some(last) = hours.last().map(|hour| hour.changed) else {
        return Ok(Reply::done());
    };
    if i64::try_from(hours.len()).is_ok_and(|count| count == AT_ONCE) {
        cx.tell("usage.more", &last.to_string(), json!({})).await?;
    }
    for hour in hours {
        let id = format!("{}:{}:{}", hour.owner, hour.metric, hour.hour);
        let reported: Option<Amount> = cx.get("reported", &id).await?;
        let value = hour.amount - reported.map_or(0, |reported| reported.amount);
        if value <= 0 {
            return Err(refuse(format!("{id} was billed for more than it is")));
        }
        cx.put("reported", &id, json!({"amount": hour.amount})).await?;
        let due = json!({"owner": hour.owner, "metric": hour.metric, "hour": hour.hour, "value": value});
        cx.tell("usage.due", &id, due).await?;
    }
    cx.put("cursor", "all", json!({"changed": last})).await?;
    Ok(Reply::done())
}
