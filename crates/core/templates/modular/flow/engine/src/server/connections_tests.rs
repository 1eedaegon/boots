//! Tests for organizations with their own provider.

use axum::http::header;
use serde_json::{Value, json};

use super::sso_tests::{ANN, Fake, PASSWORD, provider};
use super::tester::{Answer, Client, Tester};
use crate::app::App;
use crate::cx::{Cx, Reply};

const YAML: &str = "name: p
roles: [user]
orgs: [owner, member]
records:
  note: {fields: {title: text}, crud: [owner, member], of: org}
  diary: {fields: {title: text}, crud: [user]}
";

struct World {
    tester: Tester,
    fake: Fake,
    /// The creator of the organization, signed in with a password.
    owner: Client,
}

impl World {
    async fn new(yaml: &str) -> Self {
        Self::of(App::new(yaml)).await
    }

    async fn of(app: App) -> Self {
        let tester = Tester::new(app);
        let (fake, owner) = (provider(false).await, tester.org().await);
        Self { tester, fake, owner }
    }

    fn at(&self) -> String {
        format!("/orgs/{}/provider", self.owner.org())
    }

    /// A request body that connects the organization to the provider, with `more`.
    fn new_connection(&self, more: Value) -> Value {
        let mut new =
            json!({"issuer": self.fake.issuer, "client_id": "test", "client_secret": "a secret", "grade": "member"});
        new.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        new
    }

    async fn connect(&self, by: &Client, more: Value) -> Answer {
        by.send("PUT", &self.at(), self.new_connection(more), None).await
    }

    /// The token and the secret after `asks` signed in at the provider with `claims`.
    async fn back(&self, asks: &Client, claims: Value) -> Value {
        let name = format!("org-{}", self.owner.org());
        let begun = asks.post(&format!("/sso/{name}"), json!({})).await;
        assert_eq!(begun.status, 200, "{begun:?}");
        let answer = self.fake.lets_in(begun.body["url"].as_str().unwrap(), &claims);
        let back = asks.asked("GET", &format!("/sso/{name}/callback?{answer}"), &Value::Null, None).await;
        let onward = back.headers()[header::LOCATION].to_str().unwrap().to_owned();
        let token = onward.strip_prefix("https://app.test/#sso=").unwrap_or_else(|| panic!("{onward}"));
        json!({"token": token, "secret": begun.body["secret"]})
    }

    async fn sign_in(&self, asks: &Client, claims: Value) -> Answer {
        asks.post("/sso", self.back(asks, claims).await).await
    }

    /// The client signed in with `claims`, using the organization.
    async fn let_in(&self, asks: &Client, claims: Value) -> Client {
        let signed_in = self.sign_in(asks, claims).await;
        assert_eq!(signed_in.status, 200, "{signed_in:?}");
        asks.with(&signed_in).within(self.owner.org())
    }

    /// The owner signed in with the provider, which is now enforced.
    async fn enforced(&self) -> Client {
        assert_eq!(self.connect(&self.owner, json!({"grade": "member"})).await.status, 200);
        let owner = self.let_in(&self.owner, json!({"sub": "owner"})).await;
        let grade = json!({"grade": "owner"});
        let raised = self.owner.patch(&format!("/orgs/{}/members/{}", self.owner.org(), owner.id), grade).await;
        assert_eq!(raised.status, 200, "{raised:?}");
        let all = json!({"issuer": self.fake.issuer, "client_id": "test", "grade": "member", "enforced": true});
        let enforced = owner.send("PUT", &self.at(), &all, None).await;
        assert_eq!((enforced.status, &enforced.body["enforced"]), (200, &json!(true)), "{enforced:?}");
        owner
    }
}

#[tokio::test]
async fn only_managers_can_set_the_provider() {
    let world = World::new(YAML).await;
    let member = world.tester.member(&world.owner, "member").await;
    let other = world.tester.org().await;
    for (who, status) in [(&member, 403), (&other, 404)] {
        assert_eq!(world.connect(who, json!({})).await.status, status);
        assert_eq!(who.get(&world.at()).await.status, status);
        assert_eq!(who.delete(&world.at()).await.status, status);
    }
    let none = world.owner.get(&world.at()).await;
    let back = format!("https://app.test/api/sso/org-{}/callback", world.owner.org());
    assert_eq!((&none.body["issuer"], &none.body["redirect_uri"]), (&Value::Null, &json!(back)));
    let set = world.connect(&world.owner, json!({})).await;
    assert_eq!((set.status, &set.body["issuer"]), (200, &json!(world.fake.issuer)));
    assert!(!set.body.to_string().contains("a secret"), "the secret is not returned");
    let said = world.tester.admin().await.get("/events").await.body.to_string();
    assert!(said.contains("org.provider_set") && !said.contains("a secret"));
    // A missing secret keeps the old one, except for another client.
    for (client, status) in [("test", 200), ("other", 400)] {
        let new = json!({"issuer": world.fake.issuer, "client_id": client, "grade": "member"});
        assert_eq!(world.owner.send("PUT", &world.at(), &new, None).await.status, status);
    }
    for odd in [json!({"grade": "king"}), json!({"issuer": "http://example.com"}), json!({"client_id": ""})] {
        assert_eq!(world.connect(&world.owner, odd.clone()).await.status, 400, "{odd}");
    }
}

#[tokio::test]
async fn provider_sessions_only_access_their_organization() {
    let world = World::new(YAML).await;
    world.connect(&world.owner, json!({"grade": "member"})).await;
    let anyone = world.owner.signed_out();
    let bob = world.let_in(&anyone, json!({"sub": "bob", "email": "bob@example.com"})).await;
    assert_eq!(bob.post("/note", json!({"title": "a"})).await.status, 201);
    assert_eq!(bob.get("/orgs").await.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(bob.get("/me").await.body["via"], json!(world.owner.org()));
    // No access to data of the account, other organizations, or creating a new one.
    for (method, path, body) in [
        ("GET", "/diary", json!(null)),
        ("POST", "/diary", json!({"title": "a"})),
        ("POST", "/orgs", json!({"name": "own"})),
        ("POST", "/join", json!({"code": "x"})),
        ("POST", "/password", json!({"old": "", "new": PASSWORD})),
        ("POST", "/me/confirm/send", json!(null)),
        ("GET", "/accounts", json!(null)),
    ] {
        assert_eq!(bob.send(method, path, &body, None).await.status, 403, "{method} {path}");
    }
    let other = world.tester.org().await;
    assert_eq!(bob.within(other.org()).get("/note").await.status, 404);
    // The same account on the next sign-in, without password access.
    assert_eq!(world.let_in(&anyone, json!({"sub": "bob"})).await.id, bob.id);
    world.tester.later("25h").await;
    assert_eq!(bob.get("/note").await.status, 401, "it holds for a day");
}

#[tokio::test]
async fn provider_emails_do_not_match_accounts() {
    let world = World::new(YAML).await;
    let anyone = world.owner.signed_out();
    let ann = world.tester.sso(ANN).await;
    world.connect(&world.owner, json!({"grade": "owner"})).await;
    let eve = world.let_in(&anyone, json!({"sub": "eve", "email": ANN})).await;
    assert_ne!(eve.id, ann.id);
    // The address does not lead to the account that was created.
    let bob = world.let_in(&anyone, json!({"sub": "bob", "email": "bob@example.com"})).await;
    assert_ne!(world.tester.sso("bob@example.com").await.id, bob.id);
}

#[tokio::test]
async fn existing_accounts_are_not_linked_to_identities() {
    let world = World::new(YAML).await;
    world.connect(&world.owner, json!({})).await;
    let member = world.tester.member(&world.owner, "member").await;
    // The operator of the provider could sign in to it later.
    let via = world.let_in(&member, json!({"sub": "m"})).await;
    assert_ne!(via.id, member.id);
    assert_eq!(world.let_in(&world.owner.signed_out(), json!({"sub": "m"})).await.id, via.id);
    // There is no password to guess and no session to end.
    for guess in ["", PASSWORD] {
        let refused = via.post("/password", json!({"old": guess, "new": "another password"})).await;
        assert!(refused.status == 403 && refused.error().contains("only valid for your organization"), "{refused:?}");
    }
    for _ in 0..60 {
        let again = world.let_in(&member, json!({"sub": "m"})).await;
        assert_eq!(again.post("/logout", json!(null)).await.status, 204);
    }
    assert_eq!(member.get("/note").await.status, 200);
}

#[tokio::test]
async fn removing_the_provider_revokes_keys_and_invitations() {
    let world = World::new(YAML).await;
    world.connect(&world.owner, json!({"grade": "owner"})).await;
    let anyone = world.owner.signed_out();
    let bob = world.let_in(&anyone, json!({"sub": "bob"})).await;
    let made = bob.post(&format!("/orgs/{}/api-keys", bob.org()), json!({"name": "k", "grade": "member"})).await;
    let key = anyone.with_key(made.body["key"].as_str().unwrap());
    let invite = bob.post(&format!("/orgs/{}/invites", bob.org()), json!({"grade": "member"})).await;
    // A new secret ends the session, but keys and invitations stay valid.
    world.connect(&world.owner, json!({"grade": "owner"})).await;
    assert_eq!((bob.get("/note").await.status, key.get("/note").await.status), (401, 200));
    world.owner.delete(&world.at()).await;
    assert_eq!(key.get("/note").await.status, 401);
    let joined = world.tester.customer().await.post("/join", json!({"code": invite.body["code"]})).await;
    assert_eq!(joined.status, 404);
    // They also stay invalid when the provider is added again and the user signs in.
    world.connect(&world.owner, json!({"grade": "owner"})).await;
    assert_eq!(world.let_in(&anyone, json!({"sub": "bob"})).await.id, bob.id);
    assert_eq!(key.get("/note").await.status, 401);
}

#[tokio::test]
async fn enforced_provider_blocks_password_sessions() {
    let world = World::new(YAML).await;
    let member = world.tester.member(&world.owner, "member").await;
    world.connect(&world.owner, json!({"grade": "member"})).await;
    let locked = world.connect(&world.owner, json!({"enforced": true})).await;
    assert_eq!(locked.status, 409, "the owner might be locked out");
    let owner = world.enforced().await;
    assert_ne!(owner.id, world.owner.id);
    // A new secret might be wrong, and then all members would be locked out.
    assert_eq!(world.connect(&owner, json!({"enforced": true})).await.status, 409);
    let org = owner.org();
    let in_path = format!("/orgs/{org}/note");
    for path in ["/note", in_path.as_str(), &format!("/orgs/{org}"), &format!("/orgs/{org}/members"), &world.at()] {
        for by_password in [&member, &world.owner] {
            assert_eq!(by_password.get(path).await.status, 403, "{path}");
        }
        assert_eq!(owner.get(path).await.status, 200, "{path}");
    }
    // They see that the provider exists and how to sign in, and can access their own data.
    assert_eq!(member.get("/orgs").await.body["items"][0]["provider"], json!("required"));
    assert_eq!(member.within("").get("/diary").await.status, 200);
    assert_eq!(world.let_in(&member, json!({"sub": "m"})).await.get("/note").await.status, 200);
    // An app admin still has access, to help locked-out members.
    let admin = world.tester.admin().await;
    assert_eq!(admin.delete(&world.at()).await.status, 204);
    assert_eq!(member.get("/note").await.status, 200);
}

#[tokio::test]
async fn handlers_do_not_get_provider_emails() {
    let yaml = format!("{YAML}flows:\n  who: {{on: POST /who, of: org, as: [member, owner], steps: {{see: }}}}\n");
    let app = App::new(&yaml).on("who.see", |cx: Cx| async move {
        let email = cx.email(cx.by()).await?.unwrap_or_else(|| "none".to_owned());
        cx.put("note", cx.by(), json!({"title": email})).await?;
        Ok(Reply::done())
    });
    let world = World::of(app).await;
    world.connect(&world.owner, json!({})).await;
    let bob = world.let_in(&world.owner.signed_out(), json!({"sub": "bob", "email": "bob@example.com"})).await;
    let mut seen = Vec::new();
    for who in [&bob, &world.owner] {
        assert_eq!(who.post("/who", json!({})).await.state(), "done");
        seen.push(who.get(&format!("/note/{}", who.id)).await.body["title"].clone());
    }
    assert_eq!(seen[0], "none");
    assert!(seen[1].as_str().unwrap().ends_with("@test.example"), "{seen:?}");
}

#[tokio::test]
async fn runs_of_provider_accounts_continue() {
    let yaml = format!(
        "{YAML}flows:\n  ok: {{on: POST /ok, of: org, as: [member, owner], steps: {{sure: {{ask: owner}}}}}}\n"
    );
    let world = World::new(&yaml).await;
    let member = world.tester.member(&world.owner, "member").await;
    let owner = world.enforced().await;
    let bob = world.let_in(&world.owner.signed_out(), json!({"sub": "bob"})).await;
    let run = bob.post("/ok", json!({})).await;
    assert_eq!(run.status, 202, "{run:?}");
    let at = format!("/runs/{}", run.body["id"].as_str().unwrap());
    assert_eq!((bob.get(&at).await.status, member.get(&at).await.status), (200, 403));
    assert_eq!(owner.get("/tasks").await.body["items"].as_array().unwrap().len(), 1);
    let answered = owner.post(&format!("{at}/sure"), json!({})).await;
    assert_eq!((answered.status, &answered.body["state"]), (200, &json!("done")), "{answered:?}");
}

#[tokio::test]
async fn sessions_end_with_their_connection() {
    let world = World::new(YAML).await;
    world.connect(&world.owner, json!({"grade": "member"})).await;
    let anyone = world.owner.signed_out();
    let bob = world.let_in(&anyone, json!({"sub": "bob"})).await;
    let late = world.back(&anyone, json!({"sub": "bob"})).await;
    // The same connection, with another grade.
    let regraded = json!({"issuer": world.fake.issuer, "client_id": "test", "grade": "owner"});
    assert_eq!(world.owner.send("PUT", &world.at(), &regraded, None).await.status, 200);
    assert_eq!(bob.get("/note").await.status, 200);
    assert_eq!(world.owner.delete(&world.at()).await.status, 204);
    assert_eq!(bob.get("/note").await.status, 401);
    assert_eq!(anyone.post("/sso", &late).await.status, 400);
    // Old sessions stay invalid after connecting to the same provider again.
    world.connect(&world.owner, json!({"grade": "member"})).await;
    assert_eq!(bob.get("/note").await.status, 401);
    assert_eq!(world.let_in(&anyone, json!({"sub": "bob"})).await.id, bob.id);
}

#[tokio::test]
async fn blocked_accounts_cannot_sign_in_with_the_provider() {
    let world = World::new(YAML).await;
    world.connect(&world.owner, json!({"grade": "member"})).await;
    let anyone = world.owner.signed_out();
    let bob = world.let_in(&anyone, json!({"sub": "bob"})).await;
    let admin = world.tester.admin().await;
    admin.patch(&format!("/accounts/{}", bob.id), json!({"blocked": true})).await;
    assert_eq!(bob.get("/note").await.status, 401);
    assert_eq!(world.sign_in(&anyone, json!({"sub": "bob"})).await.status, 403);
    // The provider of an organization is not offered to other users.
    assert_eq!(anyone.get("/sso").await.body["items"], json!([]));
}
