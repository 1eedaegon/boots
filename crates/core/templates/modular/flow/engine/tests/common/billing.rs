//! Bills usage through Stripe: one flow finds the hours that changed, and another sends each one.
//! Copy the handlers and the flows of `usage.yaml` into your app.

use std::future::Future;

use flow::{App, Cx, Reply, Result, json, refuse};
use serde::Deserialize;

const YAML: &str = include_str!("../usage.yaml");
const LIMIT: i64 = 1_000;
/// The maximum number of hours per run.
pub const AT_ONCE: i64 = 100;

#[derive(Deserialize)]
struct Amount {
    amount: i64,
}

#[derive(Deserialize)]
struct Cursor {
    changed: i64,
}

/// A Stripe meter event, as for `POST /v1/billing/meter_events`.
#[derive(Clone, Debug, PartialEq)]
pub struct MeterEvent {
    /// `event_name` of the meter.
    pub name: String,
    /// `payload[stripe_customer_id]` and `payload[value]`.
    pub customer: String,
    pub value: i64,
    /// Stripe accepts the same `identifier` once within 24 hours.
    pub identifier: String,
    /// In seconds, at most 35 days ago.
    pub timestamp: i64,
}

/// `answers` is a language model, or any other service that reports usage.
pub fn meter<A, S, Sent>(answers: A, stripe: S) -> App
where
    A: Fn(&Cx) -> Result<i64> + Clone + Send + Sync + 'static,
    S: Fn(MeterEvent) -> Sent + Clone + Send + Sync + 'static,
    Sent: Future<Output = Result<()>> + Send + 'static,
{
    App::new(YAML)
        .on("ask.allow", |cx: Cx| async move {
            // From the start of the billing period; here, from the beginning.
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
            // In an app, call this after creating the customer at Stripe.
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
        // Without a customer it is retried, and billed once there is one.
        let customer: Option<Customer> = cx.get("customer", &self.owner).await?;
        let customer = customer.ok_or_else(|| flow::broken("the organization is no customer at Stripe"))?;
        let (name, timestamp) = (self.metric, self.hour / 1000);
        Ok(MeterEvent { name, customer: customer.stripe, value: self.value, identifier: cx.key(), timestamp })
    }
}

/// Records an event with the difference of each changed hour. The cursor is stored in the same
/// commit as the events, so nothing is sent twice or skipped after a crash.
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
