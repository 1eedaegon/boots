//! Sign-in providers.

/// An OpenID Connect provider, such as Google. It is enabled when `SSO_<NAME>_ID` and
/// `SSO_<NAME>_SECRET` are set.
#[derive(Debug, Clone)]
pub struct Sso {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) issuer: String,
}

impl Sso {
    /// `name` is lowercase and used in `/api/sso/<name>`. `label` is shown to users. `issuer` is
    /// the base address of `/.well-known/openid-configuration`.
    pub fn new(name: &str, label: &str, issuer: &str) -> Self {
        Self { name: name.to_owned(), label: label.to_owned(), issuer: issuer.to_owned() }
    }

    pub fn google() -> Self {
        Self::new("google", "Google", "https://accounts.google.com")
    }
}
