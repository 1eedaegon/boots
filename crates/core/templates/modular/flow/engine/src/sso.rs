//! Providers that people may sign in with instead of a password.

/// A provider of OpenID Connect, such as Google. It is offered once the environment
/// has the id and the secret of the app there: `SSO_<NAME>_ID` and `SSO_<NAME>_SECRET`.
#[derive(Debug, Clone)]
pub struct Sso {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) issuer: String,
}

impl Sso {
    /// `name` is lowercase, as in `/api/sso/<name>`; `label` is what people read;
    /// `issuer` is the address that `/.well-known/openid-configuration` comes after.
    pub fn new(name: &str, label: &str, issuer: &str) -> Self {
        Self { name: name.to_owned(), label: label.to_owned(), issuer: issuer.to_owned() }
    }

    pub fn google() -> Self {
        Self::new("google", "Google", "https://accounts.google.com")
    }
}
