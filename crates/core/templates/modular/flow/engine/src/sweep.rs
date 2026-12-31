//! Periodic work: due runs, `every` flows, usage sums, and removing old data according to `keep` in
//! `app.yaml`.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::access::Caller;
use crate::answers::HOOKS;
use crate::engine::{Engine, Fallible, KEYS, SIGNALS, TASKS, load};
use crate::run::{RUNS, Run};
use crate::spec::Trigger;
use crate::steps::new_run;
use crate::store::{Old, What};
use crate::usage::HOUR_MS;

/// How many usage records are summed per batch, and the number of batches per sweep.
const ADDED_TOGETHER: i64 = 5_000;
const MOST_ADDED: usize = 20;
/// The maximum number of removed items of each kind per sweep.
const REMOVED_TOGETHER: i64 = 1_000;
/// How long to pause after nothing was left to remove.
const TIDY_AGAIN_MS: i64 = 60_000;
/// How long ids and versions of removed documents are kept. By then no active transaction can have
/// read the old document.
const FORGOTTEN_MS: i64 = 24 * HOUR_MS;
/// The maximum clock difference between servers.
const APART_MS: i64 = HOUR_MS;
/// Internal kinds that are valid for less than the minimum of `keep.keys`: invitations, failed
/// sign-ins and letter counters.
const PASSING: [&str; 3] = ["_invite", "_failures", "_sent"];

impl Engine {
    /// Processes due work: interrupted runs, expired waits, and `every` flows.
    pub(crate) async fn sweep(self: &Arc<Self>) -> Fallible<()> {
        let now = self.now();
        self.take_up(self.store.due(now, 100).await?);
        for (name, flow) in &self.spec.flows {
            let Trigger::Every(period) = flow.on else {
                continue;
            };
            // One id per period, so that only one process starts it.
            let run_id = format!("every-{name}-{}", now / period);
            let mut tx = self.tx();
            if load(&mut tx, &run_id).await?.is_none() {
                let run = Run { about: run_id.clone(), ..new_run(name, &flow.steps, &Caller::system(), now) };
                self.settled(&run_id, run, tx).await?;
            }
        }
        self.add_up().await?;
        self.tidy(now).await
    }

    /// Sums new usage records in batches.
    async fn add_up(&self) -> Fallible<()> {
        for _ in 0..MOST_ADDED {
            if self.store.add_up(self.now(), ADDED_TOGETHER).await? < ADDED_TOGETHER {
                break;
            }
        }
        Ok(())
    }

    /// Removes a batch of old data. Several servers can do this at once.
    async fn tidy(&self, now: i64) -> Fallible<()> {
        if now < self.tidied.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut more = false;
        for (what, before) in self.not_kept(now) {
            more |= self.store.remove(Old { what, before, now, limit: REMOVED_TOGETHER }).await? >= REMOVED_TOGETHER;
        }
        self.tidied.store(if more { now } else { now + TIDY_AGAIN_MS }, Ordering::SeqCst);
        Ok(())
    }

    /// What to remove, and the cutoff time.
    fn not_kept(&self, now: i64) -> Vec<(What<'_>, i64)> {
        let keep = &self.spec.keep;
        let mut old = Vec::new();
        if let Some(runs) = keep.runs {
            // This run marks that the flow ran in its period, so it is needed until the next one.
            let longer: Vec<(&str, i64)> = self.every().filter(|(_, needed)| *needed > runs).collect();
            old.extend(longer.iter().map(|(flow, needed)| (What::RunsOf(flow), now - needed)));
            old.push((What::Docs(RUNS, longer.iter().map(|(flow, _)| *flow).collect()), now - runs));
        }
        if let Some(keys) = keep.keys {
            let kinds = [KEYS, SIGNALS, HOOKS].into_iter().chain(PASSING);
            old.extend(kinds.map(|kind| (What::Docs(kind, Vec::new()), now - keys)));
            old.push((What::Usage, now - keys));
        }
        if let Some(events) = keep.events {
            old.push((What::Events, now - events));
        }
        if keep.runs.is_some() || keep.keys.is_some() {
            let kinds = [RUNS, TASKS, KEYS, SIGNALS, HOOKS].into_iter().chain(PASSING);
            old.push((What::Removed(kinds.collect()), now - FORGOTTEN_MS));
        }
        old
    }

    /// The `every` flows, and how long a run of each is needed.
    fn every(&self) -> impl Iterator<Item = (&str, i64)> {
        self.spec.flows.iter().filter_map(|(name, flow)| match flow.on {
            Trigger::Every(period) => Some((name.as_str(), period.saturating_add(APART_MS))),
            _ => None,
        })
    }
}
