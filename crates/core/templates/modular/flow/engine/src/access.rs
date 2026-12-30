//! Who may see and change what. Routes, flows and handlers all decide by the
//! functions here.
//!
//! A record belongs to an account, or to an organization if it is `of: org`.
//! The `owner` of its document is the id of one or the other. Roles count for
//! the first kind and grades within the organization for the second.

use serde::{Deserialize, Serialize};

use crate::api_key::{API_KEYS, ApiKey};
use crate::cx::ACCOUNTS;
use crate::engine::{Fallible, Fault};
use crate::spec::{ADMIN, Record, Spec};
use crate::store::{Key, StoreError};
use crate::tx::Tx;

/// Organizations, by id.
pub(crate) const ORGS: &str = "_org";
/// Memberships as `account:org`, owned by the account. This one is read to decide on access.
pub(crate) const MEMBERSHIPS: &str = "_membership";

pub(crate) const KEY_ENDED: &str = "this API key does not hold; make a new one";

/// Who asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub account: String,
    pub role: String,
    /// The organization the request is for, if it is for one.
    pub member: Option<Member>,
    /// The id of the API key that asks, which `account` made. None if a person does.
    pub key: Option<String>,
    /// The epoch of the token a person asks with. A new password raises that of the account.
    pub(crate) epoch: Option<i64>,
}

/// An organization and what someone is in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub org: String,
    pub grade: String,
}

impl Caller {
    /// The app itself, for what no person started.
    pub(crate) fn system() -> Self {
        Self { account: String::new(), role: ADMIN.to_owned(), member: None, key: None, epoch: None }
    }

    /// Turns the request away if, since it came, the account got a new password or was
    /// blocked. `tx` then fails if that happens before it commits. What would outlast
    /// the session, such as a key, is only made after this.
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

    /// Whether what belongs to the account `owner` is theirs, or they are an admin.
    pub fn may_see(&self, owner: &str) -> bool {
        self.is_admin() || self.account == owner
    }

    /// Whether `allowed` names them: by grade for what is of an organization, else by role.
    pub(crate) fn is_one_of(&self, allowed: &[String], of_org: bool) -> bool {
        match &self.member {
            Some(member) if of_org => Spec::allows(allowed, &member.grade),
            None if of_org => self.is_admin(),
            _ => Spec::allows(allowed, &self.role),
        }
    }

    /// Whether a `record` that belongs to `owner` is theirs, or their organization's.
    pub(crate) fn has(&self, record: &Record, owner: &str) -> bool {
        match &self.member {
            Some(member) if record.of_org => member.org == owner,
            None if record.of_org => self.is_admin(),
            _ => self.may_see(owner),
        }
    }

    /// Whether they may read the ones of others: in an organization, any of its own.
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

    /// The same person within `org`, without a membership if they have none. An
    /// admin is in every organization there is.
    /// A key is in its own and in no other, whatever its maker is in.
    pub(crate) async fn within(&self, tx: &mut Tx, org: Option<&str>) -> Result<Self, StoreError> {
        if self.key.is_some() {
            let member = self.member.clone().filter(|member| Some(member.org.as_str()) == org);
            return Ok(Self { member, ..self.clone() });
        }
        let grade = match org {
            Some(org) if self.is_admin() => {
                tx.get(&Key::new(ORGS, org)).await?.body.is_some().then(|| ADMIN.to_owned())
            }
            Some(org) => grade_of(tx, org, &self.account).await?,
            None => None,
        };
        let member = org.zip(grade).map(|(org, grade)| Member { org: org.to_owned(), grade });
        Ok(Self { member, ..self.clone() })
    }

    /// Turns the request away if, since it came, they were put out of the
    /// organization or got another grade, or the API key ended. `tx` then fails if
    /// that happens before it commits.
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
            now if now != self.member => Err(Fault::new(409, "your grade changed meanwhile; try again")),
            _ => Ok(()),
        }
    }
}

/// Since when an account manages an organization: its `standing`, and the version
/// of its membership, or 0 for an admin. What it made in the name of the
/// organization holds as long as this stays the same.
pub(crate) type Since = (i64, i64);

/// Whether `account` manages `org` by now, and since when.
pub(crate) async fn manages(tx: &mut Tx, top: &str, org: &str, account: &str) -> Result<Option<Since>, StoreError> {
    let found = tx.get(&Key::new(ACCOUNTS, account)).await?.body.unwrap_or_default();
    if found["blocked"] == true || found.is_null() {
        return Ok(None);
    }
    let standing = found["standing"].as_i64().unwrap_or(0);
    if found["role"] == ADMIN {
        return Ok(Some((standing, 0)));
    }
    let member = tx.get(&membership(org, account)).await?;
    Ok(member.body.filter(|body| body["grade"] == top).map(|_| (standing, member.version)))
}

/// How events name who did something.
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
