//! What is done every second or so beside the requests: what is due, what runs `every` so
//! often, the sums of usage, and removing what `keep` in `app.yaml` says is not kept.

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

/// How many records of what was used are added up together, and how often in one sweep.
const ADDED_TOGETHER: i64 = 5_000;
const MOST_ADDED: usize = 20;
/// How many of each kind are removed in one sweep.
const REMOVED_TOGETHER: i64 = 1_000;
/// How long nothing is looked for once nothing was left to remove.
const TIDY_AGAIN_MS: i64 = 60_000;
/// How long it is still known that there was something. By then no work is under way that saw it,
/// so none takes something new under the same id for it.
const FORGOTTEN_MS: i64 = 24 * HOUR_MS;
/// How far the clocks of servers may be apart.
const APART_MS: i64 = HOUR_MS;
/// Kinds of the server that hold for less than the shortest time `keep.keys` may say:
/// invitations, wrong passwords and letters, as counted.
const PASSING: [&str; 3] = ["_invite", "_failures", "_sent"];

impl Engine {
    /// Takes up what is due: runs a crash cut short, waits that ran out, and
    /// flows that run `every` so often.
    pub(crate) async fn sweep(self: &Arc<Self>) -> Fallible<()> {
        let now = self.now();
        self.take_up(self.store.due(now, 100).await?);
        for (name, flow) in &self.spec.flows {
            let Trigger::Every(period) = flow.on else {
                continue;
            };
            // One id for each stretch of time, so that one process starts it.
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

    /// Adds up what was used since the last time, a part at a time.
    async fn add_up(&self) -> Fallible<()> {
        for _ in 0..MOST_ADDED {
            if self.store.add_up(self.now(), ADDED_TOGETHER).await? < ADDED_TOGETHER {
                break;
            }
        }
        Ok(())
    }

    /// Removes a part of what is not kept any more. Several servers may do so at once.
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

    /// What is removed, and from before when.
    fn not_kept(&self, now: i64) -> Vec<(What<'_>, i64)> {
        let keep = &self.spec.keep;
        let mut old = Vec::new();
        if let Some(runs) = keep.runs {
            // That it is there shows that such a flow ran, until its next time comes.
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

    /// The flows that run `every` so often, and how long a run of each is needed.
    fn every(&self) -> impl Iterator<Item = (&str, i64)> {
        self.spec.flows.iter().filter_map(|(name, flow)| match flow.on {
            Trigger::Every(period) => Some((name.as_str(), period.saturating_add(APART_MS))),
            _ => None,
        })
    }
}
