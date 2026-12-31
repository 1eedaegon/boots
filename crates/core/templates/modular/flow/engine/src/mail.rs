//! Mail and mailers.

use std::future::Future;

use futures_util::future::BoxFuture;

use crate::cx::Result;

/// A mail to one address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub to: String,
    pub subject: String,
    pub text: String,
    /// HTML version, for mail clients that support it.
    pub html: Option<String>,
    /// Idempotency key for mail services; the same for all attempts. Set by `cx.send`.
    pub key: String,
}

impl Mail {
    pub fn new(to: &str, subject: &str, text: impl Into<String>) -> Self {
        Self { to: to.to_owned(), subject: subject.to_owned(), text: text.into(), html: None, key: String::new() }
    }

    /// Adds an HTML version. Escape user input.
    pub fn html(self, html: impl Into<String>) -> Self {
        Self { html: Some(html.into()), ..self }
    }
}

/// Sends mail. Implemented for `async fn(Mail) -> flow::Result<()>`. Errors are retried, except
/// `refuse`.
pub trait Mailer: Send + Sync + 'static {
    fn send(&self, mail: Mail) -> BoxFuture<'_, Result<()>>;
}

impl<F, Fut> Mailer for F
where
    F: Fn(Mail) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    fn send(&self, mail: Mail) -> BoxFuture<'_, Result<()>> {
        Box::pin(self(mail))
    }
}
