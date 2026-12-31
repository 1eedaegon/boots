//! Starting flows over HTTP, and reading, watching and answering runs.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as Sent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{self, Stream};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::Sender;
use tokio::time::Instant;

use super::http::{Answered, Api, Page, Shared, body, missing};
use super::routes::{Given, Routes, place};
use crate::access::{Caller, Member};
use crate::cx::Reply;
use crate::engine::{Fallible, Fault, Start, TASKS, load};
use crate::fields::fitted;
use crate::run::{Run, State as RunState};
use crate::spec::{ADMIN, Flow, Trigger};
use crate::steps::{task_owner, visible};
use crate::store::Doc;
use crate::tx::whole;

/// The maximum number of watched runs per account and process, and the maximum duration. After that
/// the client reconnects.
const MOST_WATCHED: usize = 20;
const LONGEST_WATCH: Duration = Duration::from_secs(300);
const LONGEST_KEY: usize = 200;
/// How often a watched run is read from the store, since another process may work on it, and access
/// is checked again.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// The routes of runs. A run records its organization, if any, so `x-org` is not required. An
/// organization in the path must match.
pub(super) fn routes(routes: Routes, orgs: bool) -> Routes {
    routes
        .add_for(orgs, "GET", "/tasks", tasks)
        .add_for(orgs, "GET", "/runs/{p1}", run)
        .add_for(orgs, "GET", "/runs/{p1}/watch", watch)
        .add_for(orgs, "POST", "/runs/{p1}/{p2}", answer)
}

pub(super) fn flow_route(routes: Routes, name: &str, flow: &Flow) -> Routes {
    let Trigger::Http { method, path } = &flow.on else {
        return routes;
    };
    // The router requires the same parameter names for the same path, but flows use different ones.
    let mut names = Vec::new();
    let placed = path.split('/').enumerate().map(|(nth, part)| {
        match part.strip_prefix('{').and_then(|part| part.strip_suffix('}')) {
            Some(param) => {
                let place = format!("p{}", nth - 1);
                names.push((place.clone(), param.to_owned()));
                format!("{{{place}}}")
            }
            None => part.to_owned(),
        }
    });
    let path = placed.collect::<Vec<_>>().join("/");
    let (flow_name, names, of_org) = (name.to_owned(), Arc::new(names), flow.of_org);
    let handler = move |State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes| async move {
        let caller = api.caller_for(of_org, &headers, &given).await?;
        let params = names.iter().map(|(at, name)| (name.clone(), place(&given, at).to_owned()));
        start(&api, caller, &headers, flow_name, params.collect(), &bytes).await
    };
    routes.add_for(of_org, method, &path, handler)
}

async fn start(
    api: &Api,
    caller: Caller,
    headers: &HeaderMap,
    flow: String,
    params: IndexMap<String, String>,
    bytes: &Bytes,
) -> Answered {
    let spec = api.engine.spec.flows.get(&flow).ok_or_else(|| Fault::new(404, "no such flow"))?;
    if !caller.is_one_of(&spec.roles, spec.of_org) {
        return Err(Fault::new(403, format!("only for: {}", spec.roles.join(", "))));
    }
    let input = fitted(&spec.input, body(bytes)?, true).map_err(|why| Fault::new(400, why))?;
    let key = match headers.get("idempotency-key") {
        None => None,
        Some(key) => {
            let key = key.to_str().ok().filter(|key| !key.is_empty() && key.len() <= LONGEST_KEY);
            Some(key.ok_or_else(|| Fault::new(400, "the idempotency key is empty, too long or not text"))?.to_owned())
        }
    };
    let (id, run) = api.engine.start(Start { flow, caller: caller.clone(), params, input, key }).await?;
    Ok(run_answer(&id, &run, &caller))
}

/// 200 for a finished run, 202 for an active one, 422 for a failed one.
fn run_answer(id: &str, run: &Run, caller: &Caller) -> Response {
    let status = match run.state {
        RunState::Done => StatusCode::OK,
        RunState::Failed | RunState::Undoing => StatusCode::UNPROCESSABLE_ENTITY,
        RunState::Running | RunState::Waiting => StatusCode::ACCEPTED,
    };
    (status, Json(seen_run(id, run, caller))).into_response()
}

/// The run as visible to `caller`: step outputs are limited to the flow's `shows`, except for
/// admins.
fn seen_run(id: &str, run: &Run, caller: &Caller) -> Value {
    let steps = run.steps.iter().map(|(name, step)| {
        let shows = run.plan.iter().find(|one| one.name == *name).map(|one| one.shows.as_slice()).unwrap_or_default();
        let out = match &step.out {
            out if caller.role == ADMIN => out.clone(),
            Value::Object(out) => {
                out.iter().filter(|(field, _)| shows.contains(field)).map(|(k, v)| (k.clone(), v.clone())).collect()
            }
            _ => Value::Null,
        };
        (name.clone(), json!({"state": step.state, "outcome": step.outcome, "out": out}))
    });
    json!({
        "id": id,
        "flow": run.flow,
        "about": run.about,
        "state": run.state,
        "error": run.error,
        "steps": steps.collect::<serde_json::Map<_, _>>(),
    })
}

/// The caller and the run id.
struct Asked {
    headers: HeaderMap,
    id: String,
    /// The organization in the path, if one is.
    org: Option<String>,
}

impl Asked {
    fn new(headers: HeaderMap, given: &Given) -> Self {
        Self { headers, id: place(given, "p1").to_owned(), org: given.org().map(str::to_owned) }
    }

    /// The caller and the run, if they can currently see it.
    async fn run(&self, api: &Api) -> Fallible<(Caller, Run)> {
        let caller = api.auth.caller_or_key(&self.headers).await?;
        let mut tx = api.engine.tx();
        let run = load(&mut tx, &self.id).await?.ok_or_else(|| missing("run"))?;
        let caller = caller.within(&mut tx, run.org()).await?;
        let elsewhere = self.org.is_some() && self.org.as_deref() != run.org();
        let elsewhere = elsewhere || caller.via.as_ref().is_some_and(|via| Some(via.org.as_str()) != run.org());
        if elsewhere || !visible(&run, &caller) {
            return Err(missing("run"));
        }
        Ok((caller, run))
    }
}

/// Counts a watched run for the account until dropped.
struct Watching(Arc<Api>, String);

impl Watching {
    fn new(api: &Arc<Api>, account: &str) -> Fallible<Self> {
        let mut watching = api.watching.lock().map_err(|_| Fault::new(500, "poisoned"))?;
        let count = watching.entry(account.to_owned()).or_default();
        if *count >= MOST_WATCHED {
            return Err(Fault::new(429, "you are watching too many runs"));
        }
        *count += 1;
        Ok(Self(Arc::clone(api), account.to_owned()))
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let Ok(mut watching) = self.0.watching.lock() else { return };
        if let Some(count) = watching.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                watching.remove(&self.1);
            }
        }
    }
}

async fn run(State(api): Shared, headers: HeaderMap, given: Given) -> Answered {
    let asked = Asked::new(headers, &given);
    let (caller, run) = asked.run(&api).await?;
    Ok(Json(seen_run(&asked.id, &run, &caller)).into_response())
}

/// Sends the run and its emitted data to `sender` while it is active and the caller can see it.
async fn tell_of(api: &Api, asked: &Asked, sender: &Sender<(&'static str, Value)>) {
    let (mut told, mut last) = (Value::Null, 0);
    while !api.engine.lives.stopped() {
        let (sent, mut live) = api.engine.lives.watch(&asked.id);
        let Ok((caller, run)) = asked.run(api).await else {
            return;
        };
        let seen = seen_run(&asked.id, &run, &caller);
        if seen != told {
            if sender.send(("run", seen.clone())).await.is_err() {
                return;
            }
            told = seen;
        }
        if run.state.ended() {
            return;
        }
        for (number, data) in sent.into_iter().filter(|(number, _)| *number > last).collect::<Vec<_>>() {
            if sender.send(("data", data)).await.is_err() {
                return;
            }
            last = number;
        }
        let mut look = Instant::now() + LOOK_AGAIN;
        loop {
            let data = tokio::select! {
                // In this order, so that a lot of data does not delay the check.
                biased;
                () = sender.closed() => return,
                () = tokio::time::sleep_until(look) => None,
                data = live.recv() => Some(data),
            };
            match data {
                Some(Ok((number, data))) => {
                    if sender.send(("data", data)).await.is_err() {
                        return;
                    }
                    last = number;
                }
                // The run stopped working in this process, or this watcher fell behind. The state
                // is read from the store.
                Some(Err(RecvError::Closed | RecvError::Lagged(_))) => break,
                None => {
                    // It may continue in another process, or the caller may have lost access.
                    let Ok((caller, run)) = asked.run(api).await else {
                        return;
                    };
                    if seen_run(&asked.id, &run, &caller) != told {
                        break;
                    }
                    look = Instant::now() + LOOK_AGAIN;
                }
            }
        }
    }
}

/// Streams the run on every change (`run`) and emitted data (`data`) until it ends.
async fn watch(
    State(api): Shared,
    headers: HeaderMap,
    given: Given,
) -> Result<Sse<impl Stream<Item = Result<Sent, Infallible>>>, Fault> {
    let asked = Asked::new(headers, &given);
    let (caller, _) = asked.run(&api).await?;
    let watching = Watching::new(&api, &caller.account)?;
    let (sender, receiver) = tokio::sync::mpsc::channel(64);
    tokio::spawn(async move {
        // It ends with the run, when the client disconnects, or after the maximum duration.
        let _ = tokio::time::timeout(LONGEST_WATCH, tell_of(&api, &asked, &sender)).await;
        drop(watching);
    });
    let stream = stream::unfold(receiver, |mut receiver| async move {
        let (name, data) = receiver.recv().await?;
        Some((Ok(Sent::default().event(name).data(data.to_string())), receiver))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// Open tasks for the caller, or for their role unless they started the run. If `x-org` names an
/// organization, this includes tasks for their grade in it. With an organization in the path, only
/// those.
async fn tasks(State(api): Shared, headers: HeaderMap, given: Given, Query(page): Query<Page>) -> Answered {
    let caller = api.auth.caller_in(&headers, given.org()).await?;
    let store = &api.engine.store;
    if caller.is_admin() && caller.member.is_none() {
        let found = store.list(page.listed(TASKS, None)).await?;
        return Ok(page.of(found.iter().map(|(id, doc)| whole(id, doc)).collect()));
    }
    let (spec, all) = (&api.engine.spec, caller.is_admin());
    let mut own = Vec::new();
    let mut owners = Vec::new();
    if given.org().is_none() && caller.via.is_none() {
        owners.extend(if all { spec.roles.clone() } else { vec![caller.role.clone()] });
        own.push(caller.account.clone());
    }
    if let Some(Member { org, grade }) = &caller.member {
        let grades = if all { &spec.grades } else { std::slice::from_ref(grade) };
        owners.extend(grades.iter().map(|grade| task_owner(org, grade)));
        own.push(task_owner(org, &caller.account));
    }
    owners.extend(own.iter().cloned());
    let mut found = Vec::new();
    for owner in &owners {
        found.extend(store.list(page.listed(TASKS, Some(owner))).await?);
    }
    found.sort_by(|(one, _), (other, _)| other.cmp(one));
    found.truncate(usize::try_from(page.limit()).unwrap_or(usize::MAX));
    let full = i64::try_from(found.len()).is_ok_and(|length| length == page.limit());
    let next = found.last().filter(|_| full).map(|(id, _)| id.clone());
    // Tasks of runs they started are for someone else with that role.
    let others = |doc: &Doc| {
        caller.is_admin()
            || own.contains(&doc.owner)
            || doc.body.as_ref().is_some_and(|task| task["by"] != json!(caller.account))
    };
    let items: Vec<Value> = found.iter().filter(|(_, doc)| others(doc)).map(|(id, doc)| whole(id, doc)).collect();
    Ok(Json(json!({"items": items, "next": next})).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Said {
    outcome: Option<String>,
    #[serde(default)]
    data: Value,
}

async fn answer(State(api): Shared, headers: HeaderMap, given: Given, bytes: Bytes) -> Answered {
    // API keys cannot answer `ask` steps.
    api.auth.anyone(&headers).await?;
    let asked = Asked::new(headers, &given);
    let (caller, _) = asked.run(&api).await?;
    let said: Said = body(&bytes)?;
    let (id, reply) = (asked.id, Reply { outcome: said.outcome, out: said.data });
    let run = api.engine.answer(&id, place(&given, "p2"), &caller, reply).await?;
    Ok(run_answer(&id, &run, &caller))
}
