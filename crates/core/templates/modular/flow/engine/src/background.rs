//! Work that continues after the request that started it was answered.

use std::sync::Arc;

use tracing::Instrument;

use crate::engine::{After, Busy, Engine, Fallible};

tokio::task_local! {
    /// The id of the request that caused the current work.
    pub(crate) static REQUEST: String;
}

impl Engine {
    pub(crate) fn follow(self: &Arc<Self>, after: After) {
        for launch in after.calls {
            let run_id = launch.run_id.clone();
            self.in_background(run_id, move |engine| async move { engine.call(launch).await });
        }
        self.take_up(after.started);
    }

    /// Continues `runs` in the background, if this process runs calls.
    pub(crate) fn take_up(self: &Arc<Self>, runs: Vec<String>) {
        if !self.works() {
            return;
        }
        for run_id in runs {
            self.in_background(run_id.clone(), move |engine| async move {
                let advanced = engine.advance(&run_id).await;
                if advanced.as_ref().is_err_and(|fault| fault.status != 503) {
                    engine.put_off(&run_id).await?;
                }
                advanced.map(|_| ())
            });
        }
    }

    /// Runs `work` in a span of its own with the id of the request. The span of the request ends with
    /// its response, but this can take much longer.
    fn in_background<F, Fut>(self: &Arc<Self>, run: String, work: F)
    where
        F: FnOnce(Arc<Self>) -> Fut + Send + 'static,
        Fut: Future<Output = Fallible<()>> + Send + 'static,
    {
        let busy = Busy::new(self);
        let engine = Arc::clone(self);
        let request = REQUEST.try_with(String::clone).ok();
        let span = tracing::error_span!(parent: None, "work", request);
        span.follows_from(tracing::Span::current());
        let work = async move {
            if let Err(fault) = work(engine).await {
                // The run is still due and will be picked up again.
                tracing::warn!(run, error = fault.message, "a run was postponed");
            }
            drop(busy);
        }
        .instrument(span);
        match request {
            Some(request) => tokio::spawn(REQUEST.scope(request, work)),
            None => tokio::spawn(work),
        };
    }
}
