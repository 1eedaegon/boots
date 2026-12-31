//! Accounts with email and password, and their session tokens.
//!
//! A token only identifies the account. Permissions are read on every request, so removing a role
//! or blocking an account takes effect immediately. A new password invalidates all older tokens.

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

/// The account of each email. An email has at most one account.
pub(super) const EMAILS: &str = "_email";
/// Recent failed sign-ins per email.
pub(crate) const FAILURES: &str = "_failures";
/// The header with the organization of a request.
pub(super) const IN_ORG: &str = "x-org";
/// Error for a session of an organization's provider that accesses anything outside that
/// organization.
pub(super) const ONE_ORG: &str = "this session is only valid for your organization; sign in to your account for this";
const TOKEN_DAYS: i64 = 30;
/// How long a session of an organization's provider lasts. It is short because the user may have
/// been removed at the provider.
const VIA_DAYS: i64 = 1;
const DEVICE_DAYS: i64 = 180;
pub(super) const DAY_MS: i64 = 86_400_000;
const SHORTEST_PASSWORD: usize = 10;
const LONGEST_PASSWORD: usize = 200;
const LONGEST_EMAIL: usize = 254;
/// How many tokens are revoked individually before all are revoked at once.
const MOST_SIGNED_OUT: usize = 50;
/// The number of wrong passwords without a delay. Each further one doubles the delay.
const FREE_FAILURES: u64 = 5;
const FIRST_WAIT_MS: i64 = 15_000;
const LONGEST_WAIT_MS: i64 = 60_000;
/// The number of concurrent password hashes. Each uses 19 MiB and one core.
const HASHED_AT_ONCE: usize = 4;
/// The maximum number of waiting hashes. Further requests are rejected.
const HASHES_WAITING: usize = 64;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Account {
    pub email: String,
    pub role: String,
    /// The password hash; empty for accounts that only sign in with a provider.
    pub password: String,
    /// Tokens with an earlier epoch are invalid.
    pub epoch: i64,
    #[serde(default)]
    pub blocked: bool,
    /// Incremented when the role changes or an admin blocks the account. This invalidates its API
    /// keys and invitations.
    #[serde(default)]
    pub standing: i64,
    /// Revoked tokens and their expiry.
    #[serde(default)]
    pub signed_out: Vec<(String, i64)>,
    /// Whether the email address was confirmed.
    #[serde(default)]
    pub confirmed: bool,
    /// The `origin` of the organization's connection, for accounts created by its provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// The content of a token.
struct Token {
    account: String,
    epoch: i64,
    until: i64,
    id: String,
    via: Option<Via>,
}

/// Changes of an account by an admin.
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
    /// The device token from an earlier sign-in.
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
        serde_json::from_value(body).map_err(|error| Fault::new(500, format!("an account is invalid: {error}")))
    }
}

/// The credential in `headers`: a token or an API key.
pub(super) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")
}

/// The signed content of a device token.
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
            return Err(Fault::new(403, "sign-up is closed; ask an admin for an account"));
        }
        let role = self.engine.spec.roles[0].clone();
        let email = sound_email(&given.email)?;
        let password = self.hashed(given.password).await?;
        let account = Account::new(email, password, &role);
        let id = self.open_as(&account, self.links).await?;
        Ok(self.signed_in(&id, &account))
    }

    /// Creates an account. Its email must not have one yet.
    pub async fn open(&self, given: Credentials, role: &str) -> Fallible<(String, Account)> {
        let email = sound_email(&given.email)?;
        self.known_role(role)?;
        let password = self.hashed(given.password).await?;
        let account = Account::new(email, password, role);
        Ok((self.open_as(&account, false).await?, account))
    }

    /// If `confirms`, sends a mail to confirm the address.
    pub(super) async fn open_as(&self, account: &Account, confirms: bool) -> Fallible<String> {
        let id = &new_id(self.engine.now());
        let work = |mut tx: Tx| async move {
            let key = Key::new(EMAILS, &account.email);
            if tx.get(&key).await?.body.is_some() {
                return Err(Fault::new(409, "this email already has an account"));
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
        let wrong = || Fault::new(401, "wrong email or password");
        let email = plain_email(&given.email).ok_or_else(wrong)?;
        let mut tx = self.engine.tx();
        let id = tx.get(&Key::new(EMAILS, &email)).await?;
        let id = id.body.as_ref().and_then(|body| body["account"].as_str()).unwrap_or("").to_owned();
        let account = Account::read(&tx.get(&Key::new(ACCOUNTS, &id)).await?).ok();
        // Known devices are not delayed by failed attempts of others.
        let device = given.device.filter(|device| account.as_ref().is_some_and(|account| self.knows(device, account)));
        let tries = device.map_or_else(|| email.clone(), |device| format!("{email} {device}"));
        self.count_try(&tries).await?;
        // Takes the same time whether or not the email has an account or a password.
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
        // A concurrent attempt still counts.
        tx.commit().await?;
        Ok(())
    }

    /// Counts an attempt before checking it, so that concurrent attempts are all counted, and
    /// rejects it if there were too many. A successful one resets the counter.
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

    /// Changes the password and ends all other sessions.
    pub async fn new_password(&self, headers: &HeaderMap, given: NewPassword) -> Fallible<Value> {
        let (token, account) = self.token_of(headers).await?;
        if token.via.is_some() {
            return Err(Fault::new(403, ONE_ORG));
        }
        // Someone with a stolen token must not be able to guess the password, nor block the owner
        // from changing it.
        let tries = format!("{} {}", token.account, token.id);
        self.count_try(&tries).await?;
        if !self.matches(given.old, Some(account.password.clone())).await? {
            return Err(Fault::new(403, "the old password is wrong"));
        }
        self.clear_tries(&tries).await?;
        let password = self.hashed(given.new).await?;
        let change = Change { role: None, password: None, blocked: None };
        let account = self.changed(&token.account, change, Some(password), Some(token.epoch)).await?;
        Ok(self.signed_in(&token.account, &account))
    }

    /// Changes an account for an admin.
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

    /// For changes by the owner, `epoch` is that of their token. It must still be current: a
    /// password change in between has ended the session.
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

    /// Creates an admin with `email`. If an account with that email exists, its password is
    /// replaced by the given one.
    pub async fn ensure_admin(&self, email: &str, password: &str) -> Fallible<()> {
        let email = sound_email(email)?;
        let mut tx = self.engine.tx();
        let found = tx.get(&Key::new(EMAILS, &email)).await?.body.unwrap_or_default();
        let Some(id) = found["account"].as_str() else {
            let opened = self.open(Credentials { email, password: password.to_owned(), device: None }, ADMIN).await;
            // Another process may have created it at the same time.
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

    /// The caller of a request for data of their account. API keys are rejected; use
    /// `caller_or_key` for requests that programs may send. Sessions of an organization's provider
    /// are rejected too.
    pub async fn caller(&self, headers: &HeaderMap) -> Fallible<Caller> {
        let caller = self.anyone(headers).await?;
        if caller.via.is_some() {
            return Err(Fault::new(403, ONE_ORG));
        }
        Ok(caller)
    }

    /// The same, including sessions of an organization's provider. These have no role and are
    /// members of that organization.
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

    /// The caller within the organization `org`, or the one in `x-org`. Non-members get the same
    /// error as for an unknown organization.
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
            return Err(Fault::new(403, "API keys cannot do this"));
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

    /// Revokes the token in `headers`. Tokens of other devices stay valid.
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

    /// The same for sessions of an organization's provider. No device token is issued, because they
    /// did not prove that they know the password.
    pub fn signed_in_via(&self, id: &str, account: &Account, via: &Via) -> Value {
        let mut seen = account.seen(id);
        seen["via"] = json!(via.org);
        json!({"token": self.token(id, account.epoch, Some(via)), "account": seen})
    }

    fn token(&self, account: &str, epoch: i64, via: Option<&Via>) -> String {
        let now = self.engine.now();
        let days = if via.is_some() { VIA_DAYS } else { TOKEN_DAYS };
        // Tokens issued at the same moment differ, so that each can be revoked individually.
        let said = format!("{account}.{epoch}.{}.{}", now + days * DAY_MS, new_id(now));
        let said = via.map_or(said.clone(), |via| format!("{said}.{}.{}", via.org, via.connection));
        format!("{said}.{}", self.signer.signature("token", &said))
    }

    /// The account and epoch of a valid token.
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

    /// Proves only that a device signed in to `account` before. A new password invalidates it.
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

    /// Runs `work` on a blocking thread, with limited concurrency.
    async fn hashing<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> Fallible<T> {
        let busy = || Fault::new(503, "too many concurrent sign-ins; try again in a moment");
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

/// A hash that matches no known password.
fn nobodys() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| hash(&new_id(0)).unwrap_or_default())
}

/// `email` in the normalized form used for lookup.
fn plain_email(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    (email.len() <= LONGEST_EMAIL).then_some(email)
}

/// Stricter check for new accounts and mail: only a plain address. `x<ann@example.com>` would
/// create a different account whose mail goes to Ann.
pub(super) fn sound_email(email: &str) -> Fallible<String> {
    const MARKS: &str = "<>()[],;:\\\"";
    let sound = |email: &String| {
        !email.contains(|c: char| c.is_whitespace() || c.is_control() || MARKS.contains(c))
            && email.parse::<lettre::Address>().is_ok()
    };
    plain_email(email).filter(sound).ok_or_else(|| Fault::new(400, "this is not an email address"))
}
