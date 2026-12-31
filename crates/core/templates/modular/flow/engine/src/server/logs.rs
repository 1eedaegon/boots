//! Log output: to standard error and, with the feature `otel`, traces to a collector.
//!
//! `RUST_LOG` sets the level (default `info`; per crate: `warn,flow=debug`). `LOG_FORMAT=json`
//! writes one JSON object per line.

use std::io::IsTerminal;

use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, Registry, fmt};

use super::{Outcome, var};

/// Libraries whose log lines below `warn` are hidden: they are mostly of internal interest and can
/// contain request data. Name a library in `RUST_LOG` to see them.
const LIBRARIES: [&str; 10] = [
    "h2",
    "hyper",
    "hyper_util",
    "lettre",
    "opentelemetry",
    "opentelemetry_sdk",
    "reqwest",
    "rustls",
    "sqlx",
    "tower_http",
];

type Out = Box<dyn Layer<Registry> + Send + Sync>;

/// Sends the remaining spans when the server stops.
pub(super) struct Sending(#[cfg(feature = "otel")] Option<opentelemetry_sdk::trace::SdkTracerProvider>);

/// Starts logging, unless the app has installed its own subscriber.
pub(super) fn start(name: &str) -> Outcome<Sending> {
    let filter = filter(var("RUST_LOG").as_deref())?;
    let (spans, sending) = exported(name)?;
    let lines = lines(var("LOG_FORMAT").as_deref())?;
    let _ = tracing_subscriber::registry()
        .with(vec![lines].into_iter().chain(spans).collect::<Vec<_>>())
        .with(filter)
        .try_init();
    if !cfg!(feature = "otel") && var(ENDPOINT).is_some() {
        tracing::warn!("{ENDPOINT} is set, but no traces are sent: `flow` is built without the feature `otel`");
    }
    Ok(sending)
}

pub(super) fn filter(asked: Option<&str>) -> Outcome<Targets> {
    let asked: Targets = asked.unwrap_or("info").parse().map_err(|error| format!("RUST_LOG: {error}"))?;
    let level = asked.default_level().unwrap_or(LevelFilter::INFO);
    let libraries = LIBRARIES.map(|library| (library, level.min(LevelFilter::WARN)));
    Ok(Targets::new().with_default(level).with_targets(libraries).with_targets(asked.iter()))
}

fn lines(format: Option<&str>) -> Outcome<Out> {
    let lines = fmt::layer().with_writer(std::io::stderr);
    match format {
        Some("json") => Ok(lines.json().flatten_event(true).with_current_span(false).boxed()),
        None | Some("text") => Ok(lines.with_ansi(std::io::stderr().is_terminal()).with_target(false).boxed()),
        Some(other) => Err(format!("LOG_FORMAT: `{other}` is not `text` or `json`")),
    }
}

#[cfg(not(feature = "otel"))]
fn exported(_: &str) -> Outcome<(Option<Out>, Sending)> {
    Ok((None, Sending()))
}

/// The address of the collector. The library also reads the other `OTEL_*` variables.
const ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";

#[cfg(feature = "otel")]
fn exported(name: &str) -> Outcome<(Option<Out>, Sending)> {
    use opentelemetry::trace::TracerProvider;
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::trace::SdkTracerProvider;

    if var(ENDPOINT).is_none() {
        return Ok((None, Sending(None)));
    }
    let exporter = opentelemetry_otlp::SpanExporter::builder().with_http().build();
    let exporter = exporter.map_err(|error| format!("{ENDPOINT}: {error}"))?;
    let service = var("OTEL_SERVICE_NAME").unwrap_or_else(|| name.to_owned());
    let resource = Resource::builder().with_service_name(service).build();
    let provider = SdkTracerProvider::builder().with_batch_exporter(exporter).with_resource(resource).build();
    let layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("flow"));
    Ok((Some(layer.boxed()), Sending(Some(provider))))
}

impl Sending {
    #[cfg(not(feature = "otel"))]
    pub fn end(self) {}

    #[cfg(feature = "otel")]
    pub fn end(self) {
        if let Some(Err(error)) = self.0.map(|provider| provider.shutdown()) {
            tracing::warn!(%error, "the last spans were not sent");
        }
    }
}
