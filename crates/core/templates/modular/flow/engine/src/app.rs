//! An app: what `app.yaml` says, and the handlers that do the work of its steps.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::Value;

use crate::cx::{Cx, Result};
use crate::letter::{Letter, worded};
use crate::mail::{Mail, Mailer};
use crate::spec::{Flow, Spec};
use crate::sso::Sso;

pub(crate) type Handler = Arc<dyn Fn(Cx) -> BoxFuture<'static, Result> + Send + Sync>;

/// Words a letter, given to whom it goes and its link.
pub(crate) type Words = Arc<dyn Fn(&str, &Letter, &str) -> Mail + Send + Sync>;

pub(crate) type Reads = Arc<dyn Fn(Value) -> Option<Incoming> + Send + Sync>;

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

/// An event reported by a webhook. It starts every flow that is `on` its name.
#[derive(Debug, Clone, PartialEq)]
pub struct WebhookEvent {
    pub(crate) name: String,
    pub(crate) about: String,
    pub(crate) once: Option<String>,
    pub(crate) data: Value,
}

impl WebhookEvent {
    /// `about` is what the flow gets as `cx.id()`, such as the subscription id.
    pub fn new(name: &str, about: &str) -> Self {
        Self { name: name.to_owned(), about: about.to_owned(), once: None, data: Value::Null }
    }

    /// The provider's id of the webhook. A second delivery with the same id is ignored.
    pub fn once(self, id: &str) -> Self {
        Self { once: Some(id.to_owned()), ..self }
    }

    /// The input of the flow, read with `cx.input()`.
    pub fn with(self, data: impl Serialize) -> Self {
        Self { data: serde_json::to_value(data).unwrap_or_default(), ..self }
    }
}

/// What a webhook means. Convert either type with `.into()` if a hook returns both.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Signal(Signal),
    Event(WebhookEvent),
}

impl From<Signal> for Incoming {
    fn from(signal: Signal) -> Self {
        Self::Signal(signal)
    }
}

impl From<WebhookEvent> for Incoming {
    fn from(event: WebhookEvent) -> Self {
        Self::Event(event)
    }
}

/// An app being put together: `App::new(include_str!("../app.yaml")).on("order.check", check)`.
pub struct App {
    yaml: String,
    handlers: HashMap<String, Handler>,
    pub(crate) hooks: HashMap<String, (Signed, Reads)>,
    pub(crate) mailer: Option<Arc<dyn Mailer>>,
    pub(crate) sso: Vec<Sso>,
    pub(crate) link: Option<String>,
    words: Option<Words>,
    /// Flows of the engine's own, which are not in app.yaml.
    built_in: Vec<(String, Flow, String, Handler)>,
}

impl App {
    pub fn new(yaml: &str) -> Self {
        Self {
            yaml: yaml.to_owned(),
            handlers: HashMap::new(),
            hooks: HashMap::new(),
            mailer: None,
            sso: Vec::new(),
            link: None,
            words: None,
            built_in: Vec::new(),
        }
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
    /// is found right. `reads` returns a [`Signal`] to end a `wait`, a [`WebhookEvent`]
    /// to start flows, or `None` to ignore it.
    pub fn hook<F, T>(mut self, name: &str, signed: Signed, reads: F) -> Self
    where
        F: Fn(Value) -> Option<T> + Send + Sync + 'static,
        T: Into<Incoming>,
    {
        self.hooks.insert(name.to_owned(), (signed, Arc::new(move |body| reads(body).map(Into::into))));
        self
    }

    /// Sends mail with `mailer` rather than over SMTP, such as through a service's API.
    pub fn mailer(self, mailer: impl Mailer) -> Self {
        Self { mailer: Some(Arc::new(mailer)), ..self }
    }

    /// Lets people sign in with a provider: `.sso(Sso::google())`.
    pub fn sso(mut self, provider: Sso) -> Self {
        self.sso.push(provider);
        self
    }

    /// What opens the desktop and mobile apps when signing in with a provider leads back
    /// to them: a scheme, such as `com.example.app`, or an address, such as
    /// `https://example.com/open`. Any app on a device can register a scheme; the address
    /// opens only the app that its domain names.
    pub fn app_link(self, link: &str) -> Self {
        Self { link: Some(link.to_owned()), ..self }
    }

    /// Words the mail that the app sends of its own accord: `words` is given the
    /// address, what the mail is for and the link to put in it.
    pub fn letters(self, words: impl Fn(&str, &Letter, &str) -> Mail + Send + Sync + 'static) -> Self {
        Self { words: Some(Arc::new(words)), ..self }
    }

    /// The words of the app, or those of the engine with the app's name in them.
    pub(crate) fn words(&self) -> Words {
        self.words.clone().unwrap_or_else(|| {
            let name = self.name();
            Arc::new(move |to, letter, link| worded(&name, to, letter, link))
        })
    }

    /// The one in `app.yaml`.
    pub(crate) fn name(&self) -> String {
        Spec::parse(&self.yaml).map(|spec| spec.name).unwrap_or_default()
    }

    pub(crate) fn has_orgs(&self) -> bool {
        Spec::parse(&self.yaml).is_ok_and(|spec| !spec.grades.is_empty())
    }

    /// Adds a flow of the engine's own with one step.
    pub(crate) fn built_in<F, Fut>(mut self, name: &str, flow: Flow, step: &str, handler: F) -> Self
    where
        F: Fn(Cx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result> + Send + 'static,
    {
        let handler: Handler = Arc::new(move |cx| Box::pin(handler(cx)));
        self.built_in.push((name.to_owned(), flow, format!("{name}.{step}"), handler));
        self
    }

    /// What is ready to run, with the engine's own flows.
    pub(crate) fn ready(mut self) -> std::result::Result<(Spec, HashMap<String, Handler>), Vec<String>> {
        let built_in = std::mem::take(&mut self.built_in);
        let (mut spec, mut handlers) = self.checked()?;
        for (name, flow, step, handler) in built_in {
            spec.flows.insert(name, flow);
            handlers.insert(step, handler);
        }
        Ok((spec, handlers))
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
