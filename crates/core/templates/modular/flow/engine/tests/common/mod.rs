//! A small shop that uses everything a flow can do, and a payment service of
//! our own that fails when told to.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use flow::{App, Cx, Reply, Result, Value, broken, json, refuse};

pub const YAML: &str = include_str!("../shop.yaml");

/// What the payment service did, by idempotency key.
#[derive(Clone, Default)]
pub struct Bank(Arc<Mutex<HashMap<String, u32>>>);

impl Bank {
    fn count(&self, key: String) -> u32 {
        let mut calls = self.0.lock().unwrap();
        let times = calls.entry(key).or_default();
        *times += 1;
        *times
    }

    #[allow(dead_code, reason = "only some tests look at it")]
    /// How many keys starting with `what` were called, and how often in all.
    pub fn calls(&self, what: &str) -> (usize, u32) {
        let calls = self.0.lock().unwrap();
        let found = calls.iter().filter(|(key, _)| key.starts_with(what));
        found.fold((0, 0), |(keys, times), (_, n)| (keys + 1, times + n))
    }
}

pub fn shop(bank: &Bank) -> App {
    let (pays, unpays) = (bank.clone(), bank.clone());
    App::new(YAML)
        .on("buy.reserve", reserve)
        .on("buy.reserve.undo", unreserve)
        .on("buy.pay", move |cx| pay(cx, pays.clone()))
        .on("buy.pay.undo", move |cx| unpay(cx, unpays.clone()))
        .on("buy.ship", |cx: Cx| async move { set_state(&cx, cx.id(), "shipped").await })
        .on("buy.decline", |_| async { Err(refuse("the card was declined")) })
        .on("refund.size", |cx: Cx| async move {
            let order: Value = cx.get("order", cx.id()).await?.ok_or_else(|| refuse("no order"))?;
            Ok(Reply::to(if order["count"].as_i64() > Some(5) { "large" } else { "small" }))
        })
        .on("refund.give", |cx: Cx| async move { set_state(&cx, cx.id(), "refunded").await })
        .on("refund.keep", |cx: Cx| async move {
            let how = cx.outcome("review").unwrap_or("none").to_owned();
            set_state(&cx, cx.id(), &format!("kept: {how}")).await
        })
        .on("welcome.write", |cx: Cx| async move {
            let note: Value = cx.input()?;
            cx.put("order", &format!("of-{}", cx.id()), json!({"item": note["title"], "state": "welcome"})).await?;
            Ok(Reply::done())
        })
        .on("count.add", |cx: Cx| async move {
            let total: Option<Value> = cx.get("total", "all").await?;
            let count = total.and_then(|total| total["count"].as_i64()).unwrap_or(0) + 1;
            cx.put("total", "all", json!({"count": count})).await?;
            Ok(Reply::out(json!({"count": count})))
        })
        .on("collect.code", |cx: Cx| async move { Ok(Reply::out(cx.input::<Value>()?)) })
        .on("chain.first", |cx: Cx| async move {
            cx.put("mail", cx.id(), json!({"about": "first"})).await?;
            Ok(Reply::done())
        })
        .on("leave.go", |cx: Cx| async move {
            // One of the two stays. Neither writes what the other does, and at
            // first there is no record of either.
            for who in ["ann", "bob"] {
                let gone: Option<Value> = cx.get("total", &format!("{}-{who}", cx.param("day"))).await?;
                if gone.is_some() {
                    return Err(refuse("someone has to stay"));
                }
            }
            let own = format!("{}-{}", cx.param("day"), cx.param("who"));
            cx.put("total", &own, json!({"count": 0})).await?;
            Ok(Reply::done())
        })
        .on("drop.go", |_| async { Ok(Reply::done()) })
        .on("whoami.tell", |cx: Cx| async move {
            let email = cx.email(cx.by()).await?.ok_or_else(|| broken("nobody asked"))?;
            let hidden = cx.get::<Value>("_account", cx.by()).await.is_err();
            let notes: Vec<Value> = cx.find("note", json!({"title": "a"}), 10).await?;
            for having in [json!({"title": ["a"]}), json!({"owner": cx.by()})] {
                if cx.find::<Value>("note", having, 10).await.is_ok() {
                    return Err(broken("it is not found by that"));
                }
            }
            let (twos, same): (Vec<Value>, Vec<Value>) =
                (cx.find("note", json!({"stars": 2}), 10).await?, cx.find("note", json!({"stars": 2.0}), 10).await?);
            if twos != same {
                return Err(broken("2.0 is 2"));
            }
            Ok(Reply::out(json!({"email": email, "hidden": hidden, "notes": notes.len()})))
        })
        .on("like.go", |_| async { Ok(Reply::done()) })
        .on("loop.again", |cx: Cx| async move {
            cx.put("mail", &format!("{}+", cx.id()), json!({"about": "again"})).await?;
            Ok(Reply::done())
        })
        .on("tidy.sweep", |cx: Cx| async move {
            cx.put("total", &format!("tidy-{}", cx.id()), json!({"count": 1})).await?;
            Ok(Reply::done())
        })
}

async fn set_state(cx: &Cx, id: &str, state: &str) -> Result {
    let mut order: Value = cx.get("order", id).await?.ok_or_else(|| refuse("no order"))?;
    order["state"] = json!(state);
    cx.put("order", id, order).await?;
    Ok(Reply::done())
}

async fn reserve(cx: Cx) -> Result {
    let input: Value = cx.input()?;
    let (item, count) = (input["item"].as_str().unwrap_or(""), input["count"].as_i64().unwrap_or(0));
    let mut found: Value = cx.get("item", item).await?.ok_or_else(|| refuse("we do not sell this"))?;
    let left = found["stock"].as_i64().unwrap_or(0) - count;
    // Written first, to see that a refusal keeps nothing of it.
    found["stock"] = json!(left);
    cx.put("item", item, found).await?;
    cx.put("order", cx.id(), json!({"item": item, "count": count, "state": "reserved"})).await?;
    if left < 0 {
        return Err(refuse("out of stock"));
    }
    Ok(Reply::out(json!({"left": left, "secret": "cost price"})))
}

async fn unreserve(cx: Cx) -> Result {
    let input: Value = cx.input()?;
    let item = input["item"].as_str().unwrap_or("");
    let mut found: Value = cx.get("item", item).await?.ok_or_else(|| refuse("gone"))?;
    found["stock"] = json!(found["stock"].as_i64().unwrap_or(0) + input["count"].as_i64().unwrap_or(0));
    cx.put("item", item, found).await?;
    set_state(&cx, cx.id(), "cancelled").await
}

async fn pay(cx: Cx, bank: Bank) -> Result {
    let input: Value = cx.input()?;
    let times = bank.count(format!("pay:{}", cx.key()));
    match input["card"].as_str().unwrap_or("good") {
        "stolen" => return Err(refuse("the card is stolen")),
        "flaky" if times < 3 => return Err(std::io::Error::other("the line was cut").into()),
        "dead" => return Err(std::io::Error::other("the line is dead").into()),
        "writes" => cx.put("order", cx.id(), json!({})).await?,
        "panics" => panic!("a bug"),
        _ => {}
    }
    cx.emit("paying");
    Ok(Reply::out(json!({"payment": format!("pay-{}", cx.id())})))
}

async fn unpay(cx: Cx, bank: Bank) -> Result {
    bank.count(format!("unpay:{}", cx.key()));
    Ok(Reply::done())
}
