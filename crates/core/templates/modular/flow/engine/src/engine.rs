//! Runs flows. All steps that need no outside call run immediately and are committed in one
//! transaction: their writes, the events, and the runs those events start. A `call` step starts
//! after that commit, and its result is committed with the steps that follow.
//!
//! Work that lost a race (something it read has changed) is repeated on the current data. Work
//! interrupted by a crash is continued by the next process that looks for due runs, so any number
//! of processes can share one database.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};
use tracing::Instrument;

use crate::access::{Caller, Member, ORGS};
use crate::app::{App, Handler};
use crate::cx::{Cx, Error, Reply, refuse};
use crate::live::Lives;
use crate::mail::Mailer;
use crate::meter::{Meter, RACES_LOST};
use crate::run::{RUNS, Run, State, StepRun, StepState};
use crate::spec::{About, After as Led, Kind, ORG, Spec, Step, TIMEOUT, Trigger};
use crate::steps::{
    Claim, Whose, asked, awaited, claim, close, end, fail, finish, late, new_run, ready, set, state_of, stuck,
    task_key, told_reply,
};
use crate::store::{Key, Store, StoreError, fits};
use crate::tx::{Author, Told, Tx};
use crate::usage::Recorder;

/// The document kind of signals and of the steps that wait for them.
pub(crate) const SIGNALS: &str = "_signal";
/// The document kind of open `ask` steps. `steps::asked` returns their owner.
pub(crate) const TASKS: &str = "_task";
/// The document kind of idempotency keys of started runs.
pub(crate) const KEYS: &str = "_key";
/// The lease of a process on a run. After that, others may take it over.
const TAKEN_MS: i64 = 10_000;
/// How long after its last lease renewal a call counts as interrupted.
pub(crate) const HELD_MS: i64 = 15_000;
/// How long a run that fails to continue is postponed.
const PUT_OFF_MS: i64 = 60_000;
/// The first retry delay of a call; doubled each time.
const FIRST_BACKOFF_MS: i64 = 500;
const LONGEST_BACKOFF_MS: i64 = 60_000;
/// How often work is repeated after losing a race.
pub(crate) const RACES: u32 = 200;
/// The longest chain of events that start each other.
const DEEPEST: u32 = 16;
/// Shown to callers instead of internal errors.
pub(crate) const HIDDEN: &str = "something went wrong";

/// Error for a request that must name an organization but does not.
pub(crate) const NO_ORG: &str = "name the organization: send its id as `x-org`, or call /api/orgs/{org}/...";

/// Why a request was rejected, before or instead of running anything.
#[derive(Debug)]
pub struct Fault {
    pub status: u16,
    pub message: String,
}

impl Fault {
    pub(crate) fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }

    /// Every attempt lost a race.
    pub(crate) fn raced() -> Self {
        Self::new(503, "too many concurrent changes; try again in a moment")
    }
}

impl From<StoreError> for Fault {
    fn from(error: StoreError) -> Self {
        if let StoreError::Unfit(why) = error {
            return Self::new(400, why);
        }
        tracing::error!(%error, "the store failed");
        Self::new(503, "try again in a moment")
    }
}

pub(crate) type Fallible<T> = Result<T, Fault>;

/// How a run is started.
pub(crate) struct Start {
    pub flow: String,
    pub caller: Caller,
    pub params: IndexMap<String, String>,
    pub input: Value,
    /// The caller's idempotency key. The same key starts one run.
    pub key: Option<String>,
}

/// A call to start after the run is committed.
pub(crate) struct Launch {
    pub(crate) run_id: String,
    pub(crate) step: String,
    pub(crate) attempt: u32,
    pub(crate) undo: bool,
    pub(crate) wait: Duration,
}

/// Work to do after a run is committed.
#[derive(Default)]
pub(crate) struct After {
    pub(crate) calls: Vec<Launch>,
    pub(crate) started: Vec<String>,
}

pub struct Engine {
    pub(crate) spec: Arc<Spec>,
    handlers: HashMap<String, Handler>,
    mailer: Option<Arc<dyn Mailer>>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) recorder: Recorder,
    pub(crate) meter: Meter,
    /// When to look for data to remove next.
    pub(crate) tidied: AtomicI64,
    /// Offset of the app's clock; for tests.
    pub(crate) ahead: AtomicI64,
    /// Whether retries have no delay; for tests.
    pub(crate) hurried: AtomicBool,
    /// Whether this process runs calls and continues runs. If not, it leaves them due for a process
    /// that does.
    pub(crate) works: AtomicBool,
    pub(crate) lives: Arc<Lives>,
    busy: AtomicUsize,
    idle: Notify,
}

/// Counts active work, so that a test can wait for it.
pub(crate) struct Busy(Arc<Engine>);

impl Busy {
    pub(crate) fn new(engine: &Arc<Engine>) -> Self {
        engine.busy.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(engine))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        if self.0.busy.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

impl Engine {
    pub fn new(app: App, store: Arc<dyn Store>) -> Result<Arc<Self>, Vec<String>> {
        let mailer = app.mailer.clone();
        let (spec, handlers) = app.ready()?;
        Ok(Arc::new(Self {
            spec: Arc::new(spec),
            handlers,
            mailer,
            recorder: Recorder::new(Arc::clone(&store)),
            tidied: AtomicI64::new(0),
            meter: Meter::new(),
            store,
            ahead: AtomicI64::new(0),
            hurried: AtomicBool::new(false),
            works: AtomicBool::new(true),
            lives: Arc::default(),
            busy: AtomicUsize::new(0),
            idle: Notify::new(),
        }))
    }

    pub fn now(&self) -> i64 {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX) + self.ahead.load(Ordering::SeqCst)
    }

    pub(crate) fn works(&self) -> bool {
        self.works.load(Ordering::SeqCst)
    }

    pub(crate) fn tx(&self) -> Tx {
        Tx::new(Arc::clone(&self.store), self.now())
    }

    /// Waits until no background work is left.
    pub(crate) async fn quiet(&self) {
        loop {
            let idle = self.idle.notified();
            if self.busy.load(Ordering::SeqCst) == 0 {
                return;
            }
            idle.await;
        }
    }

    /// Starts a run and executes it until it ends or needs something from outside.
    pub(crate) async fn start(self: &Arc<Self>, start: Start) -> Fallible<(String, Run)> {
        let flow = self.spec.flows.get(&start.flow).ok_or_else(|| Fault::new(404, "no such flow"))?;
        let caller = Caller { member: start.caller.member.clone().filter(|_| flow.of_org), ..start.caller.clone() };
        if flow.of_org && caller.member.is_none() {
            return Err(Fault::new(400, NO_ORG));
        }
        let run_id = new_id(self.now());
        // An idempotency key is scoped to the caller (account or API key) and the organization.
        let whose = caller.org().map_or_else(|| caller.who(), |org| format!("{}:{org}", caller.who()));
        for race in 0..RACES {
            let mut tx = self.tx();
            let key = start.key.as_ref().map(|key| Key::new(KEYS, &format!("{whose}:{key}")));
            if let Some(key) = &key
                && let Some(kept) = tx.get(key).await?.body
            {
                return self.started_already(&mut tx, &kept, &start).await;
            }
            caller.still_may(&mut tx, &self.spec).await?;
            let about = start.params.get("id").cloned().unwrap_or_else(|| run_id.clone());
            if let Some(About { record, any }) = &flow.about {
                let doc = tx.get(&Key::new(record, &about)).await?;
                let may = |spec| if *any { caller.may_read(spec, &doc.owner) } else { caller.has(spec, &doc.owner) };
                if doc.body.is_none() || !self.spec.records.get(record).is_some_and(may) {
                    return Err(Fault::new(404, format!("there is no such {record}")));
                }
            }
            let run = new_run(&start.flow, &flow.steps, &caller, tx.now);
            let run = Run { about, params: start.params.clone(), input: start.input.clone(), ..run };
            if let Some(key) = key {
                let kept = json!({"run": run_id, "flow": start.flow, "input": start.input, "params": start.params});
                tx.put(key, &caller.account, Some(kept), None).await?;
            }
            if let Some(run) = self.settled(&run_id, run, tx).await? {
                return Ok((run_id, run));
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    async fn started_already(&self, tx: &mut Tx, kept: &Value, start: &Start) -> Fallible<(String, Run)> {
        let same =
            kept["flow"] == json!(start.flow) && kept["input"] == start.input && kept["params"] == json!(start.params);
        if !same {
            return Err(Fault::new(409, "this idempotency key was already used for another request"));
        }
        let run_id = kept["run"].as_str().unwrap_or_default();
        let run = load(tx, run_id).await?;
        let run = run.ok_or_else(|| Fault::new(410, "this was already done, and its run has been removed"))?;
        Ok((run_id.to_owned(), run))
    }

    /// Commits the writes of `work` with the runs that its events start. Repeats it after a lost
    /// race. `work` gets the transaction and returns it with its result.
    pub(crate) async fn committed<T, Fut>(self: &Arc<Self>, work: impl Fn(Tx) -> Fut) -> Fallible<T>
    where
        Fut: Future<Output = Fallible<(Tx, T)>>,
    {
        for race in 0..RACES {
            let (mut tx, made) = work(self.tx()).await?;
            let started = self.start_told(&mut tx, 0).await?;
            if tx.commit().await? {
                self.take_up(started);
                return Ok(made);
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    /// Settles `run` in `tx`, commits it and starts the follow-up work. Returns none if it lost a
    /// race; the caller then repeats it on the current data.
    pub(crate) async fn settled(self: &Arc<Self>, run_id: &str, run: Run, tx: Tx) -> Fallible<Option<Run>> {
        let tx = Arc::new(Mutex::new(tx));
        let (run, mut after) = self.settle(run_id, run, &tx).await?;
        // The handlers have finished. A `Cx` kept by one writes to an unused transaction.
        let mut guard = tx.lock().await;
        let empty = self.tx();
        let mut tx = std::mem::replace(&mut *guard, empty);
        drop(guard);
        let kept = serde_json::to_value(&run).map_err(|error| Fault::new(500, error.to_string()))?;
        tx.put(Key::new(RUNS, run_id), &run.by, Some(kept), run.due_at()).await?;
        after.started = self.start_told(&mut tx, run.depth).await?;
        if !tx.commit().await? {
            return Ok(None);
        }
        self.meter.ended(&run);
        if run.state.ended() {
            let (flow, org, error) = (&run.flow, run.org(), run.error.as_deref());
            tracing::debug!(run = run_id, flow, org, error, state = ?run.state, "a run ended");
        }
        // Before the follow-up work emits anything.
        self.lives.close(run_id);
        self.follow(after);
        Ok(Some(run))
    }

    /// Creates a run for every flow that is `on` an event of `tx`, in the same commit, so that each
    /// event starts each flow exactly once.
    pub(crate) async fn start_told(&self, tx: &mut Tx, depth: u32) -> Result<Vec<String>, StoreError> {
        let mut started = Vec::new();
        for told in tx.events().to_vec() {
            let event = &told.event;
            for (name, flow) in &self.spec.flows {
                if flow.on != Trigger::Event(event.name.clone()) {
                    continue;
                }
                let org = if flow.of_org { self.org_of(tx, &told).await? } else { None };
                if flow.of_org && org.is_none() {
                    tracing::warn!(
                        flow = name,
                        event = event.name,
                        id = event.id,
                        "not started: the event has no organization"
                    );
                    continue;
                }
                if depth >= DEEPEST {
                    tracing::warn!(flow = name, event = event.name, "not started: chain of {DEEPEST} events");
                    continue;
                }
                let member = org.map(|org| Member { org, grade: String::new() });
                let caller = Caller {
                    account: told.author.by.clone(),
                    role: String::new(),
                    member,
                    key: told.author.key.clone(),
                    epoch: None,
                    via: None,
                };
                let run = Run {
                    about: event.id.clone(),
                    input: event.data.clone(),
                    depth: depth + 1,
                    ..new_run(name, &flow.steps, &caller, tx.now)
                };
                let run_id = new_id(tx.now);
                let kept = serde_json::to_value(&run).unwrap_or_default();
                let due = Some(tx.now + if self.works() { TAKEN_MS } else { 0 });
                tx.put(Key::new(RUNS, &run_id), &run.by, Some(kept), due).await?;
                started.push(run_id);
            }
        }
        Ok(started)
    }

    /// The organization of an event: that of its record, else that of the run that recorded it.
    async fn org_of(&self, tx: &mut Tx, told: &Told) -> Result<Option<String>, StoreError> {
        let Told { event, author: Author { org, .. } } = told;
        let kind = event.name.split('.').next().unwrap_or_default();
        let key = match kind {
            ORG => Key::new(ORGS, &event.id),
            _ if self.spec.of_org(kind) => Key::new(kind, &event.id),
            _ => return Ok(org.clone()),
        };
        let doc = tx.get(&key).await?;
        Ok(if doc.version == 0 { org.clone() } else { Some(if kind == ORG { key.id } else { doc.owner }) })
    }

    /// Executes the run until it ends or has to wait.
    pub(crate) async fn advance(self: &Arc<Self>, run_id: &str) -> Fallible<Option<Run>> {
        self.change(run_id, |_, _| Ok(true)).await
    }

    /// Postpones a run that fails to continue, so that such runs do not block others.
    pub(crate) async fn put_off(&self, run_id: &str) -> Fallible<()> {
        let mut tx = self.tx();
        let key = Key::new(RUNS, run_id);
        let doc = tx.get(&key).await?;
        let later = tx.now + PUT_OFF_MS;
        tx.put(key, &doc.owner, doc.body, Some(later)).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Loads the run, applies `change` and settles it. `change` returns whether there is anything
    /// to settle. It is called again after a lost race.
    async fn change(
        self: &Arc<Self>,
        run_id: &str,
        change: impl Fn(&mut Run, i64) -> Fallible<bool>,
    ) -> Fallible<Option<Run>> {
        for race in 0..RACES {
            let mut tx = self.tx();
            let Some(mut run) = load(&mut tx, run_id).await? else {
                return Ok(None);
            };
            if run.state.ended() || !change(&mut run, tx.now)? {
                return Ok(Some(run));
            }
            if let Some(run) = self.settled(run_id, run, tx).await? {
                return Ok(Some(run));
            }
            lost(race).await;
        }
        Err(Fault::raced())
    }

    /// Runs all steps that are ready, in the order of the plan. If one fails, the writes of this
    /// settling are discarded and the steps committed before it are undone.
    async fn settle(self: &Arc<Self>, run_id: &str, run: Run, tx: &Arc<Mutex<Tx>>) -> Fallible<(Run, After)> {
        let before = run.clone();
        let mark = tx.lock().await.mark();
        let mut run = run;
        let mut after = After::default();
        if run.state != State::Undoing {
            for step in before.plan.clone() {
                let failed = self.settle_step(run_id, &mut run, &step, tx, &mut after).await?;
                if let Some(error) = failed {
                    let mut tx = tx.lock().await;
                    tx.back_to(mark);
                    close(&mut tx, run_id, &before, &step).await?;
                    after = After::default();
                    run = fail(run_id, before, &step, error, &mut tx);
                    break;
                }
            }
        }
        if run.state == State::Undoing {
            self.undo(run_id, &mut run, tx, &mut after).await?;
        } else {
            run.state = state_of(&run);
        }
        Ok((run, after))
    }

    /// Runs `step` if it is ready. Returns the error if it failed.
    async fn settle_step(
        self: &Arc<Self>,
        run_id: &str,
        run: &mut Run,
        step: &Step,
        tx: &Arc<Mutex<Tx>>,
        after: &mut After,
    ) -> Fallible<Option<Error>> {
        let now = tx.lock().await.now;
        let at = run.steps.get(&step.name).cloned().unwrap_or_default();
        let overdue = at.due_at.is_some_and(|due| due <= now);
        match at.state {
            StepState::Todo => {}
            StepState::Waiting if overdue => {
                close(&mut *tx.lock().await, run_id, run, step).await?;
                let led = Led { step: step.name.clone(), outcome: Some(TIMEOUT.to_owned()) };
                if !run.plan.iter().any(|other| other.after.contains(&led)) {
                    return Ok(Some(refuse(format!("`{}` timed out", step.name))));
                }
                end(run, step, Reply::to(TIMEOUT));
                return Ok(None);
            }
            StepState::Running if overdue => {
                return Ok(self.overdue(run_id, run, step, now, after).err());
            }
            StepState::Failed => return Ok(Some(refuse(HIDDEN))),
            _ => return Ok(None),
        }
        match ready(run, step) {
            None => Ok(None),
            Some(false) => {
                set(run, step, StepRun { state: StepState::Skipped, ..StepRun::default() });
                Ok(None)
            }
            Some(true) => self.begin(run_id, run, step, tx, after).await,
        }
    }

    /// Runs a `do` step, or starts any other kind. Returns the error if it failed.
    async fn begin(
        self: &Arc<Self>,
        run_id: &str,
        run: &mut Run,
        step: &Step,
        tx: &Arc<Mutex<Tx>>,
        after: &mut After,
    ) -> Fallible<Option<Error>> {
        let now = tx.lock().await.now;
        let until = step.timeout_ms.map(|timeout| now + timeout);
        match &step.kind {
            Kind::Do => {
                let answer = self.handle(run_id, run, step, false, 1, tx, true).await;
                sound(tx).await?;
                return Ok(answer.and_then(|reply| finish(run, step, reply)).err());
            }
            Kind::Call => self.launch(run_id, run, step, 1, 0, now, after),
            Kind::Ask(role) => {
                let asked = asked(run, role).to_owned();
                let mut task = json!({
                    "run": run_id, "step": step.name, "flow": run.flow, "about": run.about, "by": run.by, "then": step.then,
                });
                if let Some(org) = run.org() {
                    task["org"] = json!(org);
                }
                tx.lock().await.put(task_key(run_id, step), &asked, Some(task), None).await?;
                set(run, step, StepRun { state: StepState::Waiting, due_at: until, ..StepRun::default() });
            }
            Kind::Wait { .. } => {
                let Some(place) = awaited(run, step) else {
                    return Ok(Some(refuse(format!("the reference for `{}` is not a text", step.name))));
                };
                match claim(&mut *tx.lock().await, &place, run_id, run, step).await? {
                    Claim::Taken => {
                        // A signal for this reference would be delivered to the wrong run.
                        return Ok(Some(refuse(format!(
                            "another run already waits for the reference of `{}`",
                            step.name
                        ))));
                    }
                    Claim::Told(told) => return Ok(finish(run, step, told_reply(&told)).err()),
                    Claim::Mine => {}
                }
                set(run, step, StepRun { state: StepState::Waiting, due_at: until, ..StepRun::default() });
            }
        }
        Ok(None)
    }

    /// Undoes the steps in reverse order. Calls are undone after running ones have finished.
    async fn undo(
        self: &Arc<Self>,
        run_id: &str,
        run: &mut Run,
        tx: &Arc<Mutex<Tx>>,
        after: &mut After,
    ) -> Fallible<()> {
        let now = tx.lock().await.now;
        for step in run.plan.clone().iter().rev() {
            let at = run.steps.get(&step.name).cloned().unwrap_or_default();
            let overdue = at.due_at.is_some_and(|due| due <= now);
            match at.state {
                StepState::Waiting => {
                    close(&mut *tx.lock().await, run_id, run, step).await?;
                    set(run, step, StepRun { state: StepState::Skipped, ..StepRun::default() });
                }
                // The signal may still arrive.
                StepState::Todo => {
                    if let Some(place) = awaited(run, step) {
                        let mut tx = tx.lock().await;
                        if let Claim::Told(told) = claim(&mut tx, &place, run_id, run, step).await? {
                            late(run_id, &Whose::from(&*run), &step.name, &place, &told, &mut tx);
                        }
                        set(run, step, StepRun { state: StepState::Skipped, ..StepRun::default() });
                    }
                }
                // The call may have succeeded. Earlier steps are not undone until that is known.
                StepState::Running | StepState::Undoing if overdue => {
                    if self.overdue(run_id, run, step, now, after).is_ok() {
                        return Ok(());
                    }
                    stuck(run_id, run, step, &mut *tx.lock().await);
                }
                StepState::Running | StepState::Undoing => return Ok(()),
                StepState::Done if step.undo && step.kind == Kind::Call => {
                    set(run, step, StepRun { state: StepState::Undoing, ..at });
                    self.launch(run_id, run, step, 1, 0, now, after);
                    return Ok(());
                }
                StepState::Done if step.undo => {
                    let mark = tx.lock().await.mark();
                    let answer = self.handle(run_id, run, step, true, 1, tx, true).await;
                    sound(tx).await?;
                    match answer {
                        Ok(_) => set(run, step, StepRun { state: StepState::Undone, ..at }),
                        Err(error) => {
                            let (flow, step_name, org) = (&run.flow, &step.name, run.org());
                            tracing::error!(
                                run = run_id,
                                flow,
                                step = step_name,
                                org,
                                error = error.message,
                                "not undone"
                            );
                            let mut tx = tx.lock().await;
                            tx.back_to(mark);
                            stuck(run_id, run, step, &mut tx);
                        }
                    }
                }
                _ => {}
            }
        }
        run.state = State::Failed;
        Ok(())
    }

    /// Schedules the call of `step` for after the commit, with a delay of `wait_ms`.
    #[expect(clippy::too_many_arguments, reason = "a call needs all of these")]
    fn launch(
        &self,
        run_id: &str,
        run: &mut Run,
        step: &Step,
        attempt: u32,
        wait_ms: i64,
        now: i64,
        after: &mut After,
    ) {
        let was = run.steps.get(&step.name).cloned().unwrap_or_default();
        let undo = was.state == StepState::Undoing;
        let left = !self.works();
        set(
            run,
            step,
            StepRun {
                state: if undo { StepState::Undoing } else { StepState::Running },
                attempt,
                due_at: Some(now + wait_ms + if left { 0 } else { HELD_MS }),
                left,
                ..was
            },
        );
        if left {
            return;
        }
        after.calls.push(Launch {
            run_id: run_id.to_owned(),
            step: step.name.clone(),
            attempt,
            undo,
            wait: Duration::from_millis(u64::try_from(wait_ms).unwrap_or(0)),
        });
    }

    /// Continues a call whose lease expired: it was left for another process, or interrupted.
    fn overdue(&self, run_id: &str, run: &mut Run, step: &Step, now: i64, after: &mut After) -> Result<(), Error> {
        match run.steps.get(&step.name) {
            Some(StepRun { left: true, attempt, .. }) => {
                self.launch(run_id, run, step, *attempt, 0, now, after);
                Ok(())
            }
            _ => self.again(run_id, run, step, "no answer came", now, after),
        }
    }

    /// Retries the call of `step`, or returns an error if no retries are left.
    pub(crate) fn again(
        &self,
        run_id: &str,
        run: &mut Run,
        step: &Step,
        why: &str,
        now: i64,
        after: &mut After,
    ) -> Result<(), Error> {
        let made = run.steps.get(&step.name).map_or(1, |at| at.attempt.max(1));
        if made > step.retry {
            let (flow, org) = (&run.flow, run.org());
            tracing::error!(run = run_id, flow, step = step.name, org, attempt = made, error = why, "tried enough");
            return Err(Error { message: why.to_owned(), refused: false });
        }
        let wait = FIRST_BACKOFF_MS.saturating_mul(1 << (made - 1).min(20)).min(LONGEST_BACKOFF_MS);
        self.launch(run_id, run, step, made + 1, wait, now, after);
        Ok(())
    }

    /// Runs the handler of `step`. A panic counts as a failure.
    #[expect(clippy::too_many_arguments, reason = "a handler needs all of these")]
    pub(crate) async fn handle(
        self: &Arc<Self>,
        run_id: &str,
        run: &Run,
        step: &Step,
        undo: bool,
        attempt: u32,
        tx: &Arc<Mutex<Tx>>,
        writes: bool,
    ) -> Result<Reply, Error> {
        let name = format!("{}.{}{}", run.flow, step.name, if undo { ".undo" } else { "" });
        let Some(handler) = self.handlers.get(&name) else {
            return Err(Error { message: format!("no handler for `{name}`"), refused: false });
        };
        let cx = Cx {
            run_id: run_id.to_owned(),
            run: Arc::new(run.clone()),
            step: step.name.clone(),
            undo,
            attempt,
            tx: Arc::clone(tx),
            store: Arc::clone(&self.store),
            spec: Arc::clone(&self.spec),
            writes,
            mailer: self.mailer.clone(),
            lives: Arc::clone(&self.lives),
            recorder: self.recorder.clone(),
            recorded: Arc::default(),
        };
        let work = AssertUnwindSafe(async { handler(cx).await }).catch_unwind();
        let (flow, org) = (&run.flow, run.org());
        let span = tracing::error_span!("step", run = run_id, flow, step = step.name, org, attempt, undo);
        let answer = work
            .instrument(span)
            .await
            .unwrap_or_else(|_| Err(Error { message: format!("`{name}` panicked"), refused: false }))?;
        fits(&answer.out)?;
        Ok(answer)
    }
}

/// Returns an error if the store failed: the run must not fail because of that, but be
/// picked up again.
async fn sound(tx: &Arc<Mutex<Tx>>) -> Fallible<()> {
    if tx.lock().await.broken {
        return Err(Fault::new(503, "try again in a moment"));
    }
    Ok(())
}

/// Waits after a lost race, longer after each one.
pub(crate) async fn lost(race: u32) {
    RACES_LOST.inc();
    let most = 1_u64 << race.min(6);
    let mut byte = [0_u8; 1];
    let _ = getrandom::fill(&mut byte);
    tokio::time::sleep(Duration::from_micros(200 * (u64::from(byte[0]) % most + 1))).await;
}

/// A sortable id: the time, followed by random bits.
pub(crate) fn new_id(now: i64) -> String {
    let mut chance = [0_u8; 8];
    // Without random numbers no secure tokens can be created, so the process stops.
    getrandom::fill(&mut chance).expect("the system provides random numbers");
    format!("{now:011x}{:016x}", u64::from_be_bytes(chance))
}

/// Whether `text` has the form of `new_id`.
pub(crate) fn is_id(text: &str) -> bool {
    text.len() == 27 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) async fn load(tx: &mut Tx, run_id: &str) -> Fallible<Option<Run>> {
    let Some(body) = tx.get(&Key::new(RUNS, run_id)).await?.body else {
        return Ok(None);
    };
    serde_json::from_value(body).map(Some).map_err(|error| Fault::new(500, format!("run {run_id} is invalid: {error}")))
}

/// Whether `launch` is still the call the run waits for.
pub(crate) fn current(run: &Run, launch: &Launch) -> bool {
    let expected = if launch.undo { StepState::Undoing } else { StepState::Running };
    run.step(&launch.step).is_some_and(|at| at.state == expected && at.attempt == launch.attempt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Batch, Doc, Memory};

    #[tokio::test]
    async fn failing_runs_do_not_block_others() {
        let app = App::new("name: a\nroles: [customer]\nrecords: {}\nflows: {}");
        let engine = Engine::new(app, Arc::new(Memory::default())).unwrap();
        let odd = Doc { version: 1, body: Some(json!("not a run")), due_at: Some(1), ..Doc::default() };
        let put = vec![(Key::new(RUNS, "odd"), odd)];
        assert!(engine.store.commit(Batch { put, ..Batch::default() }).await.unwrap());
        engine.sweep().await.unwrap();
        engine.quiet().await;
        assert!(engine.store.due(engine.now(), 10).await.unwrap().is_empty());
        assert_eq!(engine.store.due(engine.now() + PUT_OFF_MS, 10).await.unwrap(), ["odd"]);
    }
}
