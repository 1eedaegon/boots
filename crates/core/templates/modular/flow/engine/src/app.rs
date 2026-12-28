//! An app: what `app.yaml` says, and the handlers that do the work of its steps.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::Value;

use crate::cx::{Cx, Result};
use crate::spec::Spec;

pub(crate) type Handler = Arc<dyn Fn(Cx) -> BoxFuture<'static, Result> + Send + Sync>;

pub(crate) type Reads = Arc<dyn Fn(Value) -> Option<Signal> + Send + Sync>;

/// How a service signs what it sends, and the environment variable that holds
/// the secret it signs with.
#[derive(Debug, Clone)]
pub enum Signed {
    /// Standard Webhooks, as Polar, Resend, OpenAI and Svix do.
    Standard(&'static str),
    Stripe(&'static str),
    Paddle(&'static str),
}

/// What a `wait: <name>` step waits for: that `name` came about `reference`.
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    pub(crate) name: String,
    pub(crate) reference: String,
    pub(crate) outcome: Option<String>,
    pub(crate) data: Value,
}

impl Signal {
    pub fn new(name: &str, reference: &str) -> Self {
        Self { name: name.to_owned(), reference: reference.to_owned(), outcome: None, data: Value::Null }
    }

    /// Came out as `outcome`, one of the step's `then`.
    pub fn to(self, outcome: &str) -> Self {
        Self { outcome: Some(outcome.to_owned()), ..self }
    }

    /// Hands `data` to the steps after.
    pub fn with(self, data: impl Serialize) -> Self {
        Self { data: serde_json::to_value(data).unwrap_or_default(), ..self }
    }
}

/// An app being put together: `App::new(include_str!("../app.yaml")).on("order.check", check)`.
pub struct App {
    yaml: String,
    handlers: HashMap<String, Handler>,
    pub(crate) hooks: HashMap<String, (Signed, Reads)>,
}

impl App {
    pub fn new(yaml: &str) -> Self {
        Self { yaml: yaml.to_owned(), handlers: HashMap::new(), hooks: HashMap::new() }
    }

    /// Does the step `step` (`<flow>.<step>`, or `<flow>.<step>.undo`) with `handler`,
    /// an `async fn(Cx) -> flow::Result`.
    pub fn on<F, Fut>(mut self, step: &str, handler: F) -> Self
    where
        F: Fn(Cx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result> + Send + 'static,
    {
        self.handlers.insert(step.to_owned(), Arc::new(move |cx| Box::pin(handler(cx))));
        self
    }

    /// Takes what a service sends to `POST /api/hooks/<name>`, once its signature
    /// is found right. `reads` says what it means, or `None` if nothing.
    pub fn hook<F>(mut self, name: &str, signed: Signed, reads: F) -> Self
    where
        F: Fn(Value) -> Option<Signal> + Send + Sync + 'static,
    {
        self.hooks.insert(name.to_owned(), (signed, Arc::new(reads)));
        self
    }

    /// The app checked: every problem of `app.yaml`, every step without a handler
    /// and every handler without a step, or what is ready to run.
    pub(crate) fn checked(self) -> std::result::Result<(Spec, HashMap<String, Handler>), Vec<String>> {
        let spec = Spec::parse(&self.yaml)?;
        let needed = spec.handlers();
        let missing = needed.iter().filter(|(name, _)| !self.handlers.contains_key(name)).map(|(name, _)| {
            let function = name.replace('.', "_");
            format!(
                "no handler for `{name}`: add `.on(\"{name}\", {function})` and `async fn {function}(cx: Cx) -> Result`"
            )
        });
        let mut idle: Vec<String> = self
            .handlers
            .keys()
            .filter(|name| !needed.iter().any(|(needed, _)| needed == *name))
            .map(|name| format!("`{name}` has a handler, but app.yaml has no such step"))
            .collect();
        idle.sort();
        let problems: Vec<String> = missing.chain(idle).collect();
        if problems.is_empty() { Ok((spec, self.handlers)) } else { Err(problems) }
    }

    /// The same check, for a test of its own or a tool.
    pub fn check(self) -> std::result::Result<Spec, Vec<String>> {
        self.checked().map(|(spec, _)| spec)
    }
}
