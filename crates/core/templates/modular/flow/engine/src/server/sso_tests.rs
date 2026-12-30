//! Signing in with a provider, against one that runs here.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};
use url::Url;

use super::oidc::{Asked, Oidc, Provider, sound_url};
use super::tester::{Answer, Client, Tester};
use crate::app::App;
use crate::sso::Sso;

pub(super) const ANN: &str = "ann@example.com";
pub(super) const PASSWORD: &str = "a long password";

/// A key pair of a provider, and what it publishes of it.
struct Pair {
    key: EncodingKey,
    public: Jwk,
}

impl Pair {
    fn new(kid: &str) -> Self {
        let pair = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new()).unwrap();
        let key = EncodingKey::from_ec_der(pair.as_ref());
        let mut public = Jwk::from_encoding_key(&key, Algorithm::ES256).unwrap();
        public.common.key_id = Some(kid.to_owned());
        Self { key, public }
    }

    fn sign(&self, claims: &Value) -> String {
        let header = Header { kid: self.public.common.key_id.clone(), ..Header::new(Algorithm::ES256) };
        jsonwebtoken::encode(&header, claims, &self.key).unwrap()
    }
}

/// What someone was let in with: the address they were asked at, and the token for the code.
struct Grant {
    asked: HashMap<String, String>,
    token: String,
}

pub(super) struct Provides {
    pub issuer: String,
    pair: Mutex<Pair>,
    grants: Mutex<HashMap<String, Grant>>,
    /// Whether it takes the secret in the form rather than in a header.
    in_form: bool,
    /// How often it was asked for a token, and what it says of itself.
    tokens: AtomicUsize,
    looks: AtomicUsize,
    /// Whether it answers nothing but errors.
    down: AtomicBool,
    /// Whether it takes codes and never answers.
    pub mute: AtomicBool,
}

pub(super) type Fake = Arc<Provides>;

pub(super) async fn provider(in_form: bool) -> Fake {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let fake = Arc::new(Provides {
        issuer,
        pair: Mutex::new(Pair::new("one")),
        grants: Mutex::default(),
        in_form,
        tokens: AtomicUsize::new(0),
        looks: AtomicUsize::new(0),
        down: AtomicBool::new(false),
        mute: AtomicBool::new(false),
    });
    let router = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/keys", get(async |State(fake): State<Fake>| Json(json!({"keys": [fake.pair.lock().unwrap().public]}))))
        .route("/token", post(token))
        .with_state(Arc::clone(&fake));
    tokio::spawn(async move { axum::serve(listener, router).await });
    fake
}

async fn discovery(State(fake): State<Fake>) -> Result<Json<Value>, StatusCode> {
    fake.looks.fetch_add(1, Ordering::SeqCst);
    if fake.down.load(Ordering::SeqCst) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let at = |path: &str| format!("{}/{path}", fake.issuer);
    let ways = if fake.in_form { vec!["client_secret_basic", "client_secret_post"] } else { vec![] };
    Ok(Json(json!({
        "issuer": fake.issuer, "authorization_endpoint": at("authorize"), "token_endpoint": at("token"),
        "jwks_uri": at("keys"), "token_endpoint_auth_methods_supported": ways,
    })))
}

/// Gives the token for a code, once, to who asked for it and shows it.
async fn token(State(fake): State<Fake>, headers: HeaderMap, body: Bytes) -> (StatusCode, Json<Value>) {
    fake.tokens.fetch_add(1, Ordering::SeqCst);
    if fake.mute.load(Ordering::SeqCst) {
        std::future::pending::<()>().await;
    }
    let given: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
    let refused = |why: &str| (StatusCode::BAD_REQUEST, Json(json!({"error": why})));
    let known = if fake.in_form {
        given.get("client_id").is_some_and(|id| id == "test") && given["client_secret"] == "a secret"
    } else {
        // `test:a+secret`
        headers.get(header::AUTHORIZATION).is_some_and(|value| value == "Basic dGVzdDphK3NlY3JldA==")
    };
    let Some(grant) = fake.grants.lock().unwrap().remove(&given["code"]).filter(|_| known) else {
        return refused("invalid_client");
    };
    let shown = super::digest(&given["code_verifier"]) == grant.asked["code_challenge"];
    if !shown || given["redirect_uri"] != grant.asked["redirect_uri"] || given["grant_type"] != "authorization_code" {
        return refused("invalid_grant");
    }
    (StatusCode::OK, Json(json!({"id_token": grant.token, "access_token": "x", "token_type": "Bearer"})))
}

impl Provides {
    /// Lets someone in at `page` with a token that says `claims` besides the usual, and
    /// returns what the browser comes back with.
    pub fn lets_in(&self, page: &str, claims: &Value) -> String {
        let asked = asked_at(page);
        let mut said = json!({
            "iss": self.issuer, "aud": "test", "sub": "1", "nonce": asked["nonce"], "email": ANN,
            "email_verified": true, "exp": now() + 300, "iat": now(),
        });
        said.as_object_mut().unwrap().extend(claims.as_object().unwrap().clone());
        let token = self.pair.lock().unwrap().sign(&said);
        self.gives(asked, token)
    }

    fn gives(&self, asked: HashMap<String, String>, token: String) -> String {
        let (code, state) = (super::random().unwrap(), asked["state"].clone());
        self.grants.lock().unwrap().insert(code.clone(), Grant { asked, token });
        format!("code={code}&state={state}")
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn asked_at(page: &str) -> HashMap<String, String> {
    Url::parse(page).unwrap().query_pairs().into_owned().collect()
}

fn app(yaml: &str, fake: &Provides) -> App {
    App::new(&format!("name: p\nroles: [user]\n{yaml}")).sso(Sso::new("fake", "Fake", &fake.issuer)).app_link("desk")
}

async fn open(yaml: &str) -> (Tester, Fake, Client) {
    let fake = provider(false).await;
    let tester = Tester::new(app(yaml, &fake));
    let anyone = tester.customer().await.signed_out();
    (tester, fake, anyone)
}

/// The page to sign in at, and the secret.
async fn begun(anyone: &Client) -> (String, String) {
    let begun = anyone.post("/sso/fake", json!({})).await;
    assert_eq!(begun.status, 200, "{begun:?}");
    let said = |name: &str| begun.body[name].as_str().unwrap().to_owned();
    (said("url"), said("secret"))
}

/// Where the browser is sent on to, or how it is turned away.
async fn onward(anyone: &Client, answer: &str) -> Result<String, u16> {
    let path = format!("/sso/fake/callback?{answer}");
    let response = anyone.asked("GET", &path, &Value::Null, None).await;
    let location = response.headers().get(header::LOCATION).map(|value| value.to_str().unwrap().to_owned());
    location.ok_or(response.status().as_u16())
}

async fn traded(anyone: &Client, onward: &str, secret: &str) -> Answer {
    let token = onward.strip_prefix("https://app.test/#sso=").unwrap_or_else(|| panic!("{onward}"));
    anyone.post("/sso", json!({"token": token, "secret": secret})).await
}

/// All of it: who is signed in, or why nobody is.
async fn through(anyone: &Client, fake: &Provides, claims: Value) -> Result<Answer, String> {
    let (page, secret) = begun(anyone).await;
    let onward = onward(anyone, &fake.lets_in(&page, &claims)).await.unwrap();
    if let Some(error) = onward.strip_prefix("https://app.test/#sso-error=") {
        return Err(error.to_owned());
    }
    let answer = traded(anyone, &onward, &secret).await;
    if answer.status == 200 { Ok(answer) } else { Err(answer.body["error"].as_str().unwrap().to_owned()) }
}

fn id(answer: &Answer) -> &str {
    answer.body["account"]["id"].as_str().unwrap_or_else(|| panic!("{answer:?}"))
}

#[tokio::test]
async fn someone_new_gets_an_account_and_has_it_the_next_time() {
    for in_form in [true, false] {
        let fake = provider(in_form).await;
        let tester = Tester::new(app("", &fake));
        let anyone = tester.customer().await.signed_out();
        assert_eq!(anyone.get("/sso").await.body, json!({"items": [{"name": "fake", "label": "Fake"}]}));
        let first = through(&anyone, &fake, json!({})).await.unwrap();
        assert_eq!((first.status, &first.body["account"]["confirmed"]), (200, &json!(true)));
        assert_eq!(anyone.with(&first).get("/me").await.body["email"], json!(ANN));
        // It is the same person even if the provider has another address for them by now.
        let again = through(&anyone, &fake, json!({"email": "ann@example.org"})).await.unwrap();
        assert_eq!(id(&again), id(&first));
        let other = through(&anyone, &fake, json!({"sub": "2", "email": "bob@example.com"})).await.unwrap();
        assert_ne!(id(&other), id(&first));
        // There is no password to sign in with.
        for password in ["", PASSWORD] {
            assert_eq!(anyone.post("/login", json!({"email": ANN, "password": password})).await.status, 401);
        }
    }
}

#[tokio::test]
async fn an_account_whose_address_is_confirmed_is_kept_as_it_is() {
    let (tester, fake, anyone) = open("").await;
    let ann = anyone.with(&anyone.post("/signup", json!({"email": ANN, "password": PASSWORD})).await);
    ann.post("/me/confirm", json!({"token": tester.link(ANN, "confirm").unwrap()})).await;
    let signed_in = through(&anyone, &fake, json!({})).await.unwrap();
    assert_eq!(id(&signed_in), ann.id);
    assert_eq!(ann.get("/me").await.status, 200);
    assert_eq!(anyone.post("/login", json!({"email": ANN, "password": PASSWORD})).await.status, 200);
}

#[tokio::test]
async fn whoever_signed_up_with_the_address_before_is_put_out() {
    let (_tester, fake, anyone) = open("").await;
    let eve = anyone.with(&anyone.post("/signup", json!({"email": ANN, "password": PASSWORD})).await);
    let made = eve.post("/api-keys", json!({"name": "later"})).await;
    let key = eve.with_key(made.body["key"].as_str().unwrap());
    assert_eq!(key.get("/runs/none").await.status, 404);
    let ann = through(&anyone, &fake, json!({})).await.unwrap();
    assert_eq!(id(&ann), eve.id);
    assert_eq!((eve.get("/me").await.status, key.get("/runs/none").await.status), (401, 401));
    assert_eq!(anyone.post("/login", json!({"email": ANN, "password": PASSWORD})).await.status, 401);
    assert_eq!(anyone.with(&ann).get("/me").await.status, 200);
}

#[tokio::test]
async fn nothing_changes_until_who_began_it_trades_the_token() {
    let (_tester, fake, anyone) = open("").await;
    let bob = anyone.with(&anyone.post("/signup", json!({"email": ANN, "password": PASSWORD})).await);
    // A page that someone else opened for them has them come back signed in at the provider.
    let (page, _) = begun(&anyone).await;
    onward(&anyone, &fake.lets_in(&page, &json!({}))).await.unwrap();
    assert_eq!(bob.get("/me").await.body["confirmed"], json!(false));
    assert_eq!(anyone.post("/login", json!({"email": ANN, "password": PASSWORD})).await.status, 200);
}

#[tokio::test]
async fn an_address_is_confirmed_before_the_account_is_in_an_organization() {
    let (tester, fake, anyone) = open("orgs: [owner, member]\n").await;
    let owner = tester.org().await;
    let code = || async {
        let invites = format!("/orgs/{}/invites", owner.org());
        json!({"code": owner.post(&invites, json!({"grade": "member"})).await.body["code"]})
    };
    // Whoever signs up with the address of another cannot have them in an organization.
    let eve = anyone.with(&anyone.post("/signup", json!({"email": ANN, "password": PASSWORD})).await);
    assert_eq!(eve.post("/orgs", json!({"name": "trap"})).await.status, 403);
    assert_eq!(eve.post("/join", code().await).await.status, 403);
    let ann = anyone.with(&through(&anyone, &fake, json!({})).await.unwrap());
    assert_eq!(ann.get("/orgs").await.body["items"], json!([]));
    assert_eq!(ann.post("/orgs", json!({"name": "own"})).await.status, 201);
    assert_eq!(ann.post("/join", code().await).await.status, 201);
}

#[tokio::test]
async fn no_provider_opens_the_account_of_an_admin_by_its_email() {
    let (tester, fake, anyone) = open("").await;
    let account = json!({"email": ANN, "password": PASSWORD, "role": "admin"});
    assert_eq!(tester.admin().await.post("/accounts", account).await.status, 201);
    assert!(through(&anyone, &fake, json!({})).await.unwrap_err().contains("an admin"));
    // It keeps its password.
    assert_eq!(anyone.post("/login", json!({"email": ANN, "password": PASSWORD})).await.status, 200);
}

#[tokio::test]
async fn an_address_that_the_provider_does_not_vouch_for_counts_for_nothing() {
    let (_tester, fake, anyone) = open("").await;
    for claims in [
        json!({"email_verified": false}),
        json!({"email_verified": "false"}),
        json!({"email_verified": null}),
        json!({"email": null}),
        json!({"email": "x<ann@example.com>"}),
    ] {
        let why = through(&anyone, &fake, claims.clone()).await.unwrap_err();
        assert!(why.contains("does not say"), "{claims}: {why}");
    }
    assert_eq!(through(&anyone, &fake, json!({"email_verified": "true"})).await.unwrap().status, 200);
}

#[tokio::test]
async fn a_token_that_is_not_for_this_sign_in_signs_nobody_in() {
    let (_tester, fake, anyone) = open("").await;
    for claims in [
        json!({"nonce": "of another"}),
        json!({"nonce": null}),
        json!({"aud": "another app"}),
        json!({"aud": ["test", "another app"]}),
        json!({"aud": ["test", "another app"], "azp": "another app"}),
        json!({"iss": "https://example.com"}),
        json!({"exp": now() - 120}),
        json!({"exp": null}),
        json!({"sub": ""}),
    ] {
        assert_eq!(through(&anyone, &fake, claims.clone()).await.unwrap_err(), "failed", "{claims}");
    }
    let both = json!({"aud": ["test", "another app"], "azp": "test"});
    assert_eq!(through(&anyone, &fake, both).await.unwrap().status, 200);
}

#[tokio::test]
async fn a_token_that_the_provider_did_not_sign_signs_nobody_in() {
    let (_tester, fake, anyone) = open("").await;
    let claims = |asked: &HashMap<String, String>| {
        json!({"iss": fake.issuer, "aud": "test", "sub": "1", "nonce": asked["nonce"], "email": ANN,
               "email_verified": true, "exp": now() + 300})
    };
    let forged: [&dyn Fn(&Value) -> String; 4] = [
        // Another key under the same name, and under one that is not known.
        &|claims| Pair::new("one").sign(claims),
        &|claims| Pair::new("two").sign(claims),
        // Not signed at all, and with what everyone can read as the secret.
        &|claims| {
            let part = |value: &Value| super::base64url(value.to_string().as_bytes());
            format!("{}.{}.", part(&json!({"alg": "none"})), part(claims))
        },
        &|claims| {
            let public = serde_json::to_vec(&fake.pair.lock().unwrap().public).unwrap();
            let header = Header { kid: Some("one".to_owned()), ..Header::new(Algorithm::HS256) };
            jsonwebtoken::encode(&header, claims, &EncodingKey::from_secret(&public).unwrap()).unwrap()
        },
    ];
    for (nth, forge) in forged.into_iter().enumerate() {
        let (page, _) = begun(&anyone).await;
        let asked = asked_at(&page);
        let token = forge(&claims(&asked));
        let onward = onward(&anyone, &fake.gives(asked, token)).await.unwrap();
        assert_eq!(onward, "https://app.test/#sso-error=failed", "{nth}");
    }
}

#[tokio::test]
async fn an_answer_counts_only_for_what_was_asked_here() {
    let (tester, fake, anyone) = open("").await;
    let (page, _) = begun(&anyone).await;
    let answer = fake.lets_in(&page, &json!({}));
    let state = asked_at(&page)["state"].clone();
    // Another state than was signed, none, and one signed for something else.
    let other = answer.replace("state=fake.web", "state=fake.app");
    for odd in [other.as_str(), "code=x", "code=x&state=fake.web.9999999999999.a.b.c", ""] {
        assert_eq!(onward(&anyone, odd).await, Err(400), "{odd}");
    }
    let error = |answer: Result<String, u16>| answer.unwrap().rsplit_once("sso-error=").unwrap().1.to_owned();
    assert_eq!(error(onward(&anyone, &format!("error=access_denied&state={state}")).await), "cancelled");
    assert_eq!(error(onward(&anyone, &format!("{answer}&iss=https://example.com")).await), "failed");
    assert_eq!(error(onward(&anyone, &format!("code=made-up&state={state}")).await), "failed");
    // One sign-in has the provider asked once.
    assert_eq!(error(onward(&anyone, &answer).await), "failed", "it was answered before");
    assert_eq!(fake.tokens.load(Ordering::SeqCst), 1);
    let answer = fake.lets_in(&begun(&anyone).await.0, &json!({}));
    tester.later("11m").await;
    assert_eq!(error(onward(&anyone, &answer).await), "failed", "it took too long");
}

#[tokio::test]
async fn an_answer_counts_only_where_its_provider_sends_people_back_to() {
    let (fake, other) = (provider(false).await, provider(false).await);
    let anyone =
        Tester::new(app("", &fake).sso(Sso::new("other", "Other", &other.issuer))).customer().await.signed_out();
    let answer = fake.lets_in(&begun(&anyone).await.0, &json!({}));
    let path = format!("/sso/other/callback?{answer}");
    assert_eq!(anyone.asked("GET", &path, &Value::Null, None).await.status(), 400);
    assert!(onward(&anyone, &answer).await.unwrap().contains("#sso="));
}

#[tokio::test]
async fn what_the_browser_comes_back_with_is_worth_nothing_without_the_secret() {
    let (tester, fake, anyone) = open("").await;
    let (page, secret) = begun(&anyone).await;
    let (_, others) = begun(&anyone).await;
    let back = onward(&anyone, &fake.lets_in(&page, &json!({}))).await.unwrap();
    for wrong in [others.as_str(), ""] {
        assert_eq!(traded(&anyone, &back, wrong).await.status, 400);
    }
    let signed_in = traded(&anyone, &back, &secret).await;
    assert_eq!(signed_in.status, 200);
    // A session is no such token, nor the other way round.
    let session = signed_in.body["token"].as_str().unwrap();
    assert_eq!(anyone.post("/sso", json!({"token": session, "secret": secret})).await.status, 400);
    assert_eq!(anyone.with_key(back.rsplit_once('=').unwrap().1).get("/me").await.status, 401);
    tester.later("3m").await;
    assert_eq!(traded(&anyone, &back, &secret).await.status, 400, "it ran out");
}

#[tokio::test]
async fn who_is_blocked_or_has_no_account_where_only_admins_open_them_stays_out() {
    let (tester, fake, anyone) = open("signup: closed\n").await;
    assert!(through(&anyone, &fake, json!({})).await.unwrap_err().contains("ask an admin"));
    let admin = tester.admin().await;
    let account = json!({"email": ANN, "password": PASSWORD, "role": "user"});
    let opened = admin.post("/accounts", account).await;
    let signed_in = through(&anyone, &fake, json!({})).await.unwrap();
    assert_eq!(id(&signed_in), opened.body["id"].as_str().unwrap());
    // Between coming back and trading, and after.
    let (page, secret) = begun(&anyone).await;
    let back = onward(&anyone, &fake.lets_in(&page, &json!({}))).await.unwrap();
    admin.patch(&format!("/accounts/{}", id(&signed_in)), json!({"blocked": true})).await;
    assert_eq!(traded(&anyone, &back, &secret).await.status, 403);
    for sub in ["1", "2"] {
        assert!(through(&anyone, &fake, json!({"sub": sub})).await.unwrap_err().contains("blocked"));
    }
}

#[tokio::test]
async fn two_at_once_get_one_account() {
    let (_tester, fake, anyone) = open("").await;
    let (one, other) = tokio::join!(through(&anyone, &fake, json!({})), through(&anyone, &fake, json!({})));
    assert_eq!(id(&one.unwrap()), id(&other.unwrap()));
}

#[tokio::test]
async fn an_installed_app_is_opened_by_its_scheme() {
    let (_tester, fake, anyone) = open("").await;
    let begun = anyone.post("/sso/fake", json!({"app": true})).await;
    let back = onward(&anyone, &fake.lets_in(begun.body["url"].as_str().unwrap(), &json!({}))).await.unwrap();
    let token = back.strip_prefix("desk://sso?sso=").unwrap_or_else(|| panic!("{back}"));
    let signed_in = anyone.post("/sso", json!({"token": token, "secret": begun.body["secret"]})).await;
    assert_eq!(signed_in.status, 200);

    // Or by an address that its domain gives to it.
    let linked = app("", &fake).app_link("https://app.test/open");
    let anyone = Tester::new(linked).customer().await;
    let begun = anyone.post("/sso/fake", json!({"app": true})).await;
    let back = onward(&anyone, &fake.lets_in(begun.body["url"].as_str().unwrap(), &json!({}))).await.unwrap();
    assert!(back.starts_with("https://app.test/open#sso="), "{back}");

    let without = App::new("name: p\nroles: [user]\n").sso(Sso::new("fake", "Fake", &fake.issuer));
    let anyone = Tester::new(without).customer().await;
    assert_eq!(anyone.post("/sso/fake", json!({"app": true})).await.status, 400);
}

#[tokio::test]
async fn new_keys_of_a_provider_are_asked_for() {
    let fake = provider(false).await;
    let mut oidc = Oidc::new().unwrap();
    let by = Provider { issuer: fake.issuer.clone(), id: "test".to_owned(), secret: "a secret".to_owned() };
    let asked = Asked { back: "https://app.test/back", nonce: "n", verifier: "v" };
    let page = oidc.page(&by, "s", &asked).await.unwrap();
    *fake.pair.lock().unwrap() = Pair::new("two");
    let code = |answer: String| answer.split(['=', '&']).nth(1).unwrap().to_owned();
    // Not for each token that names another key, though.
    assert!(oidc.identity(&by, &code(fake.lets_in(&page, &json!({}))), &asked).await.is_err());
    oidc.again = Duration::ZERO;
    let who = oidc.identity(&by, &code(fake.lets_in(&page, &json!({}))), &asked).await.unwrap();
    assert_eq!((who.subject.as_str(), who.email.as_deref(), who.verified), ("1", Some(ANN), true));
}

#[tokio::test]
async fn a_provider_is_asked_once_for_many_and_not_at_once_again_if_it_fails() {
    let fake = provider(false).await;
    let mut oidc = Oidc::new().unwrap();
    let by = Provider { issuer: fake.issuer.clone(), id: "test".to_owned(), secret: "a secret".to_owned() };
    let asked = Asked { back: "https://app.test/back", nonce: "n", verifier: "v" };
    let looks = || fake.looks.load(Ordering::SeqCst);
    fake.down.store(true, Ordering::SeqCst);
    let (one, other) = tokio::join!(oidc.page(&by, "s", &asked), oidc.page(&by, "s", &asked));
    assert!(one.is_err() && other.is_err());
    assert_eq!(looks(), 1);

    fake.down.store(false, Ordering::SeqCst);
    oidc = Oidc::new().unwrap();
    let (one, other) = tokio::join!(oidc.page(&by, "s", &asked), oidc.page(&by, "s", &asked));
    assert_eq!((one.is_ok(), other.is_ok(), looks()), (true, true, 2));
    // What it said before serves on while it fails.
    fake.down.store(true, Ordering::SeqCst);
    oidc.again = Duration::ZERO;
    *fake.pair.lock().unwrap() = Pair::new("two");
    let page = oidc.page(&by, "s", &asked).await.unwrap();
    let code = fake.lets_in(&page, &json!({})).split(['=', '&']).nth(1).unwrap().to_owned();
    assert!(oidc.identity(&by, &code, &asked).await.unwrap_err().contains("a key it does not name"));
    assert_eq!(looks(), 3);
}

#[tokio::test]
async fn a_provider_that_does_not_answer_does_not_hold_up_another() {
    let (mute, fake, oidc) = (provider(false).await, provider(false).await, Arc::new(Oidc::new().unwrap()));
    mute.mute.store(true, Ordering::SeqCst);
    let by =
        |fake: &Fake| Provider { issuer: fake.issuer.clone(), id: "test".to_owned(), secret: "a secret".to_owned() };
    let asked = Asked { back: "https://app.test/back", nonce: "n", verifier: "v" };
    let held = tokio::spawn({
        let (oidc, by) = (Arc::clone(&oidc), by(&mute));
        async move { futures_util::future::join_all((0..400).map(|_| oidc.identity(&by, "junk", &asked))).await.len() }
    });
    while mute.tokens.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    let asked = Asked { back: "https://app.test/back", nonce: "n", verifier: "v" };
    let page = oidc.page(&by(&fake), "s", &asked).await.unwrap();
    let code = fake.lets_in(&page, &json!({})).split(['=', '&']).nth(1).unwrap().to_owned();
    assert!(oidc.identity(&by(&fake), &code, &asked).await.is_ok());
    held.abort();
}

#[test]
fn a_provider_is_only_asked_over_tls() {
    for sound in ["https://accounts.example.com", "http://localhost:9000/a", "http://127.0.0.1:1", "http://[::1]:1"] {
        assert!(sound_url(sound).is_ok(), "{sound}");
    }
    for odd in ["http://accounts.example.com", "http://localhost.example.com", "ftp://a.b", "accounts.example.com"] {
        assert!(sound_url(odd).is_err(), "{odd}");
    }
}
