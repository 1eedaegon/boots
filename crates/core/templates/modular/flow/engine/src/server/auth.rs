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
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::sync::Semaphore;

use super::keys::PREFIX;
use super::signed::mac;
use crate::access::Caller;
pub(super) use crate::cx::ACCOUNTS;
use crate::engine::{Engine, Fallible, Fault, RACES, lost, new_id};
use crate::spec::ADMIN;
use crate::store::{Doc, Key};
use crate::tx::Tx;

/// Which account an email belongs to, so that none has two.
const EMAILS: &str = "_email";
/// How often signing in with an email has failed lately.
const FAILURES: &str = "_failures";
/// The header that names the organization a request is for.
pub(super) const IN_ORG: &str = "x-org";
const TOKEN_DAYS: i64 = 30;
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
    password: String,
    /// Tokens of an earlier epoch do not count any more.
    epoch: i64,
    #[serde(default)]
    pub blocked: bool,
    /// Goes up when the role changes or an admin blocks the account, which ends
    /// the API keys and invitations it made.
    #[serde(default)]
    pub standing: i64,
    /// The tokens signed out before their time, and until when they would hold.
    #[serde(default)]
    signed_out: Vec<(String, i64)>,
}

/// What a token says.
struct Token {
    account: String,
    epoch: i64,
    until: i64,
    id: String,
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
    key: Vec<u8>,
    hashing: Arc<Semaphore>,
    waiting: Arc<Semaphore>,
}

impl Account {
    pub fn seen(&self, id: &str) -> Value {
        json!({"id": id, "email": self.email, "role": self.role, "blocked": self.blocked})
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
    pub fn new(engine: Arc<Engine>, key: Vec<u8>) -> Self {
        Self {
            engine,
            key,
            hashing: Arc::new(Semaphore::new(HASHED_AT_ONCE)),
            waiting: Arc::new(Semaphore::new(HASHED_AT_ONCE + HASHES_WAITING)),
        }
    }

    pub async fn sign_up(&self, given: Credentials) -> Fallible<Value> {
        if !self.engine.spec.signup {
            return Err(Fault::new(403, "ask an admin for an account"));
        }
        let role = self.engine.spec.roles[0].clone();
        let (id, account) = self.open(given, &role).await?;
        Ok(self.signed_in(&id, &account))
    }

    /// Opens an account; its email must not have one yet.
    pub async fn open(&self, given: Credentials, role: &str) -> Fallible<(String, Account)> {
        let email = sound_email(&given.email)?;
        self.known_role(role)?;
        let password = self.hashed(given.password).await?;
        self.open_hashed(email, password, role).await
    }

    pub(super) async fn open_hashed(&self, email: String, password: String, role: &str) -> Fallible<(String, Account)> {
        let account = Account {
            email,
            role: role.to_owned(),
            password,
            epoch: 0,
            blocked: false,
            standing: 0,
            signed_out: Vec::new(),
        };
        let id = new_id(self.engine.now());
        for race in 0..RACES {
            let mut tx = self.engine.tx();
            let key = Key::new(EMAILS, &account.email);
            if tx.get(&key).await?.body.is_some() {
                return Err(Fault::new(409, "this email has an account already"));
            }
            tx.put(key, &id, Some(json!({"account": id})), None).await?;
            put(&mut tx, &id, &account).await?;
            if tx.commit().await? {
                return Ok((id, account));
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    pub async fn sign_in(&self, given: Credentials) -> Fallible<Value> {
        let wrong = || Fault::new(401, "the email or the password is not right");
        let email = sound_email(&given.email).map_err(|_| wrong())?;
        let mut tx = self.engine.tx();
        let id = tx.get(&Key::new(EMAILS, &email)).await?;
        let id = id.body.as_ref().and_then(|body| body["account"].as_str()).unwrap_or("").to_owned();
        let account = Account::read(&tx.get(&Key::new(ACCOUNTS, &id)).await?).ok();
        // One who signed in here before is not held up by others who guess.
        let device = given.device.filter(|device| account.as_ref().is_some_and(|account| self.knows(device, account)));
        let tries = device.map_or_else(|| email.clone(), |device| format!("{email} {device}"));
        self.count_try(&tries).await?;
        // As long for an email without an account as for one with.
        let hash = account.as_ref().map(|account| account.password.clone());
        let right = self.matches(given.password, hash).await?;
        let account = account.filter(|_| right).ok_or_else(wrong)?;
        if account.blocked {
            return Err(Fault::new(403, "this account is blocked"));
        }
        self.clear_tries(&tries).await?;
        Ok(self.signed_in(&id, &account))
    }

    async fn clear_tries(&self, whose: &str) -> Fallible<()> {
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
        let account = self.changed(&token.account, change, Some(password)).await?;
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
        self.changed(id, change, password).await
    }

    async fn changed(&self, id: &str, change: Change, password: Option<String>) -> Fallible<Account> {
        for race in 0..RACES {
            let mut tx = self.engine.tx();
            let was = Account::read(&tx.get(&Key::new(ACCOUNTS, id)).await?)?;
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
        self.changed(id, change, password).await.map(|_| ())
    }

    /// The person who sends a request with `headers`. An API key is refused:
    /// `caller_or_key` is for what programs may do too.
    pub async fn caller(&self, headers: &HeaderMap) -> Fallible<Caller> {
        let (token, found) = self.token_of(headers).await?;
        Ok(Caller { account: token.account, role: found.role, member: None, key: None })
    }

    /// The same within an organization: `org` or else the one `x-org` names, if
    /// it names one. Whoever is not in it is told that there is none.
    pub async fn caller_in(&self, headers: &HeaderMap, org: Option<&str>) -> Fallible<Caller> {
        let caller = self.caller(headers).await?;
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
            "token": self.token(id, account.epoch),
            "device": self.device(account),
            "account": account.seen(id),
        })
    }

    fn token(&self, account: &str, epoch: i64) -> String {
        let now = self.engine.now();
        // Two of one moment differ, so that one can be signed out alone.
        let said = format!("{account}.{epoch}.{}.{}", now + TOKEN_DAYS * DAY_MS, new_id(now));
        format!("{said}.{}", self.signature("token", &said))
    }

    /// The account and epoch of a token this app signed that still holds.
    fn opened(&self, token: &str) -> Option<Token> {
        let said = self.signed("token", token)?;
        let mut parts = said.split('.');
        let (account, epoch, until) = (parts.next()?.to_owned(), parts.next()?.parse().ok()?, parts.next()?);
        let token = Token { account, epoch, until: until.parse().ok()?, id: parts.next()?.to_owned() };
        (token.until > self.engine.now()).then_some(token)
    }

    /// Shows that a device signed in to `account` before, and nothing else. A
    /// new password ends it.
    fn device(&self, account: &Account) -> String {
        let now = self.engine.now();
        let said = format!("{}.{}", now + DEVICE_DAYS * DAY_MS, new_id(now));
        format!("{said}.{}", self.signature("device", &device_of(&said, account)))
    }

    fn knows(&self, device: &str, account: &Account) -> bool {
        let Some((said, signature)) = device.rsplit_once('.') else {
            return false;
        };
        let until = said.split_once('.').and_then(|(until, _)| until.parse::<i64>().ok());
        until.is_some_and(|until| until > self.engine.now())
            && self.is_signature("device", &device_of(said, account), signature)
    }

    fn signature(&self, what: &str, said: &str) -> String {
        super::base64url(&self.mac(what, said).finalize().into_bytes())
    }

    fn is_signature(&self, what: &str, said: &str, signature: &str) -> bool {
        URL_SAFE_NO_PAD.decode(signature).is_ok_and(|given| self.mac(what, said).verify_slice(&given).is_ok())
    }

    /// What `token` says before its signature, if that is ours.
    fn signed<'a>(&self, what: &str, token: &'a str) -> Option<&'a str> {
        let (said, signature) = token.rsplit_once('.')?;
        self.is_signature(what, said, signature).then_some(said)
    }

    fn mac(&self, what: &str, said: &str) -> Hmac<Sha256> {
        mac(&self.key, &[what.as_bytes(), b":", said.as_bytes()])
    }

    fn known_role(&self, role: &str) -> Fallible<()> {
        let roles = &self.engine.spec.roles;
        if roles.iter().any(|known| known == role) {
            return Ok(());
        }
        Err(Fault::new(400, format!("no role `{role}` (there is: {})", roles.join(", "))))
    }

    async fn hashed(&self, password: String) -> Fallible<String> {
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

async fn put(tx: &mut Tx, id: &str, account: &Account) -> Fallible<()> {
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

fn sound_email(email: &str) -> Fallible<String> {
    let email = email.trim().to_lowercase();
    let sound = email.len() <= LONGEST_EMAIL
        && !email.contains(|c: char| c.is_whitespace() || c.is_control())
        && email
            .split_once('@')
            .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty() && !host.contains('@'));
    if sound { Ok(email) } else { Err(Fault::new(400, "this is not an email address")) }
}
