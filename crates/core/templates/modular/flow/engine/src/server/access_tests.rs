//! Who gets at what, for every route there is and everyone who may ask. A route
//! that is not in the table fails the test.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::auth::IN_ORG;
use super::http;
use super::schema;
use super::tester::{Client, Tester};
use crate::access::membership;
use crate::store::{Batch, Doc, Event, Key, Listed, Memory, Old, Store, Stored, Told};
use crate::tx::Tx;
use crate::usage::{Usage, UsageHour};

#[path = "../../tests/common/desk.rs"]
mod desk;

/// Those who ask, in the order of the columns below. The key is one of the first
/// organization with the grade of a member.
const WHO: [&str; 8] = ["owner", "member", "viewer", "owner of another", "of none", "put out", "admin", "key"];

/// What each is answered at `method path` when it is for the first organization.
fn expected(method: &str, path: &str) -> Option<[u16; 8]> {
    let anyone = |status| [status; 8];
    let all = |status| [status, status, status, status, status, status, status, 403];
    let admin = |status| [403, 403, 403, 403, 403, 403, status, 403];
    let members = |status| [status, status, status, 404, 404, 404, status, status];
    let writers = |status| [status, status, 403, 404, 404, 404, status, status];
    let owners = |status| [status, 403, 403, 404, 404, 404, status, 403];
    let asked = |status, key| [status, 404, 404, 404, 404, 404, status, key];
    let one_of_another = |status| [404, 404, 404, 404, 404, 404, status, 403];
    Some(match (method, path.strip_prefix("/orgs/{org}").filter(|rest| !rest.is_empty()).unwrap_or(path)) {
        ("GET", "/openapi.json") => anyone(200),
        ("GET", "/me" | "/orgs" | "/note") => all(200),
        ("POST", "/signup" | "/login" | "/password/reset") => anyone(400),
        ("POST", "/password/forgot") => anyone(204),
        ("POST", "/me/confirm") => all(400),
        ("POST", "/me/confirm/send") => all(409),
        ("GET", "/sso") => anyone(200),
        ("POST", "/sso") => anyone(400),
        ("POST", "/sso/{provider}") | ("GET", "/sso/{provider}/callback") => anyone(404),
        ("POST", "/logout") => all(204),
        ("POST", "/password") => all(403),
        ("GET", "/accounts" | "/events") | ("PATCH", "/accounts/{id}") => admin(200),
        ("POST", "/accounts") => admin(201),
        ("POST", "/signals") => admin(404),
        ("POST", "/hooks/{name}") => anyone(404),
        ("POST", "/orgs" | "/note") => all(201),
        ("POST", "/stray") => all(422),
        ("POST", "/help") => all(202),
        ("GET", "/note/{p1}" | "/note/{p1}/history") | ("PATCH", "/note/{p1}") => one_of_another(200),
        ("DELETE", "/note/{p1}") => one_of_another(204),

        ("GET", "/orgs/{org}" | "/members" | "/tasks") => [200, 200, 200, 404, 404, 404, 200, 403],
        ("PATCH", "/orgs/{org}" | "/members/{p1}") | ("GET", "/invites" | "/api-keys") => owners(200),
        ("DELETE", "/members/{p1}" | "/invites/{p1}" | "/api-keys/{p1}") => owners(204),
        ("POST", "/invites" | "/api-keys") => owners(201),
        ("GET", "/provider") => owners(200),
        // Without an address of a provider, and with none there.
        ("PUT", "/provider") => owners(400),
        ("DELETE", "/provider") => owners(404),
        ("POST", "/join") => [409, 409, 409, 201, 201, 201, 201, 403],

        ("GET", "/project" | "/project/{p1}" | "/project/{p1}/history") => members(200),
        ("GET", "/log" | "/log/{p1}" | "/log/{p1}/history") => members(200),
        ("POST", "/project") => writers(201),
        ("PATCH", "/project/{p1}") => writers(200),
        ("DELETE", "/project/{p1}") => writers(204),
        ("GET", "/secret" | "/secret/{p1}" | "/secret/{p1}/history") | ("PATCH", "/secret/{p1}") => owners(200),
        ("POST", "/secret") => owners(201),
        ("DELETE", "/secret/{p1}") => owners(204),

        ("POST", "/project/{p1}/archive") => writers(200),
        ("POST", "/project/{p1}/look" | "/reach") => members(200),
        ("POST", "/delete" | "/slow") => writers(202),
        ("POST", "/think") => writers(200),
        ("GET", "/runs/{p1}" | "/runs/{p1}/watch") => asked(200, 404),
        ("POST", "/runs/{p1}/{p2}") => asked(202, 403),
        _ => return None,
    })
}

/// Two organizations, everyone who asks and something of each kind.
struct World {
    tester: Tester,
    org: String,
    asking: Vec<Client>,
}

impl World {
    async fn new() -> Self {
        let tester = Tester::new(desk::desk());
        let owner = tester.org().await;
        let org = owner.org().to_owned();
        let (member, viewer) = (tester.member(&owner, "member").await, tester.member(&owner, "viewer").await);
        let put_out = tester.member(&owner, "owner").await;
        owner.delete(&format!("/orgs/{org}/members/{}", put_out.id)).await;
        let others = [tester.org().await, tester.customer().await, put_out, tester.admin().await];
        let key = json!({"name": "k", "grade": "member"});
        let made = owner.post(&format!("/orgs/{org}/api-keys"), key).await;
        let key = member.with_key(made.body["key"].as_str().unwrap());
        let others = others.map(|one| one.within(&org)).into_iter().chain([key]);
        let asking = [owner, member, viewer].into_iter().chain(others).collect();
        Self { tester, org, asking }
    }

    /// `path` with something new of the first organization in its places, and a body.
    async fn filled(&self, path: &str) -> (String, Value) {
        let owner = &self.asking[0];
        let id = |answer: super::Answer| answer.body["id"].as_str().unwrap_or_else(|| panic!("{answer:?}")).to_owned();
        let kind = path.strip_prefix("/orgs/{org}/").unwrap_or(&path[1..]).split('/').next().unwrap();
        let (one, body) = match kind {
            "project" if path.ends_with("archive") || path.ends_with("look") => (desk::project(owner).await, json!({})),
            "project" => (desk::project(owner).await, json!({"name": "y"})),
            "secret" => (id(owner.post("/secret", json!({"text": "s"})).await), json!({"text": "t"})),
            "log" => (format!("made-{}", desk::project(owner).await), Value::Null),
            "note" => {
                (id(self.tester.customer().await.post("/note", json!({"title": "n"})).await), json!({"title": "m"}))
            }
            "runs" => {
                let other = self.tester.member(owner, "owner").await;
                (id(other.post("/delete", json!({})).await), json!({"outcome": "yes"}))
            }
            "members" => (self.tester.member(owner, "viewer").await.id, json!({"grade": "member"})),
            "invites" => {
                let made = owner.post(&format!("/orgs/{}/invites", self.org), json!({"grade": "viewer"})).await;
                (id(made), json!({"grade": "viewer"}))
            }
            "api-keys" => {
                let key = json!({"name": "k", "grade": "viewer"});
                (id(owner.post(&format!("/orgs/{}/api-keys", self.org), &key).await), key)
            }
            "join" => {
                let made = owner.post(&format!("/orgs/{}/invites", self.org), json!({"grade": "viewer"})).await;
                (String::new(), json!({"code": made.body["code"]}))
            }
            "orgs" | "orgs/{org}" => (String::new(), json!({"name": "z"})),
            "accounts" if path.contains("{id}") => (self.tester.customer().await.id, json!({"blocked": true})),
            "accounts" => (String::new(), json!({"email": "a@b.c", "password": "long enough", "role": "clerk"})),
            "sso" => (String::new(), json!({"token": "x", "secret": "y"})),
            "password" if path.ends_with("forgot") => (String::new(), json!({"email": "a@b.c"})),
            "password" if path.ends_with("reset") => (String::new(), json!({"token": "x", "password": "long enough"})),
            "password" => (String::new(), json!({"old": "not it at all", "new": "another one"})),
            "signals" => (String::new(), json!({"name": "none", "ref": "x"})),
            "reach" => (String::new(), json!({"project": "x", "how": "get"})),
            _ => (String::new(), json!({})),
        };
        let path = path.replace("{org}", &self.org).replace("{p1}", &one).replace("{id}", &one);
        (path.replace("{p2}", "sure").replace("{name}", "none"), body)
    }
}

fn every_route() -> Vec<(String, String)> {
    let spec = desk::desk().check().unwrap();
    http::routes(&spec).all
}

#[test]
fn what_is_of_an_organization_is_in_the_openapi_document() {
    let spec = desk::desk().check().unwrap();
    let document = schema::openapi(&spec);
    let shape = |path: &str| {
        path.split('/').map(|part| if part.starts_with('{') { "{}" } else { part }).collect::<Vec<_>>().join("/")
    };
    let told: Vec<(String, String)> = document["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, methods)| {
            methods.as_object().unwrap().keys().map(|method| (method.to_uppercase(), shape(&path["/api".len()..])))
        })
        .collect();
    // Not told of for any app.
    let left_out = |path: &str| path.ends_with("/history") || path.contains("/tasks") || path.contains("/runs/");
    for (method, path) in every_route().iter().filter(|(_, path)| path.starts_with("/orgs") && !left_out(path)) {
        assert!(told.contains(&(method.clone(), shape(path))), "{method} {path}");
    }
    assert!(schema::typescript(&spec).contains("export type Grade = \"owner\" | \"member\" | \"viewer\";"));
}

#[tokio::test]
async fn a_route_of_the_app_takes_a_key_for_its_own_organization_only() {
    let tester = Tester::new(desk::desk());
    let (owner, other) = (tester.org().await, tester.org().await);
    let made = owner.post(&format!("/orgs/{}/api-keys", owner.org()), json!({"name": "k", "grade": "member"})).await;
    let bearer = format!("Bearer {}", made.body["key"].as_str().unwrap());
    let asks = async |org: Option<&str>| {
        let mut headers = HeaderMap::from_iter([(AUTHORIZATION, bearer.parse().unwrap())]);
        if let Some(org) = org {
            headers.insert(IN_ORG, org.parse().unwrap());
        }
        tester.auth.caller_or_key(&headers).await.map(|caller| caller.org().map(str::to_owned))
    };
    assert_eq!(asks(None).await.unwrap().as_deref(), Some(owner.org()));
    assert_eq!(asks(Some(owner.org())).await.unwrap().as_deref(), Some(owner.org()));
    assert_eq!(asks(Some(other.org())).await.unwrap_err().status, 404);
}

#[tokio::test]
async fn a_key_is_kept_nowhere_as_it_is() {
    let store = Arc::new(Memory::default());
    let tester = Tester::with(desk::desk(), Arc::<Memory>::clone(&store));
    let owner = tester.org().await;
    let made = owner.post(&format!("/orgs/{}/api-keys", owner.org()), json!({"name": "k", "grade": "member"})).await;
    let raw = made.body["key"].as_str().unwrap().to_owned();
    let key = owner.with_key(&raw);
    let id = desk::project(&key).await;
    key.post(&format!("/project/{id}/archive"), json!({})).await;
    owner.delete(&format!("/orgs/{}/api-keys/{}", owner.org(), made.body["id"].as_str().unwrap())).await;
    // Documents and events.
    let kept = store.told().unwrap().unwrap();
    assert!(kept.contains("key:") && !kept.contains(&raw), "{kept}");
}

#[tokio::test]
async fn a_link_that_is_mailed_is_kept_nowhere() {
    let store = Arc::new(Memory::default());
    let tester = Tester::with(desk::desk(), Arc::<Memory>::clone(&store));
    let owner = tester.org().await;
    let signed_up = owner.post("/signup", json!({"email": "ann@b.c", "password": "long enough"})).await;
    assert_eq!(signed_up.status, 201);
    owner.post("/password/forgot", json!({"email": "ann@b.c"})).await;
    let path = format!("/orgs/{}/invites", owner.org());
    assert_eq!(owner.post(&path, json!({"grade": "member", "email": "ann@b.c"})).await.status, 201);
    let kept = store.told().unwrap().unwrap();
    for kind in ["confirm", "reset", "invite"] {
        let token = tester.link("ann@b.c", kind).unwrap_or_else(|| panic!("no {kind} was mailed"));
        let secret = token.rsplit('.').next().unwrap();
        assert!(!kept.contains(secret), "{kind}");
    }
}

/// Asks as `client`, and says only how it was answered: a watched run goes on.
async fn status(client: &Client, method: &str, path: &str, body: &Value) -> u16 {
    let body = if method == "GET" || method == "DELETE" { &Value::Null } else { body };
    client.asked(method, path, body, None).await.status().as_u16()
}

/// What is answered otherwise than the table says.
async fn wrong_at(method: &str, route: &str) -> Vec<String> {
    let Some(expected) = expected(method, route) else {
        return vec![format!("{method} {route}: say in the table who gets at it")];
    };
    let mut wrong = Vec::new();
    for (nth, expected) in expected.into_iter().enumerate() {
        // Anew each time: some requests change who is what.
        let world = World::new().await;
        let (path, body) = world.filled(route).await;
        let got = status(&world.asking[nth], method, &path, &body).await;
        if got != expected {
            wrong.push(format!("{method} {route} as {}: {got}, not {expected}", WHO[nth]));
        }
    }
    wrong
}

#[tokio::test(flavor = "multi_thread")]
async fn everyone_gets_at_what_is_theirs_and_at_nothing_else() {
    let mut checking = JoinSet::new();
    for (method, route) in every_route() {
        checking.spawn(async move { wrong_at(&method, &route).await });
    }
    let wrong = checking.join_all().await.concat();
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[tokio::test]
async fn what_is_of_an_organization_is_not_found_from_another() {
    let world = World::new().await;
    let other = &world.asking[3];
    let own = other.get("/orgs").await.body["items"][0]["id"].as_str().unwrap().to_owned();
    let other = other.within(&own);
    let theirs = |route: &&(String, String)| route.1.contains("{p1}") && !route.1.starts_with("/note");
    let routes = every_route();
    assert!(routes.iter().filter(theirs).count() > 30, "{routes:?}");
    for (method, route) in routes.iter().filter(theirs) {
        let (path, body) = world.filled(route).await;
        let path = path.replace(&world.org, &own);
        assert_eq!(status(&other, method, &path, &body).await, 404, "{method} {route}");
        // It is not told either that it is there.
        let made_up = path.split('/').map(|part| if part.len() > 20 && part != own { "made-up" } else { part });
        let made_up = made_up.collect::<Vec<_>>().join("/");
        let body = if method == "GET" || method == "DELETE" { Value::Null } else { body };
        let (there, not_there) =
            (other.send(method, &path, &body, None).await, other.send(method, &made_up, &body, None).await);
        assert_eq!((there.status, there.body), (not_there.status, not_there.body), "{method} {route}");
    }
}

#[tokio::test]
async fn nobody_gets_at_anything_without_signing_in_or_saying_where() {
    let world = World::new().await;
    // Signals are signed another way, and turned away the same.
    let open = [
        "/openapi.json",
        "/signup",
        "/login",
        "/password/forgot",
        "/password/reset",
        "/hooks/{name}",
        "/sso",
        "/sso/{provider}",
        "/sso/{provider}/callback",
    ];
    let of_orgs: Vec<String> =
        every_route().iter().filter_map(|(_, path)| path.strip_prefix("/orgs/{org}").map(str::to_owned)).collect();
    for (method, route) in every_route() {
        let (path, body) = world.filled(&route).await;
        let nobody = world.asking[0].signed_out();
        let got = status(&nobody, &method, &path, &body).await;
        assert_eq!(got == 401, !open.contains(&route.as_str()), "{method} {route}: {got}");
        let of_run = route == "/tasks" || route.starts_with("/runs/");
        if of_orgs.contains(&route) && !of_run {
            let got = status(&world.asking[0].within(""), &method, &path, &body).await;
            assert_eq!(got, 400, "{method} {route}");
        }
    }
}

/// Puts someone out of an organization right before a project is first written.
struct PutsOut {
    store: Arc<Memory>,
    membership: Mutex<Option<Key>>,
}

impl Store for PutsOut {
    fn get<'a>(&'a self, keys: &'a [Key]) -> Stored<'a, Vec<Doc>> {
        self.store.get(keys)
    }
    fn commit(&self, batch: Batch) -> Stored<'_, bool> {
        let of_project = batch.put.iter().any(|(key, _)| key.kind == "project");
        let out = of_project.then(|| self.membership.lock().unwrap().take()).flatten();
        Box::pin(async move {
            if let Some(key) = out {
                let mut tx = Tx::new(Arc::<Memory>::clone(&self.store), 0);
                let owner = tx.get(&key).await?.owner;
                tx.put(key, &owner, None, None).await?;
                assert!(tx.commit().await?);
            }
            self.store.commit(batch).await
        })
    }
    fn list<'a>(&'a self, of: Listed<'a>) -> Stored<'a, Vec<(String, Doc)>> {
        self.store.list(of)
    }
    fn due(&self, now: i64, limit: i64) -> Stored<'_, Vec<String>> {
        self.store.due(now, limit)
    }
    fn events(&self, told: Told) -> Stored<'_, Vec<Event>> {
        self.store.events(told)
    }
    fn remove<'a>(&'a self, old: Old<'a>) -> Stored<'a, i64> {
        self.store.remove(old)
    }
    fn record(&self, usages: Vec<Usage>) -> Stored<'_, Vec<bool>> {
        self.store.record(usages)
    }
    fn add_up(&self, now: i64, limit: i64) -> Stored<'_, i64> {
        self.store.add_up(now, limit)
    }
    fn used<'a>(&'a self, owner: &'a str, metric: &'a str, since: i64) -> Stored<'a, i64> {
        self.store.used(owner, metric, since)
    }
    fn hours(&self, changed: i64, limit: i64) -> Stored<'_, Vec<UsageHour>> {
        self.store.hours(changed, limit)
    }
}

#[tokio::test]
async fn a_record_is_not_written_by_someone_put_out_meanwhile() {
    let store = Arc::new(PutsOut { store: Arc::default(), membership: Mutex::default() });
    let tester = Tester::with(desk::desk(), Arc::<PutsOut>::clone(&store));
    let owner = tester.org().await;
    let member = tester.member(&owner, "member").await;
    *store.membership.lock().unwrap() = Some(membership(owner.org(), &member.id));
    assert_eq!(member.post("/project", json!({"name": "late"})).await.status, 404);
    assert!(store.membership.lock().unwrap().is_none());
    assert_eq!(owner.get("/project").await.body["items"], json!([]));
}

#[tokio::test]
async fn who_is_put_out_while_watching_hears_no_more() {
    let world = World::new().await;
    let (owner, member) = (&world.asking[0], &world.asking[1]);
    let started = member.asked("POST", "/slow", &json!({}), None).await;
    let started = axum::body::to_bytes(started.into_body(), usize::MAX).await.unwrap();
    let run: Value = serde_json::from_slice(&started).unwrap();
    // It emits every 50 ms for half a minute.
    let watch = format!("/runs/{}/watch", run["id"].as_str().unwrap());
    let watched = member.asked("GET", &watch, &Value::Null, None).await;
    assert_eq!(watched.status(), 200);
    let heard = tokio::spawn(axum::body::to_bytes(watched.into_body(), usize::MAX));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let path = format!("/orgs/{}/members/{}", world.org, member.id);
    assert_eq!(status(owner, "DELETE", &path, &Value::Null).await, 204);
    let heard = tokio::time::timeout(Duration::from_secs(5), heard).await.expect("it is still told");
    let heard = String::from_utf8(heard.unwrap().unwrap().to_vec()).unwrap();
    assert!(heard.contains("event: data"), "{heard}");
}
