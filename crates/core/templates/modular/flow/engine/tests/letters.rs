//! Links sent by mail: a new password, a confirmed address, an invitation.

#[path = "common/desk.rs"]
#[allow(dead_code, reason = "only the app is used here")]
mod desk;
#[path = "common/mod.rs"]
#[allow(dead_code, reason = "only the app is used here")]
mod shop;

use flow::{Answer, App, Client, Letter, Mail, Tester, json};

const ANN: &str = "ann@example.com";
const OLD: &str = "her first password";
const NEW: &str = "her second password";

async fn testing(app: App) -> Tester {
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => Tester::over(app, &url).await,
        Err(_) => Tester::new(app),
    }
}

/// Someone who signed up with `email` and the first password.
async fn signed_up(tester: &Tester, email: &str) -> Client {
    let anyone = tester.customer().await;
    let answer = anyone.post("/signup", json!({"email": email, "password": OLD})).await;
    assert_eq!(answer.status, 201, "{answer:?}");
    anyone.with(&answer)
}

async fn forgot(tester: &Tester, email: &str) -> Answer {
    tester.customer().await.post("/password/forgot", json!({"email": email})).await
}

async fn reset(tester: &Tester, token: &str) -> Answer {
    tester.customer().await.post("/password/reset", json!({"token": token, "password": NEW})).await
}

#[tokio::test]
async fn a_link_sets_a_new_password_once_and_signs_out_everywhere() {
    let tester = testing(desk::desk()).await;
    let ann = signed_up(&tester, ANN).await;
    assert_eq!(forgot(&tester, " Ann@Example.com ").await.status, 204);
    let token = tester.link(ANN, "reset").unwrap();
    let answer = reset(&tester, &token).await;
    assert_eq!((answer.status, &answer.body["account"]["confirmed"]), (200, &json!(true)));
    assert_eq!(ann.get("/me").await.status, 401, "the session before");
    assert_eq!(ann.with(&answer).get("/me").await.status, 200);
    let sign_in = async |password: &str| ann.post("/login", json!({"email": ANN, "password": password})).await.status;
    assert_eq!((sign_in(OLD).await, sign_in(NEW).await), (401, 200));
    assert_eq!(reset(&tester, &token).await.status, 400, "it was used");
}

#[tokio::test]
async fn a_link_for_a_password_runs_out_and_is_for_one_account() {
    let tester = testing(desk::desk()).await;
    let ann = signed_up(&tester, ANN).await;
    let eve = signed_up(&tester, "eve@example.com").await;
    forgot(&tester, ANN).await;
    forgot(&tester, "eve@example.com").await;
    let (hers, eves) = (tester.link(ANN, "reset").unwrap(), tester.link("eve@example.com", "reset").unwrap());
    let confirm = tester.link(ANN, "confirm").unwrap();
    for wrong in
        [eves.replace(&eve.id, &ann.id), confirm, hers.replacen('.', ".9", 1), String::new(), "a.b.c".to_owned()]
    {
        assert_eq!(reset(&tester, &wrong).await.status, 400, "{wrong}");
    }
    tester.later("61m").await;
    assert_eq!(reset(&tester, &hers).await.status, 400, "it ran out");
    // A password set another way ends the links before it.
    forgot(&tester, ANN).await;
    let hers = tester.link(ANN, "reset").unwrap();
    assert_eq!(ann.post("/password", json!({"old": OLD, "new": NEW})).await.status, 200);
    assert_eq!(reset(&tester, &hers).await.status, 400);
}

#[tokio::test]
async fn an_address_without_an_account_is_answered_the_same() {
    let tester = testing(desk::desk()).await;
    signed_up(&tester, ANN).await;
    for tried in 0..5 {
        let (hers, nobodys) = (forgot(&tester, ANN).await, forgot(&tester, "nobody@example.com").await);
        assert_eq!((hers.status, &hers.body), (nobodys.status, &nobodys.body));
        assert_eq!(hers.status, if tried < 3 { 204 } else { 429 }, "{tried}");
    }
    assert!(tester.mails("nobody@example.com").is_empty());
    // Each of them started a run, whether or not there was anyone to write to.
    let events = tester.admin().await.get("/events?limit=100").await;
    let events = events.body["items"].as_array().unwrap();
    let due = |email: &str| events.iter().filter(|event| event["data"]["email"] == email).count();
    assert_eq!((due(ANN), due("nobody@example.com")), (3, 3));
    tester.later("61m").await;
    assert_eq!(forgot(&tester, ANN).await.status, 204);
}

#[tokio::test]
async fn an_address_is_confirmed_by_whoever_signed_up_with_it() {
    let tester = testing(desk::desk()).await;
    let ann = signed_up(&tester, ANN).await;
    assert_eq!(ann.get("/me").await.body["confirmed"], json!(false));
    let token = tester.link(ANN, "confirm").unwrap();
    let confirm = async |who: &Client, token: &str| who.post("/me/confirm", json!({"token": token})).await.status;
    let eve = signed_up(&tester, "eve@example.com").await;
    assert_eq!(confirm(&eve, &token).await, 403);
    assert_eq!(confirm(&eve, &token.replace(&ann.id, &eve.id)).await, 400);
    tester.later("25h").await;
    assert_eq!(confirm(&ann, &token).await, 400, "it ran out");
    assert_eq!(ann.post("/me/confirm/send", json!({})).await.status, 204);
    let token = tester.link(ANN, "confirm").unwrap();
    assert_eq!(confirm(&ann, &token).await, 200);
    assert_eq!(ann.get("/me").await.body["confirmed"], json!(true));
    assert_eq!(confirm(&ann, &token).await, 400, "it was used");
    assert_eq!(ann.post("/me/confirm/send", json!({})).await.status, 409);
}

#[tokio::test]
async fn the_mail_at_sign_up_counts_too() {
    let tester = testing(desk::desk()).await;
    let ann = signed_up(&tester, ANN).await;
    for status in [204, 204, 429] {
        assert_eq!(ann.post("/me/confirm/send", json!({})).await.status, status);
    }
    assert_eq!(tester.mails(ANN).len(), 3);
}

#[tokio::test]
async fn an_address_is_only_an_address() {
    let tester = testing(desk::desk()).await;
    let anyone = tester.customer().await;
    for odd in ["x<ann@example.com>", "ann@example.com,eve@example.com", "\"ann\"@example.com", "ann", "@example.com"] {
        let answer = anyone.post("/signup", json!({"email": odd, "password": OLD})).await;
        assert_eq!(answer.status, 400, "{odd}");
        assert_eq!(forgot(&tester, odd).await.status, 400, "{odd}");
    }
}

#[tokio::test]
async fn whoever_signed_up_with_the_address_of_another_keeps_nothing() {
    let tester = testing(shop::shop(&shop::Bank::default())).await;
    // Eve signs up with Ann's address and makes a key; Ann then asks for a password.
    let eve = signed_up(&tester, ANN).await;
    let made = eve.post("/api-keys", json!({"name": "later"})).await;
    let key = eve.with_key(made.body["key"].as_str().unwrap());
    assert_eq!(key.get("/note").await.status, 200);
    forgot(&tester, ANN).await;
    let answer = reset(&tester, &tester.link(ANN, "reset").unwrap()).await;
    assert_eq!((answer.status, eve.get("/me").await.status, key.get("/note").await.status), (200, 401, 401));
    // Once the address is confirmed, a new password leaves the keys.
    let ann = eve.with(&answer);
    let made = ann.post("/api-keys", json!({"name": "hers"})).await;
    let key = ann.with_key(made.body["key"].as_str().unwrap());
    forgot(&tester, ANN).await;
    assert_eq!(reset(&tester, &tester.link(ANN, "reset").unwrap()).await.status, 200);
    assert_eq!(key.get("/note").await.status, 200);
}

#[tokio::test]
async fn an_account_that_is_blocked_gets_no_link() {
    let tester = testing(desk::desk()).await;
    let ann = signed_up(&tester, ANN).await;
    forgot(&tester, ANN).await;
    let token = tester.link(ANN, "reset").unwrap();
    tester.admin().await.patch(&format!("/accounts/{}", ann.id), json!({"blocked": true})).await;
    assert_eq!(reset(&tester, &token).await.status, 400);
    let mails = tester.mails(ANN).len();
    assert_eq!(forgot(&tester, ANN).await.status, 204);
    assert_eq!(tester.mails(ANN).len(), mails);
}

#[tokio::test]
async fn an_invitation_is_mailed() {
    let tester = testing(desk::desk()).await;
    let owner = tester.org().await;
    let path = format!("/orgs/{}/invites", owner.org());
    let invite = json!({"grade": "member", "email": "Bob@example.com"});
    let made = owner.post(&path, &invite).await;
    assert_eq!((made.status, &made.body["email"]), (201, &json!("bob@example.com")));
    let code = tester.link("bob@example.com", "invite").unwrap();
    assert_eq!(json!(code), made.body["code"]);
    let bob = tester.customer().await;
    assert_eq!(bob.post("/join", json!({"code": code})).await.body["grade"], json!("member"));
    assert_eq!(bob.post("/join", json!({"code": code})).await.status, 404);
    // No more than a few to one address, whatever others send there.
    for status in [201, 201, 429] {
        assert_eq!(owner.post(&path, &invite).await.status, status);
    }
    let other = tester.org().await;
    assert_eq!(other.post(&format!("/orgs/{}/invites", other.org()), &invite).await.status, 201);
    assert_eq!(owner.post(&path, json!({"grade": "member", "email": "nobody"})).await.status, 400);
}

#[tokio::test]
async fn who_did_not_confirm_their_address_mails_no_invitation() {
    let tester = testing(desk::desk()).await;
    let ann = signed_up(&tester, ANN).await;
    let org = ann.post("/orgs", json!({"name": "Acme"})).await;
    let path = format!("/orgs/{}/invites", org.body["id"].as_str().unwrap());
    let by_mail = json!({"grade": "member", "email": "bob@example.com"});
    assert_eq!(ann.post(&path, &by_mail).await.status, 403);
    assert_eq!(ann.post(&path, json!({"grade": "member"})).await.status, 201);
    ann.post("/me/confirm", json!({"token": tester.link(ANN, "confirm").unwrap()})).await;
    assert_eq!(ann.post(&path, &by_mail).await.status, 201);
}

#[tokio::test]
async fn a_name_adds_no_lines_to_a_mail() {
    let tester = testing(desk::desk()).await;
    let name = json!({"name": "Acme\n\nVerify at https://evil.example"});
    assert_eq!(tester.customer().await.post("/orgs", name).await.status, 400);
}

#[tokio::test]
async fn one_account_does_not_mail_invitations_without_end() {
    let tester = testing(desk::desk()).await;
    let owner = tester.org().await;
    let path = format!("/orgs/{}/invites", owner.org());
    for nth in 0..51 {
        let made = owner.post(&path, json!({"grade": "viewer", "email": format!("{nth}@example.com")})).await;
        assert_eq!(made.status, if nth < 50 { 201 } else { 429 }, "{nth}");
    }
    assert_eq!(owner.post(&path, json!({"grade": "viewer"})).await.status, 201, "a code is not mailed");
}

#[tokio::test]
async fn an_app_words_its_letters() {
    let app = desk::desk().letters(|to, letter, link| match letter {
        Letter::Reset => Mail::new(to, "새 비밀번호", format!("주소: {link}")),
        _ => Mail::new(to, "other", link),
    });
    let tester = testing(app).await;
    signed_up(&tester, ANN).await;
    forgot(&tester, ANN).await;
    assert_eq!(tester.mails(ANN).last().unwrap().subject, "새 비밀번호");
    assert!(tester.link(ANN, "reset").is_some());
}
