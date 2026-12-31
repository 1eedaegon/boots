//! Functions on the state of a run: which steps are ready, how they end, and what they wait for.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::access::Caller;
use crate::cx::{Error, Reply};
use crate::engine::{Fallible, Fault, HIDDEN, SIGNALS, TASKS};
use crate::run::{Run, State, StepRun, StepState};
use crate::spec::{Kind, STARTER, Step, TIMEOUT};
use crate::store::{Key, StoreError};
use crate::tx::{Author, Tx};

/// Marks `step` as failed and records `run.stuck`, because its undo failed or its result is unknown.
/// A person must check it.
pub(crate) fn stuck(run_id: &str, run: &mut Run, step: &Step, tx: &mut Tx) {
    let (flow, org) = (&run.flow, run.org());
    tracing::error!(run = run_id, flow, step = step.name, org, "needs a person to look at it");
    let author = run.author(run_id);
    let data = json!({"flow": run.flow, "step": step.name});
    tx.tell("run.stuck".to_owned(), &Key::new("run", run_id), data, &author);
    if let Some(at) = run.steps.get_mut(&step.name) {
        at.state = StepState::Failed;
        at.due_at = None;
    }
}

pub(crate) fn new_run(flow: &str, steps: &[Step], caller: &Caller, now: i64) -> Run {
    Run {
        flow: flow.to_owned(),
        by: caller.account.clone(),
        role: caller.role.clone(),
        member: caller.member.clone(),
        key: caller.key.clone(),
        about: String::new(),
        params: IndexMap::new(),
        input: Value::Null,
        state: State::Running,
        error: None,
        steps: steps.iter().map(|step| (step.name.clone(), StepRun::default())).collect(),
        plan: steps.to_vec(),
        depth: 0,
        started_at: now,
    }
}

/// The document of the signal `signal` for `reference`.
pub(crate) struct Place {
    pub key: Key,
    pub reference: String,
}

impl Place {
    pub fn new(signal: &str, reference: &str) -> Self {
        Self { key: Key::new(SIGNALS, &format!("{signal}:{reference}")), reference: reference.to_owned() }
    }
}

pub(crate) fn task_key(run_id: &str, step: &Step) -> Key {
    Key::new(TASKS, &format!("{run_id}:{}", step.name))
}

/// The owner of the task of an `ask` step: the role or, for `starter`, the account that started the
/// run. In an organization, scoped to it.
pub(crate) fn asked(run: &Run, role: &str) -> String {
    let who = if role == STARTER { &run.by } else { role };
    run.org().map_or_else(|| who.to_owned(), |org| task_owner(org, who))
}

/// The owner of tasks for `who`, a grade or an account, in `org`.
pub(crate) fn task_owner(org: &str, who: &str) -> String {
    format!("{org}:{who}")
}

/// The place of the signal that `step` waits for, if its reference is known.
pub(crate) fn awaited(run: &Run, step: &Step) -> Option<Place> {
    let Kind::Wait { signal, step: of, field } = &step.kind else {
        return None;
    };
    let place = Place::new(signal, run.step(of)?.out[field.as_str()].as_str()?);
    (!place.reference.is_empty() && place.key.fits()).then_some(place)
}

/// The result of claiming a signal.
pub(crate) enum Claim {
    /// The run is now waiting for the signal.
    Mine,
    /// The signal arrived before, with this content.
    Told(Value),
    /// Another run already waits for it.
    Taken,
}

/// Reserves the signal at `place` for `step` of this run.
pub(crate) async fn claim(
    tx: &mut Tx,
    place: &Place,
    run_id: &str,
    run: &Run,
    step: &Step,
) -> Result<Claim, StoreError> {
    let met = tx.get(&place.key).await?.body.unwrap_or_default();
    let mine = json!({"run": run_id, "step": step.name});
    // For `late`, if the run is removed by then.
    let of = Whose::from(run);
    if met.get("waits").is_some_and(|waits| *waits != mine) {
        return Ok(Claim::Taken);
    }
    let told = met.get("told").cloned();
    let kept = match &told {
        Some(told) => json!({"told": told, "waits": mine, "of": of}),
        None => json!({"waits": mine, "of": of}),
    };
    tx.put(place.key.clone(), "", Some(kept), None).await?;
    Ok(told.map_or(Claim::Mine, Claim::Told))
}

/// The data about a run needed when its signal arrives late.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Whose {
    flow: String,
    by: String,
    key: Option<String>,
    org: Option<String>,
    pub depth: u32,
}

impl From<&Run> for Whose {
    fn from(run: &Run) -> Self {
        let org = run.org().map(str::to_owned);
        Self { flow: run.flow.clone(), by: run.by.clone(), key: run.key.clone(), org, depth: run.depth }
    }
}

/// Records `run.late`: the signal for `step` arrived after the run continued without it.
pub(crate) fn late(run_id: &str, of: &Whose, step: &str, place: &Place, told: &Value, tx: &mut Tx) {
    let author = Author { by: of.by.clone(), key: of.key.clone(), run: Some(run_id.to_owned()), org: of.org.clone() };
    let data = json!({"flow": of.flow, "step": step, "ref": place.reference, "told": told});
    tx.tell("run.late".to_owned(), &Key::new("run", run_id), data, &author);
}

/// Removes the open task of an `ask` step. Signals stay registered, because a late one must be
/// reported.
pub(crate) async fn close(tx: &mut Tx, run_id: &str, run: &Run, step: &Step) -> Result<(), StoreError> {
    match &step.kind {
        Kind::Ask(role) if waits_at(run, &step.name) => {
            tx.put(task_key(run_id, step), &asked(run, role), None, None).await
        }
        _ => Ok(()),
    }
}

/// Whether `caller` can see `run`: they started it, it waits for their answer, they answered it, or
/// they are an admin. For a run of an organization they must also be a member; `caller` must be
/// resolved within it. An API key only sees runs it started.
pub(crate) fn visible(run: &Run, caller: &Caller) -> bool {
    if caller.is_admin() {
        return true;
    }
    if caller.org() != run.org() {
        return false;
    }
    if caller.key.is_some() {
        return caller.key == run.key;
    }
    let name = caller.member.as_ref().map_or(&caller.role, |member| &member.grade);
    let asked = |step: &Step| {
        let at = run.step(&step.name);
        matches!(&step.kind, Kind::Ask(role) if role == name)
            && at.is_some_and(|at| at.state == StepState::Waiting || at.out["by"] == json!(caller.account))
    };
    caller.may_see(&run.by) || run.plan.iter().any(asked)
}

pub(crate) fn told_reply(told: &Value) -> Reply {
    Reply { outcome: told["outcome"].as_str().map(str::to_owned), out: told["data"].clone() }
}

pub(crate) fn waits_at(run: &Run, step: &str) -> bool {
    run.step(step).is_some_and(|at| at.state == StepState::Waiting)
}

/// Applies an answer to the waiting `step` of `run`.
pub(crate) fn answered_wait(mut run: Run, step: &str, reply: Reply) -> Fallible<Run> {
    let found = run.plan.iter().find(|one| one.name == step).cloned();
    let found = found.ok_or_else(|| Fault::new(404, "there is no such step"))?;
    finish(&mut run, &found, reply).map_err(|error| Fault::new(400, error.message))?;
    Ok(run)
}

pub(crate) fn set(run: &mut Run, step: &Step, to: StepRun) {
    run.steps.insert(step.name.clone(), to);
}

/// Finishes `step` with `reply`, if the outcome is allowed.
pub(crate) fn finish(run: &mut Run, step: &Step, reply: Reply) -> Result<(), Error> {
    if !step.takes(reply.outcome.as_deref()) {
        let given = reply.outcome.map_or("no outcome".to_owned(), |outcome| format!("`{outcome}`"));
        return Err(Error {
            message: format!("`{}` returned the outcome {given}, expected one of: {}", step.name, step.then.join(", ")),
            refused: false,
        });
    }
    end(run, step, reply);
    Ok(())
}

pub(crate) fn end(run: &mut Run, step: &Step, reply: Reply) {
    let attempt = run.steps.get(&step.name).map_or(0, |at| at.attempt);
    let done =
        StepRun { state: StepState::Done, outcome: reply.outcome, out: reply.out, attempt, ..StepRun::default() };
    set(run, step, done);
}

/// Marks `step` as failed and starts undoing the earlier steps.
pub(crate) fn fail(run_id: &str, mut run: Run, step: &Step, error: Error, tx: &mut Tx) -> Run {
    if !error.refused {
        let (flow, org) = (&run.flow, run.org());
        tracing::error!(run = run_id, flow, step = step.name, org, error = error.message, "a step failed");
    }
    if let Some(at) = run.steps.get_mut(&step.name) {
        *at = StepRun { state: StepState::Failed, attempt: at.attempt, ..StepRun::default() };
    }
    if step.kind == Kind::Call && step.undo && !error.refused {
        // The call may have succeeded.
        stuck(run_id, &mut run, step, tx);
    }
    if run.error.is_none() {
        run.error = Some(if error.refused { error.message.replace('\0', "") } else { HIDDEN.to_owned() });
    }
    run.state = State::Undoing;
    run
}

/// Whether `step` is ready (true) or will never run (false), or none if that is not known yet.
pub(crate) fn ready(run: &Run, step: &Step) -> Option<bool> {
    let mut led = Vec::with_capacity(step.after.len());
    for after in &step.after {
        let at = run.step(&after.step)?;
        led.push(match at.state {
            StepState::Done if after.outcome.is_none() => at.outcome.as_deref() != Some(TIMEOUT),
            StepState::Done => after.outcome == at.outcome,
            StepState::Skipped => false,
            _ => return None,
        });
    }
    Some(if step.any { led.contains(&true) } else { !led.contains(&false) })
}

pub(crate) fn state_of(run: &Run) -> State {
    let any = |state| run.steps.values().any(|step| step.state == state);
    if any(StepState::Running) {
        State::Running
    } else if any(StepState::Waiting) {
        State::Waiting
    } else {
        State::Done
    }
}
