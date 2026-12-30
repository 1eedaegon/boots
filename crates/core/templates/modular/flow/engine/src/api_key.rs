//! What is kept of an API key, and whether it still holds.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::access::{Caller, Member, Since, manages};
use crate::cx::ACCOUNTS;
use crate::spec::Spec;
use crate::store::{Key, StoreError};
use crate::tx::Tx;

/// Keys by their hash, owned by the organization or else the account.
pub(crate) const API_KEYS: &str = "_api_key";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ApiKey {
    pub name: String,
    /// The account that made it.
    pub by: String,
    /// The organization, if it is for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// Since when `by` managed the organization, as `manages` says, or else the
    /// `standing` of their account. The key ends when that changes, and does not
    /// hold again if it is changed back.
    pub since: Since,
    /// The grade there, or the role of the account.
    pub grade: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    /// The day it was last used, in ms. Not the moment, which would be a write for each request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<i64>,
}

impl ApiKey {
    pub fn of(body: Option<Value>) -> Option<Self> {
        serde_json::from_value(body?).ok()
    }

    /// Who asks with it, if it still holds.
    pub async fn caller(&self, tx: &mut Tx, id: &str, spec: &Spec) -> Result<Option<Caller>, StoreError> {
        if self.until.is_some_and(|until| until <= tx.now) {
            return Ok(None);
        }
        let key = Some(id.to_owned());
        let Some(org) = &self.org else {
            let maker = tx.get(&Key::new(ACCOUNTS, &self.by)).await?.body.unwrap_or_default();
            let standing = maker["standing"].as_i64().unwrap_or(0);
            let same = !maker.is_null() && maker["blocked"] != true && (standing, 0) == self.since;
            let caller = Caller {
                account: self.by.clone(),
                role: self.grade.clone(),
                member: None,
                key,
                epoch: None,
                via: None,
            };
            return Ok(same.then_some(caller));
        };
        let Some(top) = spec.grades.first() else {
            return Ok(None);
        };
        let holds = manages(tx, top, org, &self.by).await? == Some(self.since);
        let member = Some(Member { org: org.clone(), grade: self.grade.clone() });
        // It has no role, so it gets at nothing that is of an account.
        Ok(holds.then(|| Caller { account: self.by.clone(), role: String::new(), member, key, epoch: None, via: None }))
    }
}
