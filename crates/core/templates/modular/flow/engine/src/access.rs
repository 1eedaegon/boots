//! Access rules. Routes, flows and handlers all use the functions here.
//!
//! A record belongs to an account, or to an organization if it is `of: org`. The `owner` of its
//! document is the id of that account or organization. Roles apply to records of accounts, grades
//! to records of organizations.

use serde::{Deserialize, Serialize};

use crate::api_key::{API_KEYS, ApiKey};
use crate::cx::ACCOUNTS;
use crate::engine::{Fallible, Fault};
use crate::spec::{ADMIN, Record, Spec};
use crate::store::{Key, StoreError};
use crate::tx::Tx;

/// Organizations, by id.
pub(crate) const ORGS: &str = "_org";
/// Memberships as `account:org`, owned by the account. Access checks read this one.
pub(crate) const MEMBERSHIPS: &str = "_membership";

/// Error for a member who did not sign in with the enforced provider.
pub(crate) const OWN_PROVIDER: &str = "this organization requires sign-in with its own provider";
pub(crate) const KEY_ENDED: &str = "this API key is not valid; create a new one";

/// The caller of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub account: String,
    pub role: String,
    /// The organization the request is for, if it is for one.
    pub member: Option<Member>,
    /// The id of the API key used, created by `account`. None for a person.
    pub key: Option<String>,
    /// The epoch of the session token. Changing the password increments that of the account.
    pub(crate) epoch: Option<i64>,
    /// Set if the caller signed in with the provider of an organization. Such a session only has
    /// access to that organization, not even to the data of its own account, because the
    /// organization controls what the provider reports.
    pub(crate) via: Option<Via>,
}

/// The sign-in connection of an organization: its id, and the id of the connection, which changes
/// with the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Via {
    pub org: String,
    pub connection: String,
}

/// The connection of an organization to its own provider, by the id of the organization.
pub(crate) const CONNECTIONS: &str = "_connection";

/// An organization and the grade of a member in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub org: String,
    pub grade: String,
}

impl Caller {
    /// The app itself, for runs that no person started.
    pub(crate) fn system() -> Self {
        Self { account: String::new(), role: ADMIN.to_owned(), member: None, key: None, epoch: None, via: None }
    }

    /// Fails if the password was changed or the account blocked since the request arrived. `tx`
    /// fails if that happens before it commits. Call this before creating anything that outlives
    /// the session, such as a key.
    pub(crate) async fn still_signed_in(&self, tx: &mut Tx) -> Fallible<()> {
        let account = tx.get(&Key::new(ACCOUNTS, &self.account)).await?.body.unwrap_or_default();
        let ended = self.epoch.is_some_and(|epoch| account["epoch"] != epoch) || account["blocked"] == true;
        if ended { Err(Fault::new(401, "sign in again")) } else { Ok(()) }
    }

    pub fn is_admin(&self) -> bool {
        self.role == ADMIN
    }

    pub fn org(&self) -> Option<&str> {
        self.member.as_ref().map(|member| member.org.as_str())
    }

    /// The account or, apart from it, the key: `key:<id>`.
    pub(crate) fn who(&self) -> String {
        who(&self.account, self.key.as_deref())
    }

    /// Whether the caller is the account `owner` or an admin.
    pub fn may_see(&self, owner: &str) -> bool {
        self.is_admin() || self.account == owner
    }

    /// Whether `allowed` contains the caller's grade (for data of an organization) or role.
    pub(crate) fn is_one_of(&self, allowed: &[String], of_org: bool) -> bool {
        match &self.member {
            Some(member) if of_org => Spec::allows(allowed, &member.grade),
            None if of_org => self.is_admin(),
            _ => Spec::allows(allowed, &self.role),
        }
    }

    /// Whether a `record` with this `owner` belongs to the caller or their organization.
    pub(crate) fn has(&self, record: &Record, owner: &str) -> bool {
        match &self.member {
            Some(member) if record.of_org => member.org == owner,
            None if record.of_org => self.is_admin(),
            _ => self.may_see(owner),
        }
    }

    /// Whether the caller may read records of other owners. In an organization: all of its records.
    pub(crate) fn reads_all(&self, record: &Record) -> bool {
        match &self.member {
            Some(member) if record.of_org => record.read_by(&member.grade),
            None if record.of_org => self.is_admin(),
            _ => record.read_by(&self.role),
        }
    }

    pub(crate) fn may_read(&self, record: &Record, owner: &str) -> bool {
        if record.of_org {
            return self.has(record, owner) && self.reads_all(record);
        }
        self.reads_all(record) || self.has(record, owner)
    }

    /// The caller as a member of `org`, or without a membership if they have none. An admin has
    /// access to every organization. A key is limited to its own, regardless of its creator's
    /// memberships.
    pub(crate) async fn within(&self, tx: &mut Tx, org: Option<&str>) -> Fallible<Self> {
        if self.key.is_some() {
            let member = self.member.clone().filter(|member| Some(member.org.as_str()) == org);
            return Ok(Self { member, ..self.clone() });
        }
        let grade = match org {
            Some(org) if self.is_admin() => {
                tx.get(&Key::new(ORGS, org)).await?.body.is_some().then(|| ADMIN.to_owned())
            }
            Some(org) => self.grade_in(tx, org).await?,
            None => None,
        };
        let member = org.zip(grade).map(|(org, grade)| Member { org: org.to_owned(), grade });
        Ok(Self { member, ..self.clone() })
    }

    /// The caller's grade in `org`, if they are a member and signed in as the organization
    /// requires.
    async fn grade_in(&self, tx: &mut Tx, org: &str) -> Fallible<Option<String>> {
        if self.via.as_ref().is_some_and(|via| via.org != org) {
            return Ok(None);
        }
        let connection = Key::new(CONNECTIONS, org);
        tx.look_at(&[membership(org, &self.account), connection.clone()]).await?;
        let grade = grade_of(tx, org, &self.account).await?;
        let kept = tx.get(&connection).await?.body.unwrap_or_default();
        match &self.via {
            Some(via) if kept["id"] != via.connection => Err(Fault::new(401, "sign in again")),
            None if grade.is_some() && kept["enforced"] == true => Err(Fault::new(403, OWN_PROVIDER)),
            _ => Ok(grade),
        }
    }

    /// Fails if the caller was removed from the organization, got another grade, or their API key
    /// ended since the request arrived. `tx` fails if that happens before it commits.
    pub(crate) async fn still_may(&self, tx: &mut Tx, spec: &Spec) -> Fallible<()> {
        if let Some(id) = &self.key {
            let ended = || Fault::new(401, KEY_ENDED);
            let kept = tx.get(&Key::new(API_KEYS, id)).await?.body;
            let kept = ApiKey::of(kept).ok_or_else(ended)?;
            return kept.caller(tx, id, spec).await?.map(|_| ()).ok_or_else(ended);
        }
        if self.member.is_none() {
            return Ok(());
        }
        match self.within(tx, self.org()).await?.member {
            None => Err(Fault::new(404, "there is no such organization")),
            now if now != self.member => Err(Fault::new(409, "your grade has changed; try again")),
            _ => Ok(()),
        }
    }
}

/// Identifies the period in which an account manages an organization: its `standing` and the
/// version of its membership, or 0 for an admin. Keys and invitations it created are valid as long
/// as this does not change.
pub(crate) type Since = (i64, i64);

/// Whether `account` currently manages `org`, and since when.
pub(crate) async fn manages(tx: &mut Tx, top: &str, org: &str, account: &str) -> Result<Option<Since>, StoreError> {
    let found = tx.get(&Key::new(ACCOUNTS, account)).await?.body.unwrap_or_default();
    if found["blocked"] == true || found.is_null() {
        return Ok(None);
    }
    if let Some(provider) = found["provider"].as_str() {
        // Accounts of a provider lose this when the organization removes the provider or changes
        // its issuer or client id.
        let connection = tx.get(&Key::new(CONNECTIONS, org)).await?.body.unwrap_or_default();
        if connection["origin"] != provider {
            return Ok(None);
        }
    }
    let standing = found["standing"].as_i64().unwrap_or(0);
    if found["role"] == ADMIN {
        return Ok(Some((standing, 0)));
    }
    let member = tx.get(&membership(org, account)).await?;
    Ok(member.body.filter(|body| body["grade"] == top).map(|_| (standing, member.version)))
}

/// The value of `by` in events.
pub(crate) fn who(account: &str, key: Option<&str>) -> String {
    key.map_or_else(|| account.to_owned(), |key| format!("key:{key}"))
}

/// The grade `account` has in `org`, if it is a member.
pub(crate) async fn grade_of(tx: &mut Tx, org: &str, account: &str) -> Result<Option<String>, StoreError> {
    let kept = tx.get(&membership(org, account)).await?.body;
    Ok(kept.and_then(|body| body["grade"].as_str().map(str::to_owned)))
}

pub(crate) fn membership(org: &str, account: &str) -> Key {
    Key::new(MEMBERSHIPS, &format!("{account}:{org}"))
}
