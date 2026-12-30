//! Runs flows. All that can be done of a run without the outside world is done
//! at once and committed whole: the steps, what they wrote, the events that tell
//! of it and the runs those events start. A `call` step begins once that is
//! committed, and its answer is committed with the steps it leads to.
//!
//! Work that lost a race (something it read has changed) is done over from what
//! is there now. Work a crash cut short is taken up by whoever looks at due runs
//! next, so any number of processes may run over one database.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};

use crate::access::{Caller, Member, ORGS};
use crate::app::{App, Handler};
use crate::cx::{Cx, Error, Reply, refuse};
use crate::live::Lives;
use crate::mail::Mailer;
use crate::run::{RUNS, Run, State, StepRun, StepState};
use crate::spec::{About, After as Led, Kind, ORG, Spec, Step, TIMEOUT, Trigger};
use crate::steps::{
    Claim, asked, awaited, claim, close, end, fail, finish, late, new_run, ready, set, state_of, stuck, task_key,
    told_reply,
};
use crate::store::{Key, Store, StoreError, fits};
use crate::tx::{Author, Told, Tx};
use crate::usage::Recorder;

/// Where signals and those who wait for them meet.
pub(crate) const SIGNALS: &str = "_signal";
/// Where the steps that wait for a person are listed, each owned by whom `steps::asked` names.
pub(crate) const TASKS: &str = "_task";
/// Where the idempotency keys of started runs are kept.
const KEYS: &str = "_key";
/// How long whoever takes up a run has before others may take it to be dropped.
const TAKEN_MS: i64 = 10_000;
/// How long after a sign of life a call is taken to be cut short.
pub(crate) const HELD_MS: i64 = 15_000;
/// How long a run that cannot go on is left alone.
const PUT_OFF_MS: i64 = 60_000;
/// The first wait before a call is tried again; twice that the next time.
const FIRST_BACKOFF_MS: i64 = 500;
const LONGEST_BACKOFF_MS: i64 = 60_000;
/// How often work that lost a race is done over.
pub(crate) const RACES: u32 = 200;
/// How many records of what was used are added up together, and how often in one sweep.
const ADDED_TOGETHER: i64 = 5_000;
const MOST_ADDED: usize = 20;
/// How many events may lead to one another before the chain is cut.
const DEEPEST: u32 = 16;
/// What a caller is told of an error that is not meant for them.
pub(crate) const HIDDEN: &str = "something went wrong";

/// What a request is told that is for an organization and does not say which.
pub(crate) const NO_ORG: &str = "say for which organization: send its id as `x-org`, or call /api/orgs/{org}/...";

/// Why a request was turned down, before or instead of running anything.
#[derive(Debug)]
pub struct Fault {
    pub status: u16,
    pub message: String,
}

impl Fault {
    pub(crate) fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }

    /// Others were at the same documents each time.
    pub(crate) fn raced() -> Self {
        Self::new(503, "too many are at it at once; try again in a moment")
    }
}

impl From<StoreError> for Fault {
    fn from(error: StoreError) -> Self {
        if let StoreError::Unfit(why) = error {
            return Self::new(400, why);
        }
        eprintln!("{error}");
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
    /// The caller's idempotency key: the same one starts one run.
    pub key: Option<String>,
}

/// A call to be made once the run that asks for it is committed.
pub(crate) struct Launch {
    pub(crate) run_id: String,
    pub(crate) step: String,
    pub(crate) attempt: u32,
    pub(crate) undo: bool,
    pub(crate) wait: Duration,
}

/// What a settled run leaves to be done after it is committed.
#[derive(Default)]
pub(crate) struct After {
    calls: Vec<Launch>,
    started: Vec<String>,
}

pub struct Engine {
    pub(crate) spec: Arc<Spec>,
    handlers: HashMap<String, Handler>,
    mailer: Option<Arc<dyn Mailer>>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) recorder: Recorder,
    /// How far ahead of the machine's clock the app's is; for tests.
    pub(crate) ahead: AtomicI64,
    /// Whether calls are tried again at once; for tests.
    pub(crate) hurried: AtomicBool,
    /// Whether this process makes calls and goes on with runs. If not, it leaves
    /// them due at once for one over the same store that does.
    pub(crate) works: AtomicBool,
    pub(crate) lives: Arc<Lives>,
    busy: AtomicUsize,
    idle: Notify,
}

/// Counts work in hand, so that a test can wait for it.
struct Busy(Arc<Engine>);

impl Busy {
    fn new(engine: &Arc<Engine>) -> Self {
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

    fn works(&self) -> bool {
        self.works.load(Ordering::SeqCst)
    }

    pub(crate) fn tx(&self) -> Tx {
        Tx::new(Arc::clone(&self.store), self.now())
    }

    /// Waits until nothing is being done in the background.
    pub(crate) async fn quiet(&self) {
        loop {
            let idle = self.idle.notified();
            if self.busy.load(Ordering::SeqCst) == 0 {
                return;
            }
            idle.await;
        }
    }

    /// Starts a run and takes it as far as it goes without the outside world.
    pub(crate) async fn start(self: &Arc<Self>, start: Start) -> Fallible<(String, Run)> {
        let flow = self.spec.flows.get(&start.flow).ok_or_else(|| Fault::new(404, "no such flow"))?;
        let caller = Caller { member: start.caller.member.clone().filter(|_| flow.of_org), ..start.caller.clone() };
        if flow.of_org && caller.member.is_none() {
            return Err(Fault::new(400, NO_ORG));
        }
        let run_id = new_id(self.now());
        // The same key in another organization, or sent with another API key, is another request.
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
            return Err(Fault::new(409, "this idempotency key was used for another request"));
        }
        let run_id = kept["run"].as_str().unwrap_or_default();
        let run = load(tx, run_id).await?.ok_or_else(|| Fault::new(404, "there is no such run"))?;
        Ok((run_id.to_owned(), run))
    }

    /// Commits what `work` writes with the runs its events start, over again if it
    /// lost a race. It is given the transaction and hands it back with its answer.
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

    /// Settles `run` in `tx` and commits it, then sees to what follows. Nothing
    /// if it lost a race: the caller does it over from what is there now.
    pub(crate) async fn settled(self: &Arc<Self>, run_id: &str, run: Run, tx: Tx) -> Fallible<Option<Run>> {
        let tx = Arc::new(Mutex::new(tx));
        let (run, mut after) = self.settle(run_id, run, &tx).await?;
        // The handlers are done with it; one that kept its `Cx` writes nowhere.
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
        // Before what follows sends anything of its own.
        self.lives.close(run_id);
        self.follow(after);
        Ok(Some(run))
    }

    /// Puts a run in place for every flow that is `on` an event of `tx`, in the
    /// same commit, so that each event starts each of them exactly once.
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
                    eprintln!("flow {name}: not started, `{}` about {} is of no organization", event.name, event.id);
                    continue;
                }
                if depth >= DEEPEST {
                    eprintln!("flow {name}: not started, {DEEPEST} events have led to one another");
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

    /// The organization an event is of: that of the record it is about, else
    /// that of the run that told of it.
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

    pub(crate) fn follow(self: &Arc<Self>, after: After) {
        for launch in after.calls {
            self.in_background(move |engine| async move { engine.call(launch).await });
        }
        self.take_up(after.started);
    }

    /// Goes on with each of `runs` in the background, if this process works.
    pub(crate) fn take_up(self: &Arc<Self>, runs: Vec<String>) {
        if !self.works() {
            return;
        }
        for run_id in runs {
            self.in_background(move |engine| async move {
                let advanced = engine.advance(&run_id).await;
                if advanced.as_ref().is_err_and(|fault| fault.status != 503) {
                    engine.put_off(&run_id).await?;
                }
                advanced.map(|_| ())
            });
        }
    }

    fn in_background<F, Fut>(self: &Arc<Self>, work: F)
    where
        F: FnOnce(Arc<Self>) -> Fut + Send + 'static,
        Fut: Future<Output = Fallible<()>> + Send + 'static,
    {
        let busy = Busy::new(self);
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(fault) = work(engine).await {
                // The run is still due, so it is taken up again.
                eprintln!("a run was put off: {}", fault.message);
            }
            drop(busy);
        });
    }

    /// Takes the run as far as it goes now.
    pub(crate) async fn advance(self: &Arc<Self>, run_id: &str) -> Fallible<Option<Run>> {
        self.change(run_id, |_, _| Ok(true)).await
    }

    /// Has a run that will not go on, whatever the reason, looked at less often,
    /// so that many of them do not keep the others from their turn.
    async fn put_off(&self, run_id: &str) -> Fallible<()> {
        let mut tx = self.tx();
        let key = Key::new(RUNS, run_id);
        let doc = tx.get(&key).await?;
        let later = tx.now + PUT_OFF_MS;
        tx.put(key, &doc.owner, doc.body, Some(later)).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Loads the run, lets `change` work on it, and settles it. `change` says
    /// whether there is anything to settle; it is asked again if a race is lost.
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

    /// Does every step that can be done now, in the order of the plan. If one
    /// fails, nothing this settling wrote is kept, and what was committed
    /// before it is undone.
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

    /// Does `step` if it can be done now; tells why if it failed.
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
                    return Ok(Some(refuse(format!("`{}` was not answered in time", step.name))));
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

    /// Does a `do` step, or sets any other going; tells why if it failed.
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
                    return Ok(Some(refuse(format!("there is no text for `{}` to wait by", step.name))));
                };
                match claim(&mut *tx.lock().await, &place, run_id, step).await? {
                    Claim::Taken => {
                        // What comes about it would be taken for the wrong run's.
                        return Ok(Some(refuse(format!("another run has what `{}` waits by", step.name))));
                    }
                    Claim::Told(told) => return Ok(finish(run, step, told_reply(&told)).err()),
                    Claim::Mine => {}
                }
                set(run, step, StepRun { state: StepState::Waiting, due_at: until, ..StepRun::default() });
            }
        }
        Ok(None)
    }

    /// Undoes one step after another, the last first; a call once those under
    /// way have answered.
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
                // What it would have waited for may come all the same.
                StepState::Todo => {
                    if let Some(place) = awaited(run, step) {
                        let mut tx = tx.lock().await;
                        if let Claim::Told(told) = claim(&mut tx, &place, run_id, step).await? {
                            late(run_id, run, &step.name, &place, &told, &mut tx);
                        }
                        set(run, step, StepRun { state: StepState::Skipped, ..StepRun::default() });
                    }
                }
                // It may have been done: nothing before it is undone until that is known.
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
                            eprintln!("run {run_id}: `{}` was not undone: {}", step.name, error.message);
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

    /// Has the call of `step` made once the run is committed, after `wait_ms`.
    #[expect(clippy::too_many_arguments, reason = "a call is just this many things")]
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

    /// Goes on with a call whose time is up: it was left to be made, or cut short.
    fn overdue(&self, run_id: &str, run: &mut Run, step: &Step, now: i64, after: &mut After) -> Result<(), Error> {
        match run.steps.get(&step.name) {
            Some(StepRun { left: true, attempt, .. }) => {
                self.launch(run_id, run, step, *attempt, 0, now, after);
                Ok(())
            }
            _ => self.again(run_id, run, step, "no answer came", now, after),
        }
    }

    /// Has the call of `step` made again, or tells that it was tried enough.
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
            eprintln!("run {run_id}: `{}` was tried {made} times: {why}", step.name);
            return Err(Error { message: why.to_owned(), refused: false });
        }
        let wait = FIRST_BACKOFF_MS.saturating_mul(1 << (made - 1).min(20)).min(LONGEST_BACKOFF_MS);
        self.launch(run_id, run, step, made + 1, wait, now, after);
        Ok(())
    }

    /// Runs the handler of `step`; one that panics has failed.
    #[expect(clippy::too_many_arguments, reason = "a handler is called with just this many things")]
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
        let answer =
            work.await.unwrap_or_else(|_| Err(Error { message: format!("`{name}` panicked"), refused: false }))?;
        fits(&answer.out)?;
        Ok(answer)
    }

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
        self.add_up().await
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
}

/// Turns away what was worked out while the store failed: the run is not to
/// fail of it, but to be taken up again.
async fn sound(tx: &Arc<Mutex<Tx>>) -> Fallible<()> {
    if tx.lock().await.broken {
        return Err(Fault::new(503, "try again in a moment"));
    }
    Ok(())
}

/// Waits a little after losing a race, longer the more were lost.
pub(crate) async fn lost(race: u32) {
    let most = 1_u64 << race.min(6);
    let mut byte = [0_u8; 1];
    let _ = getrandom::fill(&mut byte);
    tokio::time::sleep(Duration::from_micros(200 * (u64::from(byte[0]) % most + 1))).await;
}

/// An id later ones sort after: the time, then chance.
pub(crate) fn new_id(now: i64) -> String {
    let mut chance = [0_u8; 8];
    // Without chance there are no tokens either: the process does not go on.
    getrandom::fill(&mut chance).expect("the system gives randomness");
    format!("{now:011x}{:016x}", u64::from_be_bytes(chance))
}

pub(crate) async fn load(tx: &mut Tx, run_id: &str) -> Fallible<Option<Run>> {
    let Some(body) = tx.get(&Key::new(RUNS, run_id)).await?.body else {
        return Ok(None);
    };
    serde_json::from_value(body)
        .map(Some)
        .map_err(|error| Fault::new(500, format!("run {run_id} does not read: {error}")))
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
    async fn a_run_that_cannot_go_on_does_not_stand_in_the_way() {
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
