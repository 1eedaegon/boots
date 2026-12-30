//! What comes back to a run from outside: what a call answered, a signal, and
//! what a person said.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::access::Caller;
use crate::app::WebhookEvent;
use crate::cx::{Error, Reply};
use crate::engine::{After, Engine, Fallible, Fault, HELD_MS, Launch, RACES, current, load, lost};
use crate::run::{RUNS, Run, StepRun, StepState};
use crate::spec::{Kind, STARTER, Step};
use crate::steps::{
    Place, Whose, answered_wait, asked, fail, finish, late, set, stuck, task_key, told_reply, visible, waits_at,
};
use crate::store::Key;
use crate::tx::Author;

/// Webhook deliveries that were processed, by hook and delivery id.
pub(crate) const HOOKS: &str = "_hook";
/// How often a call shows that it is under way: a few times before it is given up on.
const HOLD_AGAIN: Duration = Duration::from_millis(HELD_MS.unsigned_abs() / 4);

impl Engine {
    /// Makes a call and settles the run with its answer.
    pub(crate) async fn call(self: &Arc<Self>, launch: Launch) -> Fallible<()> {
        if !self.hurried.load(Ordering::SeqCst) {
            tokio::time::sleep(launch.wait).await;
        }
        let mut tx = self.tx();
        let Some(run) = load(&mut tx, &launch.run_id).await? else {
            return Ok(());
        };
        let Some(step) = run.plan.iter().find(|step| step.name == launch.step).cloned() else {
            return Ok(());
        };
        if !current(&run, &launch) {
            return Ok(());
        }
        if launch.attempt > 1 {
            self.meter.retries.with_label_values(&[&run.flow, &step.name]).inc();
        }
        let tx = Arc::new(Mutex::new(tx));
        let timeout = Duration::from_millis(u64::try_from(step.timeout_ms.unwrap_or_default()).unwrap_or(0));
        let work = self.handle(&launch.run_id, &run, &step, launch.undo, launch.attempt, &tx, false);
        let answer = tokio::select! {
            answer = tokio::time::timeout(timeout, work) => answer,
            () = self.hold(&launch) => unreachable!("it is held until it is answered"),
        };
        let answer = answer.unwrap_or_else(|_| Err(Error { message: "it took too long".to_owned(), refused: false }));
        if let Err(error) = &answer {
            let (run_id, flow, org, attempt) = (&launch.run_id, &run.flow, run.org(), launch.attempt);
            tracing::warn!(run = run_id, flow, step = step.name, org, attempt, error = error.message, "a call failed");
        }
        self.answered(&launch, &step, answer).await
    }

    /// Shows again and again that a call is under way, so that others take it up
    /// soon after this process dies, however long the call may take.
    async fn hold(&self, launch: &Launch) {
        loop {
            tokio::time::sleep(HOLD_AGAIN).await;
            if let Err(fault) = self.held(launch).await {
                tracing::warn!(run = launch.run_id, step = launch.step, error = fault.message, "a call was not held");
            }
        }
    }

    async fn held(&self, launch: &Launch) -> Fallible<()> {
        let mut tx = self.tx();
        let Some(mut run) = load(&mut tx, &launch.run_id).await?.filter(|run| current(run, launch)) else {
            return Ok(());
        };
        let until = tx.now + HELD_MS;
        if let Some(at) = run.steps.get_mut(&launch.step) {
            at.due_at = Some(until);
        }
        let kept = serde_json::to_value(&run).map_err(|error| Fault::new(500, error.to_string()))?;
        tx.put(Key::new(RUNS, &launch.run_id), &run.by, Some(kept), run.due_at()).await?;
        // If something else changed the run, the next turn is soon enough.
        tx.commit().await?;
        Ok(())
    }

    /// Keeps what a call answered, and goes on from it.
    async fn answered(self: &Arc<Self>, launch: &Launch, step: &Step, answer: Result<Reply, Error>) -> Fallible<()> {
        for race in 0..RACES {
            let mut tx = self.tx();
            let Some(mut run) = load(&mut tx, &launch.run_id).await? else {
                return Ok(());
            };
            if !current(&run, launch) {
                return Ok(());
            }
            let mut calls = After::default();
            match &answer {
                Ok(_) if launch.undo => {
                    let was = run.steps.get(&step.name).cloned().unwrap_or_default();
                    set(&mut run, step, StepRun { state: StepState::Undone, due_at: None, ..was });
                }
                Ok(reply) => {
                    if let Err(error) = finish(&mut run, step, reply.clone()) {
                        run = fail(&launch.run_id, run, step, error, &mut tx);
                    }
                }
                Err(error) => {
                    let retried = !error.refused
                        && self.again(&launch.run_id, &mut run, step, &error.message, tx.now, &mut calls).is_ok();
                    if !retried && launch.undo {
                        stuck(&launch.run_id, &mut run, step, &mut tx);
                    } else if !retried {
                        let error = Error { message: error.message.clone(), refused: error.refused };
                        run = fail(&launch.run_id, run, step, error, &mut tx);
                    }
                }
            }
            if self.settled(&launch.run_id, run, tx).await?.is_some() {
                self.follow(calls);
                return Ok(());
            }
            lost(race).await;
        }
        // Its time runs out, and it is taken up again under the same key.
        Err(Fault::raced())
    }

    /// Tells that `signal` came about `reference`, to the run that waits for it
    /// or to the one that will. Told again, it changes nothing.
    pub(crate) async fn signal(self: &Arc<Self>, signal: &str, reference: &str, told: Value) -> Fallible<()> {
        let place = Place::new(signal, reference);
        for race in 0..RACES {
            let mut tx = self.tx();
            let met = tx.get(&place.key).await?.body.unwrap_or_default();
            if let Some(before) = met.get("told") {
                if before["outcome"] != told["outcome"] {
                    let (came, now) = (before["outcome"].as_str(), told["outcome"].as_str());
                    tracing::warn!(signal, reference, came, now, "ignored a signal that came before, otherwise");
                }
                return Ok(());
            }
            let (waits, of) = (&met["waits"], &met["of"]);
            let kept =
                if waits.is_null() { json!({"told": told}) } else { json!({"told": told, "waits": waits, "of": of}) };
            tx.put(place.key.clone(), "", Some(kept), None).await?;
            let (run_id, step) = (waits["run"].as_str().unwrap_or(""), waits["step"].as_str().unwrap_or(""));
            let run = if run_id.is_empty() { None } else { load(&mut tx, run_id).await? };
            let committed = match run {
                Some(run) if waits_at(&run, step) => {
                    let run = answered_wait(run, step, told_reply(&told))?;
                    self.settled(run_id, run, tx).await?.is_some()
                }
                None if run_id.is_empty() => tx.commit().await?,
                // It ended without this, and may be removed by now.
                run => {
                    let kept = || Whose::deserialize(of).unwrap_or_default();
                    let of = run.as_ref().map_or_else(kept, Whose::from);
                    late(run_id, &of, step, &place, &told, &mut tx);
                    let started = self.start_told(&mut tx, of.depth).await?;
                    let committed = tx.commit().await?;
                    self.take_up(if committed { started } else { Vec::new() });
                    committed
                }
            };
            if committed {
                return Ok(());
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    /// Records an event from the webhook `hook` and starts the flows that are `on` it.
    /// The id of the delivery, the event and the runs are committed together.
    pub(crate) async fn received(self: &Arc<Self>, hook: &str, event: &WebhookEvent) -> Fallible<()> {
        for race in 0..RACES {
            let mut tx = self.tx();
            if let Some(once) = &event.once {
                let key = Key::new(HOOKS, &format!("{hook}:{once}"));
                if tx.get(&key).await?.body.is_some() {
                    return Ok(());
                }
                tx.put(key, "", Some(json!({"event": event.name, "about": event.about})), None).await?;
            }
            let about = Key::new(HOOKS, &event.about);
            if !about.fits() {
                return Err(Fault::new(400, "the id of the event is too long, or has a zero byte in it"));
            }
            tx.tell(event.name.clone(), &about, event.data.clone(), &Author::default());
            let started = self.start_told(&mut tx, 0).await?;
            if tx.commit().await? {
                self.take_up(started);
                return Ok(());
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    /// Answers a step that asks a person.
    pub(crate) async fn answer(
        self: &Arc<Self>,
        run_id: &str,
        step: &str,
        caller: &Caller,
        reply: Reply,
    ) -> Fallible<Run> {
        for race in 0..RACES {
            let mut tx = self.tx();
            let missing = || Fault::new(404, "there is no such run");
            let run = load(&mut tx, run_id).await?.ok_or_else(missing)?;
            let caller = &caller.within(&mut tx, run.org()).await?;
            if !visible(&run, caller) {
                return Err(missing());
            }
            let found = run.plan.iter().find(|one| one.name == step).cloned();
            let Some((found, Kind::Ask(role))) = found.as_ref().map(|found| (found, &found.kind)) else {
                return Err(Fault::new(404, "nobody is asked there"));
            };
            if role == STARTER {
                if !caller.may_see(&run.by) {
                    return Err(Fault::new(403, "this is for who started it to answer"));
                }
            } else if !caller.is_one_of(std::slice::from_ref(role), run.org().is_some()) {
                return Err(Fault::new(403, format!("this is for a {role} to answer")));
            } else if caller.account == run.by && !caller.is_admin() {
                return Err(Fault::new(403, format!("this is for another {role} to answer")));
            }
            let reply = Reply { out: json!({"by": caller.account, "data": reply.out}), ..reply.clone() };
            tx.put(task_key(run_id, found), &asked(&run, role), None, None).await?;
            if !waits_at(&run, step) {
                return Err(Fault::new(409, "this was answered already"));
            }
            let run = answered_wait(run, step, reply)?;
            if let Some(run) = self.settled(run_id, run, tx).await? {
                return Ok(run);
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use indexmap::IndexMap;

    use super::*;
    use crate::app::App;
    use crate::cx::Cx;
    use crate::engine::Start;
    use crate::store::{Memory, Store};

    const YAML: &str = "
name: a
roles: [customer]
records: {}
flows: { go: { on: POST /go, as: customer, steps: { call: { call: true, retry: 1, timeout: 10m } } } }";

    /// An engine over `store` whose one call does `work`, and how often it was made.
    fn engine<F, Fut>(store: &Arc<Memory>, work: F) -> (Arc<Engine>, Arc<AtomicU32>)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Reply, Error>> + Send + 'static,
    {
        let times = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&times);
        let app = App::new(YAML).on("go.call", move |_: Cx| {
            count.fetch_add(1, Ordering::SeqCst);
            work()
        });
        (Engine::new(app, Arc::<Memory>::clone(store)).unwrap(), times)
    }

    async fn go(engine: &Arc<Engine>) {
        let caller = Caller {
            account: "ann".to_owned(),
            role: "customer".to_owned(),
            member: None,
            key: None,
            epoch: None,
            via: None,
        };
        let start = Start { flow: "go".to_owned(), caller, params: IndexMap::new(), input: json!({}), key: None };
        engine.start(start).await.map_err(|fault| fault.message).unwrap();
    }

    async fn sweep(engine: &Arc<Engine>) {
        engine.sweep().await.map_err(|fault| fault.message).unwrap();
        // Longer than the first wait before a call is made again.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_that_takes_long_is_not_made_twice() {
        let (engine, times) = engine(&Arc::default(), std::future::pending);
        go(&engine).await;
        for _ in 0..50 {
            tokio::time::sleep(HOLD_AGAIN).await;
            engine.ahead.fetch_add(HELD_MS / 2, Ordering::SeqCst);
            sweep(&engine).await;
        }
        assert_eq!(times.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn who_only_answers_leaves_the_call_to_who_works() {
        let store = Arc::default();
        let (front, asked) = engine(&store, async || Ok(Reply::done()));
        front.works.store(false, Ordering::SeqCst);
        go(&front).await;
        front.quiet().await;
        assert_eq!(asked.load(Ordering::SeqCst), 0, "it may be stopped once it has answered");

        // At once, and as the first attempt: nothing was cut short.
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = Arc::clone(&attempts);
        let app = App::new(YAML).on("go.call", move |cx: Cx| {
            kept.lock().unwrap().push(cx.attempt());
            async { Ok(Reply::done()) }
        });
        let back = Engine::new(app, Arc::<Memory>::clone(&store)).unwrap();
        for _ in 0..3 {
            sweep(&back).await;
        }
        assert_eq!(*attempts.lock().unwrap(), [1]);
        assert!(store.due(i64::MAX, 10).await.unwrap().is_empty(), "the run is over");
    }

    #[test]
    fn what_a_killed_server_left_is_soon_taken_up_by_another() {
        let store = Arc::default();
        let runtime = || tokio::runtime::Runtime::new().unwrap();
        let (killed, other) = (runtime(), runtime());
        let (first, times) = engine(&store, std::future::pending);
        killed.block_on(async {
            go(&first).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        assert_eq!(times.load(Ordering::SeqCst), 1);
        killed.shutdown_background();

        let (second, times) = engine(&store, async || Ok(Reply::done()));
        second.ahead.fetch_add(HELD_MS - 5_000, Ordering::SeqCst);
        other.block_on(sweep(&second));
        assert_eq!(times.load(Ordering::SeqCst), 0, "it may still be under way");
        second.ahead.fetch_add(5_000, Ordering::SeqCst);
        other.block_on(sweep(&second));
        assert_eq!(times.load(Ordering::SeqCst), 1);
    }
}
