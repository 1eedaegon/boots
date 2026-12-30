//! Accounts by email and password, and the tokens that stand for them.
//!
//! A token names its account and nothing else: what the account may do is read
//! at every request, so taking a role away or blocking someone holds at once,
//! and a new password signs out whoever has an old token.

use std::sync::{Arc, OnceLock};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::keys::PREFIX;
use super::letters::{Due, count_to, tell_due};
use super::signer::Signer;
use crate::access::{Caller, Via};
pub(super) use crate::cx::ACCOUNTS;
use crate::engine::{Engine, Fallible, Fault, RACES, lost, new_id};
use crate::spec::ADMIN;
use crate::store::{Doc, Key};
use crate::tx::Tx;

/// Which account an email belongs to, so that none has two.
pub(super) const EMAILS: &str = "_email";
/// How often signing in with an email has failed lately.
pub(crate) const FAILURES: &str = "_failures";
/// The header that names the organization a request is for.
pub(super) const IN_ORG: &str = "x-org";
/// What someone is told whom an organization let in, at what is not of it.
pub(super) const ONE_ORG: &str = "your organization signed you in, for itself alone; sign in to your account for this";
const TOKEN_DAYS: i64 = 30;
/// How long someone is signed in whom an organization let in: it may have put them out since.
const VIA_DAYS: i64 = 1;
const DEVICE_DAYS: i64 = 180;
pub(super) const DAY_MS: i64 = 86_400_000;
const SHORTEST_PASSWORD: usize = 10;
const LONGEST_PASSWORD: usize = 200;
const LONGEST_EMAIL: usize = 254;
/// How many tokens are signed out one by one before all are at once.
const MOST_SIGNED_OUT: usize = 50;
/// How many wrong passwords are free; each one more doubles the wait.
const FREE_FAILURES: u64 = 5;
const FIRST_WAIT_MS: i64 = 15_000;
const LONGEST_WAIT_MS: i64 = 60_000;
/// How many passwords are hashed at once: each takes 19 MiB and a core.
const HASHED_AT_ONCE: usize = 4;
/// How many more may wait for that before others are turned away.
const HASHES_WAITING: usize = 64;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Account {
    pub email: String,
    pub role: String,
    /// Its hash; empty if they only sign in with a provider.
    pub password: String,
    /// Tokens of an earlier epoch do not count any more.
    pub epoch: i64,
    #[serde(default)]
    pub blocked: bool,
    /// Goes up when the role changes or an admin blocks the account, which ends
    /// the API keys and invitations it made.
    #[serde(default)]
    pub standing: i64,
    /// The tokens signed out before their time, and until when they would hold.
    #[serde(default)]
    pub signed_out: Vec<(String, i64)>,
    /// Whether they showed that they get the mail sent to `email`.
    #[serde(default)]
    pub confirmed: bool,
    /// The provider of an organization that this account is for, if it is for one: the
    /// `origin` of the connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// What a token says.
struct Token {
    account: String,
    epoch: i64,
    until: i64,
    id: String,
    via: Option<Via>,
}

/// What an admin changes of an account.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    role: Option<String>,
    password: Option<String>,
    blocked: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    pub email: String,
    pub password: String,
    /// What this device was given when it signed in before.
    #[serde(default)]
    pub device: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewPassword {
    old: String,
    new: String,
}

pub(super) struct Auth {
    pub(super) engine: Arc<Engine>,
    pub(super) signer: Signer,
    /// Whether links can be sent by mail.
    pub(super) links: bool,
    hashing: Arc<Semaphore>,
    waiting: Arc<Semaphore>,
}

impl Account {
    pub fn new(email: String, password: String, role: &str) -> Self {
        Self {
            email,
            role: role.to_owned(),
            password,
            epoch: 0,
            blocked: false,
            standing: 0,
            signed_out: Vec::new(),
            confirmed: false,
            provider: None,
        }
    }

    pub fn seen(&self, id: &str) -> Value {
        json!({"id": id, "email": self.email, "role": self.role, "blocked": self.blocked, "confirmed": self.confirmed})
    }

    pub fn read(doc: &Doc) -> Fallible<Self> {
        let body = doc.body.clone().ok_or_else(|| Fault::new(404, "there is no such account"))?;
        serde_json::from_value(body).map_err(|error| Fault::new(500, format!("an account does not read: {error}")))
    }
}

/// What stands for the sender in `headers`: a token or an API key.
pub(super) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")
}

/// What the signature of a device is of.
fn device_of(said: &str, account: &Account) -> String {
    format!("{said} {} {}", account.epoch, account.email)
}

impl Auth {
    pub fn new(engine: Arc<Engine>, signer: Signer, links: bool) -> Self {
        Self {
            engine,
            signer,
            links,
            hashing: Arc::new(Semaphore::new(HASHED_AT_ONCE)),
            waiting: Arc::new(Semaphore::new(HASHED_AT_ONCE + HASHES_WAITING)),
        }
    }

    pub async fn sign_up(&self, given: Credentials) -> Fallible<Value> {
        if !self.engine.spec.signup {
            return Err(Fault::new(403, "ask an admin for an account"));
        }
        let role = self.engine.spec.roles[0].clone();
        let email = sound_email(&given.email)?;
        let password = self.hashed(given.password).await?;
        let account = Account::new(email, password, &role);
        let id = self.open_as(&account, self.links).await?;
        Ok(self.signed_in(&id, &account))
    }

    /// Opens an account; its email must not have one yet.
    pub async fn open(&self, given: Credentials, role: &str) -> Fallible<(String, Account)> {
        let email = sound_email(&given.email)?;
        self.known_role(role)?;
        let password = self.hashed(given.password).await?;
        let account = Account::new(email, password, role);
        Ok((self.open_as(&account, false).await?, account))
    }

    /// If `confirms`, a mail asks them to confirm the address.
    pub(super) async fn open_as(&self, account: &Account, confirms: bool) -> Fallible<String> {
        let id = &new_id(self.engine.now());
        let work = |mut tx: Tx| async move {
            let key = Key::new(EMAILS, &account.email);
            if tx.get(&key).await?.body.is_some() {
                return Err(Fault::new(409, "this email has an account already"));
            }
            tx.put(key, id, Some(json!({"account": id})), None).await?;
            put(&mut tx, id, account).await?;
            if confirms {
                count_to(&mut tx, "confirm", &account.email).await?;
                let due = Due::confirm(id, tx.now);
                tell_due(&mut tx, due, id);
            }
            Ok((tx, ()))
        };
        self.engine.committed(work).await?;
        Ok(id.clone())
    }

    pub async fn sign_in(&self, given: Credentials) -> Fallible<Value> {
        let wrong = || Fault::new(401, "the email or the password is not right");
        let email = plain_email(&given.email).ok_or_else(wrong)?;
        let mut tx = self.engine.tx();
        let id = tx.get(&Key::new(EMAILS, &email)).await?;
        let id = id.body.as_ref().and_then(|body| body["account"].as_str()).unwrap_or("").to_owned();
        let account = Account::read(&tx.get(&Key::new(ACCOUNTS, &id)).await?).ok();
        // One who signed in here before is not held up by others who guess.
        let device = given.device.filter(|device| account.as_ref().is_some_and(|account| self.knows(device, account)));
        let tries = device.map_or_else(|| email.clone(), |device| format!("{email} {device}"));
        self.count_try(&tries).await?;
        // As long for an email without an account or a password as for one with.
        let hash = account.as_ref().map(|account| account.password.clone()).filter(|hash| !hash.is_empty());
        let right = self.matches(given.password, hash).await?;
        let account = account.filter(|_| right).ok_or_else(wrong)?;
        if account.blocked {
            return Err(Fault::new(403, "this account is blocked"));
        }
        self.clear_tries(&tries).await?;
        Ok(self.signed_in(&id, &account))
    }

    pub(super) async fn clear_tries(&self, whose: &str) -> Fallible<()> {
        let mut tx = self.engine.tx();
        tx.put(Key::new(FAILURES, whose), "", None, None).await?;
        // If someone tried meanwhile, that try still counts.
        tx.commit().await?;
        Ok(())
    }

    /// Counts a try before it is looked at, so that many at once count as many,
    /// and turns it away if there were too many. One that is right clears them.
    async fn count_try(&self, whose: &str) -> Fallible<()> {
        for race in 0..RACES {
            let mut tx = self.engine.tx();
            let key = Key::new(FAILURES, whose);
            let tried = tx.get(&key).await?.body.unwrap_or_default();
            let until = tried["until"].as_i64().unwrap_or(0);
            if until > tx.now {
                let seconds = (until - tx.now) / 1_000 + 1;
                return Err(Fault::new(429, format!("too many wrong passwords; try again in {seconds} s")));
            }
            let count = tried["count"].as_u64().unwrap_or(0).saturating_add(1);
            let wait = if count < FREE_FAILURES { 0 } else { FIRST_WAIT_MS << (count - FREE_FAILURES).min(16) };
            let until = tx.now + wait.min(LONGEST_WAIT_MS);
            tx.put(key, "", Some(json!({"count": count, "until": until})), None).await?;
            if tx.commit().await? {
                return Ok(());
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    /// Takes a new password, which signs out everywhere but here.
    pub async fn new_password(&self, headers: &HeaderMap, given: NewPassword) -> Fallible<Value> {
        let (token, account) = self.token_of(headers).await?;
        if token.via.is_some() {
            return Err(Fault::new(403, ONE_ORG));
        }
        // Whoever got hold of a token is not to find the password by it, nor to
        // keep the owner, who has another, from changing it.
        let tries = format!("{} {}", token.account, token.id);
        self.count_try(&tries).await?;
        if !self.matches(given.old, Some(account.password.clone())).await? {
            return Err(Fault::new(403, "the old password is not right"));
        }
        self.clear_tries(&tries).await?;
        let password = self.hashed(given.new).await?;
        let change = Change { role: None, password: None, blocked: None };
        let account = self.changed(&token.account, change, Some(password), Some(token.epoch)).await?;
        Ok(self.signed_in(&token.account, &account))
    }

    /// Changes an account as an admin says.
    pub async fn change(&self, id: &str, mut change: Change) -> Fallible<Account> {
        if let Some(role) = &change.role {
            self.known_role(role)?;
        }
        let password = match change.password.take() {
            Some(password) => Some(self.hashed(password).await?),
            None => None,
        };
        self.changed(id, change, password, None).await
    }

    /// If they change it themselves, `epoch` is that of their token, which has to hold
    /// still: whoever set a password meanwhile has signed them out.
    async fn changed(
        &self,
        id: &str,
        change: Change,
        password: Option<String>,
        epoch: Option<i64>,
    ) -> Fallible<Account> {
        for race in 0..RACES {
            let mut tx = self.engine.tx();
            let was = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
            if epoch.is_some_and(|epoch| epoch != was.epoch || was.blocked) {
                return Err(Fault::new(401, "sign in again"));
            }
            let other_role = change.role.as_ref().is_some_and(|role| *role != was.role);
            let now_blocked = change.blocked == Some(true) && !was.blocked;
            let account = Account {
                role: change.role.clone().unwrap_or(was.role),
                blocked: change.blocked.unwrap_or(was.blocked),
                standing: was.standing + i64::from(other_role || now_blocked),
                epoch: was.epoch + i64::from(password.is_some()),
                password: password.clone().unwrap_or(was.password),
                email: was.email,
                signed_out: was.signed_out,
                confirmed: was.confirmed,
                provider: was.provider,
            };
            put(&mut tx, id, &account).await?;
            if tx.commit().await? {
                return Ok(account);
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    /// Makes `email` an admin's. One who signed up with it before does not
    /// become one: the password is set to the one given.
    pub async fn ensure_admin(&self, email: &str, password: &str) -> Fallible<()> {
        let email = sound_email(email)?;
        let mut tx = self.engine.tx();
        let found = tx.get(&Key::new(EMAILS, &email)).await?.body.unwrap_or_default();
        let Some(id) = found["account"].as_str() else {
            let opened = self.open(Credentials { email, password: password.to_owned(), device: None }, ADMIN).await;
            // Another process may have opened it at the same time.
            return opened.map(|_| ()).or_else(|fault| if fault.status == 409 { Ok(()) } else { Err(fault) });
        };
        let account = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
        if account.role == ADMIN {
            return Ok(());
        }
        let password = Some(self.hashed(password.to_owned()).await?);
        let change = Change { role: Some(ADMIN.to_owned()), password: None, blocked: Some(false) };
        self.changed(id, change, password, None).await.map(|_| ())
    }

    /// The person who sends a request with `headers`, for what is of their account. An
    /// API key is refused: `caller_or_key` is for what programs may do too. So is
    /// someone whom an organization let in.
    pub async fn caller(&self, headers: &HeaderMap) -> Fallible<Caller> {
        let caller = self.anyone(headers).await?;
        if caller.via.is_some() {
            return Err(Fault::new(403, ONE_ORG));
        }
        Ok(caller)
    }

    /// The same, also if an organization let them in. They have no role then, and are
    /// a member of that organization.
    pub async fn anyone(&self, headers: &HeaderMap) -> Fallible<Caller> {
        let (Token { account, epoch, via, .. }, found) = self.token_of(headers).await?;
        let role = if via.is_some() { String::new() } else { found.role };
        let caller = Caller { account, role, member: None, key: None, epoch: Some(epoch), via };
        let Some(org) = caller.via.as_ref().map(|via| via.org.clone()) else {
            return Ok(caller);
        };
        let within = caller.within(&mut self.engine.tx(), Some(&org)).await?;
        if within.member.is_none() { Err(Fault::new(401, "sign in again")) } else { Ok(within) }
    }

    /// The same within an organization: `org` or else the one `x-org` names, if
    /// it names one. Whoever is not in it is told that there is none.
    pub async fn caller_in(&self, headers: &HeaderMap, org: Option<&str>) -> Fallible<Caller> {
        let caller = self.anyone(headers).await?;
        if self.engine.spec.grades.is_empty() {
            return Ok(caller);
        }
        let named = headers.get(IN_ORG).map(|named| named.to_str().unwrap_or_default());
        let Some(org) = org.or(named) else {
            return Ok(caller);
        };
        let within = caller.within(&mut self.engine.tx(), Some(org)).await?;
        if within.member.is_none() { Err(Fault::new(404, "there is no such organization")) } else { Ok(within) }
    }

    async fn token_of(&self, headers: &HeaderMap) -> Fallible<(Token, Account)> {
        let given = bearer(headers).ok_or_else(|| Fault::new(401, "sign in first"))?;
        if given.starts_with(PREFIX) {
            self.key_caller(given).await?;
            return Err(Fault::new(403, "this is for a person to do, not for an API key"));
        }
        let again = || Fault::new(401, "sign in again");
        let token = self.opened(given).ok_or_else(again)?;
        let doc = self.engine.tx().get(&Key::new(ACCOUNTS, &token.account)).await?;
        let found = Account::read(&doc).map_err(|_| again())?;
        let signed_out = found.signed_out.iter().any(|(id, _)| *id == token.id);
        if found.epoch != token.epoch || found.blocked || signed_out {
            return Err(again());
        }
        Ok((token, found))
    }

    /// Has the token in `headers` hold no more; those of other devices do.
    pub async fn sign_out(&self, headers: &HeaderMap) -> Fallible<()> {
        for race in 0..RACES {
            let (token, _) = self.token_of(headers).await?;
            let mut tx = self.engine.tx();
            let now = tx.now;
            let was = Account::read(&tx.get(&Key::new(ACCOUNTS, &token.account)).await?)?;
            let still = was.signed_out.into_iter().filter(|(_, until)| *until > now);
            let mut account = Account { signed_out: still.chain([(token.id, token.until)]).collect(), ..was };
            if account.signed_out.len() > MOST_SIGNED_OUT {
                account = Account { signed_out: Vec::new(), epoch: account.epoch + 1, ..account };
            }
            put(&mut tx, &token.account, &account).await?;
            if tx.commit().await? {
                return Ok(());
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    pub fn signed_in(&self, id: &str, account: &Account) -> Value {
        json!({
            "token": self.token(id, account.epoch, None),
            "device": self.device(account),
            "account": account.seen(id),
        })
    }

    /// The same for someone whom an organization let in. The device is not known by it:
    /// they did not show that they know the password.
    pub fn signed_in_via(&self, id: &str, account: &Account, via: &Via) -> Value {
        let mut seen = account.seen(id);
        seen["via"] = json!(via.org);
        json!({"token": self.token(id, account.epoch, Some(via)), "account": seen})
    }

    fn token(&self, account: &str, epoch: i64, via: Option<&Via>) -> String {
        let now = self.engine.now();
        let days = if via.is_some() { VIA_DAYS } else { TOKEN_DAYS };
        // Two of one moment differ, so that one can be signed out alone.
        let said = format!("{account}.{epoch}.{}.{}", now + days * DAY_MS, new_id(now));
        let said = via.map_or(said.clone(), |via| format!("{said}.{}.{}", via.org, via.connection));
        format!("{said}.{}", self.signer.signature("token", &said))
    }

    /// The account and epoch of a token this app signed that still holds.
    fn opened(&self, token: &str) -> Option<Token> {
        let said = self.signer.signed("token", token)?;
        let mut parts = said.split('.');
        let (account, epoch, until) = (parts.next()?.to_owned(), parts.next()?.parse().ok()?, parts.next()?);
        let id = parts.next()?.to_owned();
        let via = match (parts.next(), parts.next()) {
            (None, _) => None,
            (Some(org), connection) => Some(Via { org: org.to_owned(), connection: connection?.to_owned() }),
        };
        let token = Token { account, epoch, until: until.parse().ok()?, id, via };
        (token.until > self.engine.now()).then_some(token)
    }

    /// Shows that a device signed in to `account` before, and nothing else. A
    /// new password ends it.
    fn device(&self, account: &Account) -> String {
        let now = self.engine.now();
        let said = format!("{}.{}", now + DEVICE_DAYS * DAY_MS, new_id(now));
        format!("{said}.{}", self.signer.signature("device", &device_of(&said, account)))
    }

    fn knows(&self, device: &str, account: &Account) -> bool {
        let Some((said, signature)) = device.rsplit_once('.') else {
            return false;
        };
        let until = said.split_once('.').and_then(|(until, _)| until.parse::<i64>().ok());
        until.is_some_and(|until| until > self.engine.now())
            && self.signer.is_signature("device", &device_of(said, account), signature)
    }

    fn known_role(&self, role: &str) -> Fallible<()> {
        let roles = &self.engine.spec.roles;
        if roles.iter().any(|known| known == role) {
            return Ok(());
        }
        Err(Fault::new(400, format!("no role `{role}` (there is: {})", roles.join(", "))))
    }

    pub(super) async fn hashed(&self, password: String) -> Fallible<String> {
        let length = password.chars().count();
        if !(SHORTEST_PASSWORD..=LONGEST_PASSWORD).contains(&length) {
            return Err(Fault::new(
                400,
                format!("a password has {SHORTEST_PASSWORD} to {LONGEST_PASSWORD} characters"),
            ));
        }
        self.hashing(move || hash(&password)).await?
    }

    async fn matches(&self, password: String, hash: Option<String>) -> Fallible<bool> {
        if password.chars().count() > LONGEST_PASSWORD {
            return Ok(false);
        }
        self.hashing(move || {
            let known = hash.is_some();
            let hash = hash.unwrap_or_else(|| nobodys().to_owned());
            let parsed = PasswordHash::new(&hash);
            known & parsed.is_ok_and(|hash| Argon2::default().verify_password(password.as_bytes(), &hash).is_ok())
        })
        .await
    }

    /// Does `work` on a thread of its own, a few at a time.
    async fn hashing<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> Fallible<T> {
        let busy = || Fault::new(503, "too many are signing in; try again in a moment");
        let _place = self.waiting.try_acquire().map_err(|_| busy())?;
        let turn = Arc::clone(&self.hashing).acquire_owned().await.map_err(|_| busy())?;
        let done = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            work()
        });
        done.await.map_err(|error| Fault::new(500, error.to_string()))
    }
}

pub(super) async fn put(tx: &mut Tx, id: &str, account: &Account) -> Fallible<()> {
    let body = serde_json::to_value(account).map_err(|error| Fault::new(500, error.to_string()))?;
    Ok(tx.put(Key::new(ACCOUNTS, id), id, Some(body), None).await?)
}

fn hash(password: &str) -> Fallible<String> {
    let hashed: Result<argon2::password_hash::phc::PasswordHash, _> =
        Argon2::default().hash_password(password.as_bytes());
    hashed.map(|hash| hash.to_string()).map_err(|error| Fault::new(500, error.to_string()))
}

/// A hash no password is known for.
fn nobodys() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| hash(&new_id(0)).unwrap_or_default())
}

/// `email` as accounts are found by.
fn plain_email(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    (email.len() <= LONGEST_EMAIL).then_some(email)
}

/// The same for an account to be opened and for mail: nothing but the address itself.
/// `x<ann@example.com>` would be another account whose mail Ann gets.
pub(super) fn sound_email(email: &str) -> Fallible<String> {
    const MARKS: &str = "<>()[],;:\\\"";
    let sound = |email: &String| {
        !email.contains(|c: char| c.is_whitespace() || c.is_control() || MARKS.contains(c))
            && email.parse::<lettre::Address>().is_ok()
    };
    plain_email(email).filter(sound).ok_or_else(|| Fault::new(400, "this is not an email address"))
}
