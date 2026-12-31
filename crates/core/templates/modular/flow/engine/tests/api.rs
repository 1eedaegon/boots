//! Permissions over HTTP, and the error responses.

mod common;

use common::{Bank, YAML, shop};
use flow::{App, Client, Tester, json};

async fn two() -> (Tester, Client, Client) {
    let app = shop(&Bank::default());
    let tester = match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => Tester::over(app, &url).await,
        Err(_) => Tester::new(app),
    };
    let (one, other) = (tester.customer().await, tester.customer().await);
    (tester, one, other)
}

#[tokio::test]
async fn records_belong_to_their_owner() {
    let (tester, one, other) = two().await;
    let made = one.post("/note", json!({"title": "mine", "stars": 3})).await;
    assert_eq!((made.status, &made.body["owner"]), (201, &json!(one.id)));
    let path = format!("/note/{}", made.body["id"].as_str().unwrap());
    for answer in [
        other.get(&path).await,
        other.patch(&path, json!({"title": "theirs"})).await,
        other.delete(&path).await,
        other.get(&format!("{path}/history")).await,
    ] {
        assert_eq!((answer.status, answer.error()), (404, "there is no such note"));
    }
    assert_eq!(other.get("/note").await.body["items"], json!([]));
    assert_eq!(tester.admin().await.get(&path).await.status, 200);
    let bare = one.post("/note", json!({"title": "bare", "stars": null})).await;
    assert!(bare.body.get("stars").is_none(), "{bare:?}");
    one.delete(&format!("/note/{}", bare.body["id"].as_str().unwrap())).await;
    let changed = one.patch(&path, json!({"done": true, "stars": null})).await;
    assert_eq!(
        (&changed.body["done"], &changed.body["title"], &changed.body["stars"]),
        (&json!(true), &json!("mine"), &json!(null))
    );
    assert_eq!(one.delete(&path).await.status, 204);
    assert_eq!(one.get(&path).await.status, 404);
}

#[tokio::test]
async fn invalid_input_is_rejected_with_all_reasons() {
    let (_tester, one, _) = two().await;
    let made = one.post("/note", json!({"done": "yes", "state": "closed", "color": 1})).await;
    assert_eq!(made.status, 400);
    for reason in
        ["`done` is not true or false", "`state` is read-only", "`color` is not a field", "`title` is missing"]
    {
        assert!(made.error().contains(reason), "{reason}: {}", made.error());
    }
    assert!(one.post("/note", json!({"title": "x".repeat(21)})).await.error().contains("longer than 20"));
    assert!(one.post("/note", json!({"title": " "})).await.error().contains("empty"));
    assert_eq!(one.post("/order", json!({"state": "shipped"})).await.status, 405);
    assert_eq!(one.post("/item", json!({"name": "a", "stock": 1})).await.status, 403);
    assert_eq!(one.get("/nothing").await.status, 404);
}

#[tokio::test]
async fn flows_about_a_record_require_access_to_it() {
    let (tester, one, other) = two().await;
    let clerk = tester.someone("clerk").await;
    let item = clerk.post("/item", json!({"name": "tea", "stock": 9})).await;
    let bought = one.post("/buy", json!({"item": item.body["id"], "count": 1})).await;
    let refund = format!("/order/{}/refund", bought.about());
    assert_eq!(other.post(&refund, json!({})).await.status, 404);
    assert_eq!(other.get(&format!("/runs/{}", bought.body["id"].as_str().unwrap())).await.status, 404);
    assert_eq!(clerk.post("/buy", json!({"item": item.body["id"], "count": 1})).await.status, 403);
}

#[tokio::test]
async fn read_access_does_not_allow_flows_on_a_record() {
    let (tester, one, other) = two().await;
    let clerk = tester.someone("clerk").await;
    let item = clerk.post("/item", json!({"name": "tea", "stock": 9})).await;
    let item = item.body["id"].as_str().unwrap().to_owned();
    assert_eq!(one.get(&format!("/item/{item}")).await.status, 200);
    assert_eq!(one.post(&format!("/item/{item}/drop"), json!({})).await.status, 404);
    assert_eq!(clerk.post(&format!("/item/{item}/drop"), json!({})).await.status, 200);
    // `any` must be set explicitly, and allows every record the caller can read.
    let post = one.post("/post", json!({"text": "hi"})).await;
    let like = format!("/post/{}/like", post.body["id"].as_str().unwrap());
    assert_eq!(other.post(&like, json!({})).await.status, 404);
    assert_eq!(clerk.post(&like, json!({})).await.status, 200);
}

#[tokio::test]
async fn starters_cannot_approve_but_can_confirm() {
    let (tester, one, other) = two().await;
    let (clerk, second) = (tester.someone("clerk").await, tester.someone("clerk").await);
    let raise = clerk.post("/raise", json!({})).await;
    let run = format!("/runs/{}", raise.body["id"].as_str().unwrap());
    assert_eq!(clerk.post(&format!("{run}/approve"), json!({})).await.error(), "another clerk has to answer");
    assert_eq!(clerk.get("/tasks").await.body["items"], json!([]));
    assert_eq!(second.get("/tasks").await.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(second.post(&format!("{run}/approve"), json!({})).await.state(), "waiting");
    // The approver still sees it. Another clerk does not.
    assert_eq!(second.get(&run).await.status, 200);
    assert_eq!(tester.someone("clerk").await.get(&run).await.status, 404);
    assert_eq!(second.post(&format!("{run}/confirm"), json!({})).await.status, 403);
    assert_eq!(clerk.get("/tasks").await.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(clerk.post(&format!("{run}/confirm"), json!({})).await.state(), "done");
    for stranger in [&one, &other] {
        assert_eq!(stranger.post(&format!("{run}/confirm"), json!({})).await.status, 404);
    }
}

#[tokio::test]
async fn records_can_be_filtered_by_fields() {
    let (_tester, one, other) = two().await;
    for (title, stars) in [("a", 1), ("b", 2), ("a", 2)] {
        one.post("/note", json!({"title": title, "stars": stars})).await;
    }
    other.post("/note", json!({"title": "a", "stars": 1})).await;
    let found = async |query: &str| one.get(&format!("/note?{query}")).await.body["items"].as_array().unwrap().len();
    assert_eq!(found("title=a").await, 2, "only their own");
    assert_eq!((found("stars=2").await, found("title=a&stars=2").await, found("title=c").await), (2, 1, 0));
    for query in ["stars=x", "nope=1", "title=a%00"] {
        assert_eq!(one.get(&format!("/note?{query}")).await.status, 400, "{query}");
    }
    let told = one.post("/whoami", json!({})).await;
    assert_eq!(told.body["steps"]["tell"]["out"]["notes"], 3, "a step finds everyone's");
}

#[tokio::test]
async fn tasks_are_paginated() {
    let (tester, _, _) = two().await;
    let (clerk, second) = (tester.someone("clerk").await, tester.someone("clerk").await);
    for n in 0..5 {
        let raise = clerk.post("/raise", json!({})).await;
        if n % 2 == 0 {
            // Now it waits for the starter.
            second.post(&format!("/runs/{}/approve", raise.body["id"].as_str().unwrap()), json!({})).await;
        }
    }
    second.post("/raise", json!({})).await;
    let (mut seen, mut before) = (Vec::new(), String::new());
    loop {
        let page = clerk.get(&format!("/tasks?limit=2{before}")).await;
        seen.extend(page.body["items"].as_array().unwrap().iter().map(|task| task["id"].as_str().unwrap().to_owned()));
        let Some(next) = page.body["next"].as_str() else { break };
        before = format!("&before={next}");
    }
    assert_eq!(seen.len(), 4, "three to confirm, one of another to approve: {seen:?}");
    assert!(seen.is_sorted_by(|one, next| one > next), "{seen:?}");
}

#[tokio::test]
async fn handlers_can_read_emails_but_not_passwords() {
    let (_tester, one, _) = two().await;
    let told = one.post("/whoami", json!({})).await;
    let email = one.get("/me").await.body["email"].clone();
    assert_eq!(told.body["steps"]["tell"]["out"], json!({"email": email, "hidden": true, "notes": 0}));
}

#[tokio::test]
async fn numbers_are_checked_against_their_range() {
    let (_tester, one, _) = two().await;
    for (count, why) in [(0, "less than 1"), (-5, "less than 1"), (101, "more than 100")] {
        let bought = one.post("/buy", json!({"item": "x", "count": count})).await;
        assert!((bought.status, bought.error().contains(why)) == (400, true), "{bought:?}");
    }
    let large = one.post("/note", json!({"title": "a", "stars": 9_007_199_254_740_992_i64})).await;
    assert_eq!(large.status, 400);
}

#[tokio::test]
async fn logout_revokes_one_token_and_password_change_the_others() {
    let (_tester, one, _) = two().await;
    let me = json!({"email": "out@b.example", "password": "long enough 1"});
    let (first, second) = (one.post("/signup", &me).await, one.post("/login", &me).await);
    let (first, second) = (one.with(&first), one.with(&second));
    assert_eq!(first.post("/logout", ()).await.status, 204);
    assert_eq!((first.get("/me").await.status, second.get("/me").await.status), (401, 200));
    let changed = second.post("/password", json!({"old": "long enough 1", "new": "long enough 2"})).await;
    assert_eq!((changed.status, second.get("/me").await.status), (200, 401));
    let third = one.with(&changed);
    // A stolen token cannot be used to guess the password.
    let guess = async || third.post("/password", json!({"old": "a wrong one", "new": "long enough 3"})).await.status;
    let guesses = [guess().await, guess().await, guess().await, guess().await, guess().await, guess().await];
    assert_eq!((guesses[0], guesses[5]), (403, 429));
    // It cannot be used to block the owner from changing it either.
    let owner = one.with(&one.post("/login", json!({"email": "out@b.example", "password": "long enough 2"})).await);
    let changed = owner.post("/password", json!({"old": "long enough 2", "new": "long enough 3"})).await;
    assert_eq!((changed.status, third.get("/me").await.status), (200, 401));
}

#[tokio::test]
async fn failed_guesses_do_not_lock_out_known_devices() {
    let (_tester, one, _) = two().await;
    let me = json!({"email": "known@b.example", "password": "long enough 1"});
    let device = one.post("/signup", &me).await.body["device"].clone();
    for _ in 0..6 {
        one.post("/login", json!({"email": "known@b.example", "password": "a wrong one"})).await;
    }
    assert_eq!(one.post("/login", &me).await.status, 429);
    let known = json!({"email": "known@b.example", "password": "long enough 1", "device": device});
    assert_eq!(one.post("/login", &known).await.status, 200);
    // A new password also invalidates earlier device tokens.
    let owner = one.with(&one.post("/login", &known).await);
    let changed = owner.post("/password", json!({"old": "long enough 1", "new": "long enough 2"})).await;
    let was = json!({"email": "known@b.example", "password": "long enough 2", "device": device});
    assert_eq!(one.post("/login", &was).await.status, 429);
    let is = json!({"email": "known@b.example", "password": "long enough 2", "device": changed.body["device"]});
    assert_eq!(one.post("/login", &is).await.status, 200);
    // It does not work for another account or for unlimited guessing.
    let other = json!({"email": "other@b.example", "password": "a wrong one", "device": device});
    for _ in 0..5 {
        one.post("/login", &other).await;
    }
    assert_eq!(one.post("/login", json!({"email": "other@b.example", "password": "a wrong one"})).await.status, 429);
}

#[tokio::test]
async fn only_admins_manage_accounts() {
    let (tester, one, other) = two().await;
    let admin = tester.admin().await;
    for path in ["/accounts", "/events"] {
        assert_eq!(one.get(path).await.status, 403);
        assert_eq!(admin.get(path).await.status, 200);
    }
    let path = format!("/accounts/{}", other.id);
    assert_eq!(one.patch(&path, json!({"role": "admin"})).await.status, 403);
    assert_eq!(admin.patch(&path, json!({"role": "king"})).await.status, 400);
    let changed = admin.patch(&path, json!({"role": "clerk"})).await;
    assert_eq!(changed.body["role"], "clerk");
    assert!(changed.body.get("password").is_none(), "{changed:?}");
    // It applies to their existing token.
    assert_eq!(other.post("/item", json!({"name": "a", "stock": 1})).await.status, 201);
    admin.patch(&path, json!({"blocked": true})).await;
    assert_eq!(other.get("/me").await.status, 401);
}

#[tokio::test]
async fn wrong_passwords_are_rejected_and_delayed() {
    let (_tester, one, _) = two().await;
    // These ignore the token that is sent.
    let sign_up =
        async |email: &str, password: &str| one.post("/signup", json!({"email": email, "password": password})).await;
    let sign_in =
        async |password: &str| one.post("/login", json!({"email": "a@b.example", "password": password})).await;
    assert_eq!(sign_up("a@b.example", "short").await.status, 400);
    assert_eq!(sign_up("nobody", "long enough 1").await.status, 400);
    let signed_up = sign_up(" A@b.example ", "long enough 1").await;
    assert_eq!((signed_up.status, &signed_up.body["account"]["role"]), (201, &json!("customer")));
    assert_eq!(sign_up("a@B.example", "long enough 2").await.status, 409);
    assert_eq!(sign_in("long enough 1").await.status, 200);
    for _ in 0..5 {
        assert_eq!(sign_in("wrong password").await.error(), "wrong email or password");
    }
    assert_eq!(sign_in("long enough 1").await.status, 429);
    // Concurrent guesses are counted too.
    let sign_in =
        async |password: &str| one.post("/login", json!({"email": "c@d.example", "password": password})).await;
    let guesses = futures_util::future::join_all((0..20).map(|_| sign_in("wrong password"))).await;
    assert_eq!(guesses.iter().filter(|guess| guess.status == 401).count(), 5);
}

#[test]
fn all_problems_of_the_manifest_are_reported() {
    let problems = App::new(
        "
name: bad
records:
  Note: { fields: { title: string } }
  runs: { fields: { id: text, limit: int } }
flows:
  a:
    on: POST /note/{id}/a
    as: king
    steps:
      one: { after: two.nope }
      two: { after: one, then: [ok] }
      three: { after: four, call: true, ask: customer }
  b: { on: GET /x, as: customer, steps: { s: { retry: 3, then: [timeout] } } }
  c: { on: every day, steps: { s: { wait: x } } }
",
    )
    .check()
    .unwrap_err()
    .join("\n");
    for told in [
        "records.Note: a name must consist of lowercase",
        "records.Note.fields.title: `string` is not a type",
        "records.runs: this name is reserved by the API",
        "records.runs.fields.id: every record already has `id`",
        "records.runs.fields.limit: this is a query parameter of lists",
        "flows.a.as: no role `king` (there is: customer, admin)",
        "flows.a: the route has `{id}`: add `about: <record>`",
        "flows.a.steps.three.ask: every new account has this role",
        "flows.a.steps.one.after: no outcome of `two` `nope` (there is: ok)",
        "flows.a.steps.three.after: no step `four`",
        "flows.a.steps.three: a step can only have one of",
        "one, two depend on each other in a cycle",
        "flows.b.on: flows change data",
        "flows.b.steps.s: `retry` is for `call` steps",
        "flows.b.steps.s: `timeout` is the outcome of",
        "flows.c.on: add an interval",
        "flows.c.steps.s.of: add the step and field",
    ] {
        assert!(problems.contains(told), "not told: {told}\n\n{problems}");
    }
}

#[test]
fn missing_handlers_are_reported_with_the_line_to_add() {
    let problems =
        App::new(YAML).on("buy.nothing", |_| async { Ok(flow::Reply::done()) }).check().unwrap_err().join("\n");
    assert!(
        problems.contains("no handler for `buy.pay.undo`: add `.on(\"buy.pay.undo\", buy_pay_undo)`"),
        "{problems}"
    );
    assert!(problems.contains("`buy.nothing` has a handler, but app.yaml has no such step"), "{problems}");
}
