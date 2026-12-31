//! Runs what `app.yaml` says with the handlers of the app.
//!
//! You should not need to read this crate to write an app: AGENTS.md says all
//! there is to know. What is public here is [`App`], [`Cx`], [`Reply`],
//! [`Result`], [`refuse`], [`Mail`] and, with the feature `server`, `main` and `Tester`.

#![cfg_attr(not(feature = "server"), allow(dead_code, reason = "handlers are written against the types alone"))]

// The tests inside share an app with those outside.
#[cfg(test)]
extern crate self as flow;

mod access;
mod answers;
mod api_key;
mod app;
mod background;
mod cx;
mod engine;
mod fields;
mod letter;
mod live;
mod mail;
mod meter;
mod run;
#[cfg(feature = "server")]
mod server;
mod spec;
mod sso;
mod steps;
mod store;
mod sweep;
mod tx;
mod usage;

pub use access::{Caller, Member};
pub use app::{App, Incoming, Signal, Signed, WebhookEvent};
pub use cx::{Cx, Error, Reply, Result, broken, refuse};
pub use engine::{Engine, Fault};
pub use letter::Letter;
pub use mail::{Mail, Mailer};
pub use serde_json::{Value, json};
pub use sso::Sso;
pub use store::{Memory, Store};
/// For what handlers log: `use flow::tracing;` and `tracing::info!(count, "sent")`. The run, flow and
/// step are there already.
pub use tracing;
pub use usage::{Usage, UsageHour};

#[cfg(feature = "server")]
pub use server::{Answer, Client, Server, Tester, main, main_with};
