//! What goes wrong in a flow, and what is left of it.

use std::sync::atomic::{AtomicBool, Ordering};

use flow::{App, Client, Cx, Error, Reply, Result, Signal, Tester, Value, json, refuse};

const YAML: &str = "
name: faults
roles: [customer, clerk]
records:
  note: { fields: { text: text }, crud: customer }
flows:
  half:
    on: POST /half
    as: customer
    steps:
      write: { undo: true }
      stop: { after: write, call: true }
  charge:
    on: POST /charge
    as: customer
    steps:
      pay: { call: true, undo: true }
      stop: { after: pay }
  ask:
    on: POST /ask
    as: customer
    steps:
      review: { ask: clerk, timeout: 1h, then: [yes, no] }
      give: { after: review.yes }
  collect:
    on: POST /collect
    as: customer
    input: { code: text! }
    steps:
      code: {}
      ready: { after: code, wait: parcel.ready, of: code.code, timeout: 1h, then: [ok, lost] }
  split:
    on: POST /split
    as: customer
    input: { code: text! }
    steps:
      pay: { call: true }
      paid: { after: pay, wait: parcel.ready, of: pay.code, then: [ok, lost] }
      bad: { after: pay }
  late:
    on: run.late
    steps:
      keep:
  odd:
    on: POST /odd
    as: customer
    input: { how: text! }
    steps:
      call: { call: true }
      write: { after: call }
";

async fn odd(cx: Cx) -> Result {
    let input: Value = cx.input()?;
    let handed = if input["how"] == "out" { "a\0b" } else { "ab" };
    Ok(Reply::out(json!({"text": handed})))
}

async fn write_odd(cx: Cx) -> Result {
    let input: Value = cx.input()?;
    match input["how"].as_str() {
        Some("body") => cx.put("note", "odd", json!({"text": "a\0b"})).await?,
        Some("id") => cx.put("note", &"x".repeat(4_000), json!({"text": "ab"})).await?,
        _ => cx.tell("note.odd", "odd", json!("a\0b")).await?,
    }
    Ok(Reply::done())
}

fn app() -> App {
    App::new(YAML)
        .on("half.write", async |cx: Cx| {
            cx.put("note", "half", json!({"text": "written"})).await?;
            Ok(Reply::done())
        })
        .on("half.write.undo", async |cx: Cx| {
            cx.put("note", "half", json!({"text": "half undone"})).await?;
            Err(refuse("the rest did not work"))
        })
        .on("half.stop", async |_| Err(refuse("no")))
        .on("charge.pay", async |cx: Cx| Ok(Reply::out(cx.key())))
        .on("charge.pay.undo", async |cx: Cx| {
            let paid: String = cx.from("pay")?;
            let own = cx.key();
            if paid == own { Err(refuse("the key of the payment")) } else { Ok(Reply::done()) }
        })
        .on("charge.stop", async |_| Err(refuse("no")))
        .on("ask.give", async |_| Ok(Reply::done()))
        .on("collect.code", async |cx: Cx| Ok(Reply::out(cx.input::<Value>()?)))
        .on("split.pay", async |cx: Cx| Ok(Reply::out(cx.input::<Value>()?)))
        .on("split.bad", async |_| Err(refuse("no")))
        .on("late.keep", async |cx: Cx| {
            let told: Value = cx.input()?;
            cx.put("note", "late", json!({"text": told["told"]["outcome"]})).await?;
            Ok::<_, Error>(Reply::done())
        })
        .on("odd.call", odd)
        .on("odd.write", write_odd)
}

struct Place {
    tester: Tester,
    customer: Client,
    clerk: Client,
    admin: Client,
}

/// The app over each store there is.
async fn places() -> Vec<Place> {
    let mut testers = vec![Tester::new(app())];
    if let Ok(url) = std::env::var("TEST_DATABASE_URL") {
        testers.push(Tester::over(app(), &url).await);
    }
    let mut places = Vec::new();
    for tester in testers {
        let (customer, clerk, admin) = (tester.customer().await, tester.someone("clerk").await, tester.admin().await);
        places.push(Place { tester, customer, clerk, admin });
    }
    places
}

fn path(run: &flow::Answer) -> String {
    format!("/runs/{}", run.body["id"].as_str().unwrap())
}

#[tokio::test]
async fn an_undo_that_fails_keeps_nothing_it_wrote() {
    for place in places().await {
        assert_eq!(place.customer.post("/half", json!({})).await.state(), "failed");
        assert_eq!(place.admin.get("/note/half").await.body["text"], "written");
        let events = place.admin.get("/events?limit=200").await;
        let names: Vec<&str> =
            events.body["items"].as_array().unwrap().iter().filter_map(|event| event["name"].as_str()).collect();
        assert_eq!(names, ["note.created", "run.stuck"]);
    }
}

#[tokio::test]
async fn an_undo_has_a_key_of_its_own() {
    for place in places().await {
        let charged = place.customer.post("/charge", json!({})).await;
        assert_eq!((charged.state(), &charged.body["steps"]["pay"]["state"]), ("failed", &json!("undone")));
    }
}

#[tokio::test]
async fn only_time_makes_a_step_time_out() {
    for place in places().await {
        let asked = place.customer.post("/ask", json!({})).await;
        let review = format!("{}/review", path(&asked));
        assert_eq!(place.clerk.post(&review, json!({"outcome": "timeout"})).await.status, 400);
        assert_eq!(place.customer.get(&path(&asked)).await.state(), "waiting");
        let told = json!({"name": "parcel.ready", "ref": "p1", "outcome": "timeout"});
        assert_eq!(place.admin.post("/signals", told).await.status, 400);
        // Once it has, nobody is asked any more.
        assert_eq!(place.clerk.get("/tasks").await.body["items"].as_array().unwrap().len(), 1);
        place.tester.later("2h").await;
        assert_eq!(place.customer.get(&path(&asked)).await.state(), "failed");
        assert_eq!(place.clerk.get("/tasks").await.body["items"], json!([]));
    }
}

#[tokio::test]
async fn a_signal_that_comes_too_late_is_told_of() {
    for place in places().await {
        let run = place.customer.post("/collect", json!({"code": "p1"})).await;
        place.tester.later("2h").await;
        assert_eq!(place.customer.get(&path(&run)).await.state(), "failed");
        for _ in 0..2 {
            place.tester.signal(Signal::new("parcel.ready", "p1").to("ok")).await;
        }
        assert_eq!(place.admin.get("/note/late").await.body["text"], "ok");
        assert_eq!(place.admin.get("/note/late/history").await.body["items"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn a_signal_for_a_run_that_failed_before_it_waited_is_told_of() {
    for place in places().await {
        let come = async || place.tester.signal(Signal::new("parcel.ready", "p2").to("ok")).await;
        let run = place.customer.post("/split", json!({"code": "p2"})).await;
        assert_eq!((run.state(), run.error()), ("failed", "no"));
        assert_eq!(place.admin.get("/note/late").await.status, 404);
        come().await;
        assert_eq!(place.admin.get("/note/late").await.body["text"], "ok");
    }
    // The signal may also have been faster than the run.
    for place in places().await {
        place.tester.signal(Signal::new("parcel.ready", "p2").to("ok")).await;
        assert_eq!(place.customer.post("/split", json!({"code": "p2"})).await.state(), "failed");
        assert_eq!(place.admin.get("/note/late").await.body["text"], "ok");
    }
}

#[tokio::test]
async fn what_cannot_be_kept_fails_the_run_instead_of_being_tried_for_ever() {
    for place in places().await {
        for how in ["out", "body", "id", "event"] {
            let run = place.customer.post("/odd", json!({"how": how})).await;
            assert_eq!(run.state(), "failed", "{how}: {run:?}");
        }
        assert_eq!(place.customer.post("/note", json!({"text": "a\0b"})).await.status, 400);
        assert_eq!(place.customer.get("/note/a%00b").await.status, 400);
        let long = "x".repeat(4_000);
        assert_eq!(place.customer.get(&format!("/note/{long}")).await.status, 400);
        assert_eq!(place.customer.post("/collect", json!({"code": long})).await.state(), "failed");
        let told = json!({"name": "parcel.ready", "ref": long, "outcome": "ok"});
        assert_eq!(place.admin.post("/signals", told).await.status, 400);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn who_reads_events_as_they_come_misses_none() {
    for place in places().await {
        let writing = AtomicBool::new(true);
        let write = async {
            let lane = async |lane: u32| {
                for n in 0..25 {
                    let made = place.customer.post("/note", json!({"text": format!("{lane}-{n}")})).await;
                    assert_eq!(made.status, 201);
                }
            };
            futures_util::future::join_all((0..16).map(lane)).await;
            writing.store(false, Ordering::SeqCst);
        };
        let read = async {
            let (mut after, mut seen) = (0, 0);
            loop {
                let last = !writing.load(Ordering::SeqCst);
                let found = place.admin.get(&format!("/events?limit=200&after={after}")).await;
                let items = found.body["items"].as_array().unwrap();
                seen += items.iter().filter(|event| event["name"] == "note.created").count();
                after = items.last().map_or(after, |event| event["seq"].as_i64().unwrap());
                if last && items.is_empty() {
                    return seen;
                }
            }
        };
        let ((), seen) = futures_util::future::join(write, read).await;
        assert_eq!(seen, 16 * 25);
    }
}
