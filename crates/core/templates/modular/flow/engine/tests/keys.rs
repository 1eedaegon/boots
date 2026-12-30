//! API keys: what one gets at, and when it stops.

#[path = "common/desk.rs"]
mod desk;
#[path = "common/mod.rs"]
#[allow(dead_code, reason = "only the app is used here")]
mod shop;

use desk::{project, tester};
use flow::{Answer, Client, Tester, json};

/// A new key of the organization of `who`, and requests with it.
async fn key(who: &Client, grade: &str) -> (Answer, Client) {
    let made = who.post(&format!("/orgs/{}/api-keys", who.org()), json!({"name": "ci", "grade": grade})).await;
    assert_eq!(made.status, 201, "{made:?}");
    let client = who.with_key(made.body["key"].as_str().unwrap());
    (made, client)
}

#[tokio::test]
async fn a_key_works_in_its_organization_without_naming_it() {
    let tester = tester().await;
    let (ann, other) = (tester.org().await, tester.org().await);
    let (made, ci) = key(&ann, "member").await;
    assert!(made.body["key"].as_str().unwrap().starts_with("boots_key_"));
    let id = project(&ci).await;
    assert_eq!(ann.get(&format!("/project/{id}")).await.status, 200);
    assert_eq!(ci.within(ann.org()).get("/project").await.status, 200);
    assert_eq!(ci.within(other.org()).get("/project").await.status, 404);
    assert_eq!(ci.get(&format!("/orgs/{}/project", other.org())).await.status, 404);
    // The history tells the key from the person who made it.
    let history = ann.get(&format!("/project/{id}/history")).await;
    let by = format!("key:{}", made.body["id"].as_str().unwrap());
    assert_eq!(history.body["items"][0]["by"], json!(by));
    let listed = ann.get(&format!("/orgs/{}/api-keys", ann.org())).await;
    let seen = &listed.body["items"][0];
    assert_eq!((&seen["name"], &seen["by"]), (&json!("ci"), &json!(ann.id)));
    assert!(seen["used"].is_i64() && seen.get("key").is_none(), "{seen}");
}

#[tokio::test]
async fn a_key_that_was_revoked_or_ran_out_is_refused_at_once() {
    let tester = tester().await;
    let ann = tester.org().await;
    let (made, ci) = key(&ann, "viewer").await;
    assert_eq!(ci.get("/project").await.status, 200);
    let path = format!("/orgs/{}/api-keys", ann.org());
    assert_eq!(ann.delete(&format!("{path}/{}", made.body["id"].as_str().unwrap())).await.status, 204);
    assert_eq!(ci.get("/project").await.status, 401);

    let short = ann.post(&path, json!({"name": "short", "grade": "viewer", "days": 2})).await;
    let short = ann.with_key(short.body["key"].as_str().unwrap());
    tester.later("1d").await;
    assert_eq!(short.get("/project").await.status, 200);
    tester.later("1d").await;
    assert_eq!(short.get("/project").await.status, 401);
    assert_eq!(ann.with_key("boots_key_made-up").get("/project").await.status, 401);
    for wrong in [
        json!({"name": "x"}),
        json!({"name": "", "grade": "viewer"}),
        json!({"name": "x", "grade": "admin"}),
        json!({"name": "x", "grade": "viewer", "days": 0}),
    ] {
        assert_eq!(ann.post(&path, &wrong).await.status, 400, "{wrong}");
    }
}

#[tokio::test]
async fn a_key_stops_with_who_made_it() {
    let tester = tester().await;
    let ann = tester.org().await;
    let path = |id: &str| format!("/orgs/{}/members/{id}", ann.org());
    let bob = tester.member(&ann, "owner").await;
    let (_, ci) = key(&bob, "member").await;
    assert_eq!(ci.get("/project").await.status, 200);
    ann.patch(&path(&bob.id), json!({"grade": "member"})).await;
    assert_eq!(ci.get("/project").await.status, 401, "who made it may not make one any more");
    ann.patch(&path(&bob.id), json!({"grade": "owner"})).await;
    assert_eq!(ci.get("/project").await.status, 401, "it does not hold again");
    let (_, ci) = key(&bob, "member").await;
    assert_eq!(ci.get("/project").await.status, 200);
    let admin = tester.admin().await;
    admin.patch(&format!("/accounts/{}", bob.id), json!({"blocked": true})).await;
    assert_eq!(ci.get("/project").await.status, 401);
    admin.patch(&format!("/accounts/{}", bob.id), json!({"blocked": false})).await;
    assert_eq!(ci.get("/project").await.status, 401, "nor after the account is opened again");
    let (_, ci) = key(&bob, "member").await;
    assert_eq!(ci.get("/project").await.status, 200);
    ann.delete(&path(&bob.id)).await;
    assert_eq!(ci.get("/project").await.status, 401);
}

#[tokio::test]
async fn an_admins_key_ends_with_the_admin() {
    let tester = tester().await;
    let (ann, admin, other) = (tester.org().await, tester.admin().await, tester.admin().await);
    let (_, ci) = key(&admin.within(ann.org()), "member").await;
    assert_eq!(ci.get("/project").await.status, 200);
    for role in ["customer", "admin"] {
        other.patch(&format!("/accounts/{}", admin.id), json!({"role": role})).await;
        assert_eq!(ci.get("/project").await.status, 401, "{role}");
    }
}

#[tokio::test]
async fn there_are_only_so_many_keys() {
    let tester = tester().await;
    let ann = tester.org().await;
    for _ in 0..100 {
        key(&ann, "viewer").await;
    }
    let path = format!("/orgs/{}/api-keys", ann.org());
    let more = ann.post(&path, json!({"name": "ci", "grade": "viewer"})).await;
    assert_eq!(more.status, 409);
}

#[tokio::test]
async fn what_a_revoked_key_was_doing_is_not_kept() {
    let tester = tester().await;
    let ann = tester.org().await;
    let (made, ci) = key(&ann, "member").await;
    let path = format!("/orgs/{}/api-keys/{}", ann.org(), made.body["id"].as_str().unwrap());
    let (late, gone) = tokio::join!(ci.post("/think", json!({})), async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        ann.delete(&path).await
    });
    assert_eq!((late.status, gone.status), (401, 204), "{late:?}");
    assert_eq!(ann.get("/project").await.body["items"], json!([]));
}

#[tokio::test]
async fn an_admins_key_is_no_admin() {
    let tester = tester().await;
    let (ann, other) = (tester.org().await, tester.org().await);
    let admin = tester.admin().await.within(ann.org());
    let (_, ci) = key(&admin, "viewer").await;
    assert_eq!(ci.get("/project").await.status, 200);
    assert_eq!(ci.post("/project", json!({"name": "x"})).await.status, 403);
    assert_eq!(ci.within(other.org()).get("/project").await.status, 404);
    assert_eq!(ci.get("/accounts").await.status, 403);
}

#[tokio::test]
async fn a_key_sees_its_own_runs_and_its_maker_does_not_approve_them() {
    let tester = tester().await;
    let ann = tester.org().await;
    let bob = tester.member(&ann, "owner").await;
    let ((_, ci), (_, other)) = (key(&ann, "member").await, key(&ann, "member").await);
    let run = ci.send("POST", "/delete", json!({}), Some("once")).await;
    let path = format!("/runs/{}", run.body["id"].as_str().unwrap());
    assert_eq!((run.status, ci.get(&path).await.status, other.get(&path).await.status), (202, 200, 404));
    let own = ann.post("/delete", json!({})).await;
    assert_eq!(ci.get(&format!("/runs/{}", own.body["id"].as_str().unwrap())).await.status, 404);
    // The same idempotency key from another sender is another request.
    assert_ne!(other.send("POST", "/delete", json!({}), Some("once")).await.body["id"], run.body["id"]);
    assert_ne!(ann.send("POST", "/delete", json!({}), Some("once")).await.body["id"], run.body["id"]);
    let yes = json!({"outcome": "yes"});
    assert_eq!(ci.post(&format!("{path}/sure"), &yes).await.status, 403);
    assert_eq!(ann.post(&format!("{path}/sure"), &yes).await.status, 403, "she would approve her own");
    assert_eq!(bob.post(&format!("{path}/sure"), &yes).await.status, 202);
}

#[tokio::test]
async fn without_organizations_a_key_has_the_role_of_its_maker() {
    let app = shop::shop(&shop::Bank::default());
    let tester = match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => Tester::over(app, &url).await,
        Err(_) => Tester::new(app),
    };
    let (ann, eve, admin) = (tester.customer().await, tester.customer().await, tester.admin().await);
    let made = ann.post("/api-keys", json!({"name": "ci"})).await;
    let ci = ann.with_key(made.body["key"].as_str().unwrap());
    let note = ci.post("/note", json!({"title": "a"})).await;
    assert_eq!((note.status, &note.body["owner"]), (201, &json!(ann.id)));
    let theirs = eve.post("/note", json!({"title": "b"})).await;
    assert_eq!(ci.get(&format!("/note/{}", theirs.body["id"].as_str().unwrap())).await.status, 404);
    assert_eq!(ci.post("/item", json!({"name": "a", "stock": 1})).await.status, 403);
    assert_eq!(ci.post("/count", json!({})).await.status, 200);
    let id = made.body["id"].as_str().unwrap();
    for refused in [
        ci.post("/password", json!({"old": "x", "new": "y"})).await,
        ci.post("/api-keys", json!({"name": "more"})).await,
        ci.get("/api-keys").await,
        ci.delete(&format!("/api-keys/{id}")).await,
        ci.get("/accounts").await,
        ci.get("/events").await,
        ci.get("/tasks").await,
        ci.post("/logout", json!({})).await,
        ci.post("/signals", json!({"name": "payment.confirmed", "ref": "x"})).await,
    ] {
        assert_eq!(refused.status, 403, "{refused:?}");
    }
    assert_eq!(admin.post("/api-keys", json!({"name": "ci"})).await.status, 403);
    assert_eq!(eve.delete(&format!("/api-keys/{id}")).await.status, 404);
    // Its maker becoming an admin does not make it one.
    admin.patch(&format!("/accounts/{}", ann.id), json!({"role": "admin"})).await;
    assert_eq!(ci.get("/note").await.status, 401);
    admin.patch(&format!("/accounts/{}", ann.id), json!({"role": "customer"})).await;
    assert_eq!(ci.get("/note").await.status, 401);
    let made = ann.post("/api-keys", json!({"name": "ci"})).await;
    let ci = ann.with_key(made.body["key"].as_str().unwrap());
    assert_eq!(ci.get("/note").await.status, 200);
    for blocked in [true, false] {
        admin.patch(&format!("/accounts/{}", ann.id), json!({"blocked": blocked})).await;
        assert_eq!(ci.get("/note").await.status, 401);
    }
}
