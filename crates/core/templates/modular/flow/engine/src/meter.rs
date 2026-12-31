//! What the app counts of itself, in the text format of Prometheus.

use std::sync::LazyLock;

use prometheus::core::Collector;
use prometheus::{HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, Opts, Registry, TextEncoder};

use crate::run::{Run, State};

/// In seconds. Most requests take milliseconds; a `call` step up to a minute.
const TIMES: [f64; 11] = [0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0, 30.0];

/// Of the whole process, as it is counted where no engine is at hand.
pub(crate) static RACES_LOST: LazyLock<IntCounter> = LazyLock::new(|| {
    let name = "flow_races_total";
    IntCounter::new(name, "Commits done over, since others changed the same at once").expect("the name is sound")
});

pub(crate) struct Meter {
    registry: Registry,
    pub requests: IntCounterVec,
    pub seconds: HistogramVec,
    runs: IntCounterVec,
    pub retries: IntCounterVec,
    /// Looked up when they are asked for.
    pub overdue: IntGauge,
    pub database: IntGauge,
}

impl Meter {
    pub fn new() -> Self {
        let counter = |name: &str, help: &str, labels: &[&str]| {
            IntCounterVec::new(Opts::new(name, help), labels).expect("the names are sound")
        };
        let gauge = |name: &str, help: &str| IntGauge::new(name, help).expect("the name is sound");
        let times =
            HistogramOpts::new("flow_request_seconds", "How long requests took to answer").buckets(TIMES.into());
        let meter = Self {
            registry: Registry::new(),
            requests: counter("flow_requests_total", "Requests answered", &["method", "route", "status"]),
            seconds: HistogramVec::new(times, &["method", "route"]).expect("the names are sound"),
            runs: counter("flow_runs_total", "Runs that ended", &["flow", "result"]),
            retries: counter("flow_retries_total", "Calls made again after they failed", &["flow", "step"]),
            overdue: gauge("flow_runs_overdue", "Runs due for more than 30 s, at most 1000"),
            database: gauge("flow_database_up", "Whether the database answered just now"),
        };
        let all: [Box<dyn Collector>; 7] = [
            Box::new(meter.requests.clone()),
            Box::new(meter.seconds.clone()),
            Box::new(meter.runs.clone()),
            Box::new(meter.retries.clone()),
            Box::new(meter.overdue.clone()),
            Box::new(meter.database.clone()),
            Box::new(RACES_LOST.clone()),
        ];
        for one in all {
            meter.registry.register(one).expect("each is there once");
        }
        meter
    }

    /// Counts `run` if it ended.
    pub fn ended(&self, run: &Run) {
        let result = match run.state {
            State::Done => "done",
            State::Failed => "failed",
            _ => return,
        };
        self.runs.with_label_values(&[run.flow.as_str(), result]).inc();
    }

    pub fn text(&self) -> Result<String, prometheus::Error> {
        TextEncoder::new().encode_to_string(&self.registry.gather())
    }
}
