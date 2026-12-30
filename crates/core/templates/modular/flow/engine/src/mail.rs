//! Mail, and what sends it.

use std::future::Future;

use futures_util::future::BoxFuture;

use crate::cx::Result;

/// A mail to one address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub to: String,
    pub subject: String,
    pub text: String,
    /// The same as HTML, for readers that show it.
    pub html: Option<String>,
    /// The same at every attempt, for a service that takes an idempotency key.
    /// `cx.send` sets it.
    pub key: String,
}

impl Mail {
    pub fn new(to: &str, subject: &str, text: impl Into<String>) -> Self {
        Self { to: to.to_owned(), subject: subject.to_owned(), text: text.into(), html: None, key: String::new() }
    }

    /// Adds an HTML version. Escape what users wrote.
    pub fn html(self, html: impl Into<String>) -> Self {
        Self { html: Some(html.into()), ..self }
    }
}

/// Sends mail. An `async fn(Mail) -> flow::Result<()>` is one too. An error is
/// tried again, except `refuse`.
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
