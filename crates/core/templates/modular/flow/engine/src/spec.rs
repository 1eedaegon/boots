//! What `app.yaml` says, read and checked. Every problem is told at once, each
//! with where it is and what would do instead.

use std::fmt;

use indexmap::IndexMap;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::fields::{Fields, parse_fields};

/// The role that may do and see everything.
pub const ADMIN: &str = "admin";
/// How long a `call` step is waited for unless it says otherwise.
const CALL_TIMEOUT_MS: i64 = 60_000;
/// How many times a `call` step is tried again unless it says otherwise.
const CALL_RETRIES: u32 = 3;
/// Names the API keeps for itself under `/api`.
const TAKEN: [&str; 12] = [
    "accounts",
    "events",
    "hooks",
    "login",
    "logout",
    "me",
    "openapi.json",
    "password",
    "runs",
    "signals",
    "signup",
    "tasks",
];
/// How a step that waits comes out when nobody answers in time.
pub(crate) const TIMEOUT: &str = "timeout";
/// Whom a step asks if it asks whoever started the run.
pub(crate) const STARTER: &str = "starter";
/// Words that mean something where a role is named.
const NOT_ROLES: [&str; 4] = [STARTER, "owner", "all", "any"];

#[derive(Debug, Clone)]
pub struct Spec {
    pub name: String,
    /// The roles people have; the first is given to whoever signs up.
    pub roles: Vec<String>,
    /// Whether anyone may sign up, or only an admin opens accounts.
    pub signup: bool,
    pub records: IndexMap<String, Record>,
    pub flows: IndexMap<String, Flow>,
}

/// A kind of thing the app keeps.
#[derive(Debug, Clone)]
pub struct Record {
    pub fields: Fields,
    /// Who may make, change and delete their own over HTTP; nobody if empty.
    pub crud: Vec<String>,
    /// Who may read everyone's, besides an admin; the others read their own.
    pub readers: Readers,
}

#[derive(Debug, Clone)]
pub struct Flow {
    pub on: Trigger,
    pub roles: Vec<String>,
    /// The record `{id}` of the route names.
    pub about: Option<About>,
    pub input: Fields,
    /// In an order in which each step follows those it waits for.
    pub steps: Vec<Step>,
}

impl Record {
    /// Whether `role` may read everyone's.
    pub fn read_by(&self, role: &str) -> bool {
        match &self.readers {
            Readers::Everyone => true,
            Readers::Roles(roles) => Spec::allows(roles, role),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readers {
    Everyone,
    Roles(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct About {
    pub record: String,
    /// Whether any that the caller may read will do, rather than only their own.
    pub any: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    Http { method: String, path: String },
    Event(String),
    Every(i64),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub kind: Kind,
    pub after: Vec<After>,
    /// Runs when any of `after` came out right, rather than all of them.
    pub any: bool,
    /// The outcomes it may have; none if it only finishes.
    pub then: Vec<String>,
    pub undo: bool,
    pub retry: u32,
    pub timeout_ms: Option<i64>,
    pub shows: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Kind {
    /// Reads and writes records; commits with the steps around it.
    Do,
    /// Calls the outside world; tried again under the same key.
    Call,
    /// Waits for `signal` about what `step` handed on as `field`.
    Wait { signal: String, step: String, field: String },
    /// Waits for a person of this role, other than who started the run; or for
    /// that one, if it is `starter`.
    Ask(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct After {
    pub step: String,
    pub outcome: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpec {
    name: String,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    signup: Option<String>,
    #[serde(default)]
    records: IndexMap<String, RawRecord>,
    #[serde(default)]
    flows: IndexMap<String, RawFlow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecord {
    #[serde(default)]
    fields: IndexMap<String, String>,
    #[serde(default)]
    crud: Many,
    #[serde(default)]
    read: Many,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFlow {
    on: String,
    #[serde(default, rename = "as")]
    roles: Many,
    #[serde(default)]
    about: Option<String>,
    #[serde(default)]
    input: IndexMap<String, String>,
    steps: IndexMap<String, Option<RawStep>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawStep {
    after: Many,
    any: bool,
    then: Many,
    call: bool,
    wait: Option<String>,
    of: Option<String>,
    ask: Option<String>,
    undo: bool,
    retry: Option<u32>,
    timeout: Option<String>,
    shows: Many,
}

/// One name, or a list of them.
#[derive(Default)]
struct Many(Vec<String>);

impl<'de> Deserialize<'de> for Many {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Names;
        impl<'de> Visitor<'de> for Names {
            type Value = Many;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a name or a list of names")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Many, E> {
                Ok(Many::default())
            }

            fn visit_str<E: serde::de::Error>(self, name: &str) -> Result<Many, E> {
                Ok(Many(vec![name.to_owned()]))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut names: A) -> Result<Many, A::Error> {
                // Each asked for as text, or `yes` and `no` would be true and false.
                let mut found = Vec::new();
                while let Some(name) = names.next_element::<String>()? {
                    found.push(name);
                }
                Ok(Many(found))
            }
        }
        from.deserialize_any(Names)
    }
}

impl Many {
    fn list(self) -> Vec<String> {
        self.0
    }
}

/// The problems found so far.
#[derive(Default)]
struct Problems(Vec<String>);

impl Problems {
    fn add(&mut self, place: &str, problem: impl std::fmt::Display) {
        self.0.push(format!("{place}: {problem}"));
    }
}

impl Spec {
    /// Reads `text`, or tells every problem in it.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let raw: RawSpec = serde_saphyr::from_str(text).map_err(|error| vec![format!("app.yaml: {error}")])?;
        let mut problems = Problems::default();
        let spec = check(raw, &mut problems);
        if problems.0.is_empty() { Ok(spec) } else { Err(problems.0) }
    }

    /// The handlers the flows need, as `App::on` names them.
    pub fn handlers(&self) -> Vec<(String, bool)> {
        let mut names = Vec::new();
        for (flow, spec) in &self.flows {
            for step in &spec.steps {
                if matches!(step.kind, Kind::Do | Kind::Call) {
                    names.push((format!("{flow}.{}", step.name), step.kind == Kind::Call));
                }
                if step.undo {
                    names.push((format!("{flow}.{}.undo", step.name), step.kind == Kind::Call));
                }
            }
        }
        names
    }

    /// Whether `role` may act where `allowed` may.
    pub fn allows(allowed: &[String], role: &str) -> bool {
        role == ADMIN || allowed.iter().any(|one| one == role)
    }
}

/// What a list may be asked for besides the fields of its records.
pub(crate) const PAGED: [&str; 4] = ["before", "after", "limit", "mine"];

fn check(raw: RawSpec, problems: &mut Problems) -> Spec {
    let mut roles = raw.roles;
    if roles.is_empty() {
        roles.push("customer".to_owned());
    }
    if roles[0] == ADMIN {
        problems.add("roles", "the first role is given to whoever signs up, so it cannot be admin");
    }
    if !roles.iter().any(|role| role == ADMIN) {
        roles.push(ADMIN.to_owned());
    }
    let signup = match raw.signup.as_deref() {
        None | Some("open") => true,
        Some("closed") => false,
        Some(other) => {
            problems.add("signup", format!("`{other}` is not `open` or `closed`"));
            false
        }
    };
    for role in roles.iter().filter(|role| NOT_ROLES.contains(&role.as_str())) {
        problems.add("roles", format!("`{role}` has a meaning of its own; name this role another way"));
    }
    let mut records = IndexMap::new();
    for (name, record) in raw.records {
        let place = format!("records.{name}");
        name_ok(&name, &place, problems);
        if TAKEN.contains(&name.as_str()) {
            problems.add(&place, "the API uses this name itself");
        }
        let crud = known_roles(record.crud.list(), &roles, &format!("{place}.crud"), problems);
        let mut read = record.read.list();
        read.retain(|who| who != "owner");
        let readers = if read.iter().any(|who| who == "all") {
            Readers::Everyone
        } else {
            Readers::Roles(known_roles(read, &roles, &format!("{place}.read"), problems))
        };
        for name in record.fields.keys().filter(|name| PAGED.contains(&name.as_str())) {
            problems.add(&format!("{place}.fields.{name}"), "lists are asked for with that word; take another name");
        }
        let fields = parse_fields(record.fields, &format!("{place}.fields"), &mut problems.0);
        records.insert(name, Record { fields, crud, readers });
    }
    let mut flows = IndexMap::new();
    let mut taken = record_routes(&records);
    for (name, flow) in raw.flows {
        let place = format!("flows.{name}");
        name_ok(&name, &place, problems);
        let flow = check_flow(flow, &place, &roles, &records, &mut taken, problems);
        flows.insert(name, flow);
    }
    Spec { name: raw.name, roles, signup, records, flows }
}

/// The routes records with `crud` take, so that no flow takes them too.
fn record_routes(records: &IndexMap<String, Record>) -> Vec<(String, String)> {
    let mut taken = Vec::new();
    for (name, record) in records {
        for (method, path, needs_crud) in [
            ("GET", format!("/{name}"), false),
            ("GET", format!("/{name}/{{}}"), false),
            ("POST", format!("/{name}"), true),
            ("PATCH", format!("/{name}/{{}}"), true),
            ("DELETE", format!("/{name}/{{}}"), true),
        ] {
            if !needs_crud || !record.crud.is_empty() {
                taken.push((method.to_owned(), path));
            }
        }
    }
    taken
}

fn check_flow(
    raw: RawFlow,
    place: &str,
    roles: &[String],
    records: &IndexMap<String, Record>,
    taken: &mut Vec<(String, String)>,
    problems: &mut Problems,
) -> Flow {
    let on = trigger(&raw.on, &format!("{place}.on"), problems);
    let flow_roles = known_roles(raw.roles.list(), roles, &format!("{place}.as"), problems);
    if let Trigger::Http { method, path } = &on {
        let route = (method.clone(), route_shape(path));
        if taken.contains(&route) {
            problems.add(&format!("{place}.on"), format!("`{}` is another route already", raw.on));
        }
        taken.push(route);
        let first = path.split('/').nth(1).unwrap_or("");
        if TAKEN.contains(&first) {
            problems.add(&format!("{place}.on"), format!("the API uses `/{first}` itself"));
        }
        if flow_roles.is_empty() {
            problems.add(place, "say who may start it, as in `as: customer`");
        }
        let has_id = path.split('/').any(|part| part == "{id}");
        match (&raw.about, has_id) {
            (None, true) => problems.add(
                place,
                "the route has `{id}`: say `about: <record>` for the caller's own, or `about: any <record>` for any they may read",
            ),
            (Some(_), false) => problems.add(place, "`about` needs `{id}` in the route"),
            _ => {}
        }
    } else {
        for (given, what) in
            [(!flow_roles.is_empty(), "as"), (raw.about.is_some(), "about"), (!raw.input.is_empty(), "input")]
        {
            if given {
                problems.add(place, format!("`{what}` is for flows started over HTTP"));
            }
        }
    }
    let about = raw.about.map(|about| {
        let any = about.strip_prefix("any ");
        About { record: any.unwrap_or(&about).trim().to_owned(), any: any.is_some() }
    });
    if let Some(About { record, .. }) = &about
        && !records.contains_key(record)
    {
        problems.add(&format!("{place}.about"), no_such("record", record, records.keys()));
    }
    let input = parse_fields(raw.input, &format!("{place}.input"), &mut problems.0);
    let steps = check_steps(raw.steps, &format!("{place}.steps"), roles, problems);
    Flow { on, roles: flow_roles, about, input, steps }
}

/// `path` with every parameter named the same.
fn route_shape(path: &str) -> String {
    path.split('/').map(|part| if part.starts_with('{') { "{}" } else { part }).collect::<Vec<_>>().join("/")
}

fn trigger(on: &str, place: &str, problems: &mut Problems) -> Trigger {
    let (first, rest) = on.split_once(' ').unwrap_or((on, ""));
    if first == "every" {
        return Trigger::Every(duration_ms(rest.trim()).unwrap_or_else(|| {
            problems.add(place, "say how often, as in `every 10m` (s, m, h, d)");
            60_000
        }));
    }
    if ["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&first) {
        let path = rest.trim();
        let sound = path.starts_with('/')
            && path.len() > 1
            && path.split('/').skip(1).all(|part| {
                let name = part.strip_prefix('{').and_then(|p| p.strip_suffix('}')).unwrap_or(part);
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            });
        if !sound {
            problems.add(place, format!("`{path}` is not a path such as `/orders/{{id}}/pay`"));
        }
        if first == "GET" {
            problems.add(place, "a flow changes things, so it is not started by GET; records are read at `/<record>`");
        }
        return Trigger::Http { method: first.to_owned(), path: path.to_owned() };
    }
    if !on.contains('.') || on.contains(' ') {
        problems.add(place, format!("`{on}` is not `POST /path`, an event such as `note.created`, or `every 10m`"));
    }
    Trigger::Event(on.to_owned())
}

fn check_steps(
    raw: IndexMap<String, Option<RawStep>>,
    place: &str,
    roles: &[String],
    problems: &mut Problems,
) -> Vec<Step> {
    if raw.is_empty() {
        problems.add(place, "a flow has at least one step");
    }
    let mut steps = Vec::new();
    for (name, step) in raw {
        let place = format!("{place}.{name}");
        name_ok(&name, &place, problems);
        steps.push(check_step(name, step.unwrap_or_default(), &place, roles, problems));
    }
    for step in &steps {
        let place = format!("{place}.{}", step.name);
        for after in &step.after {
            let Some(found) = steps.iter().find(|other| other.name == after.step) else {
                let names = steps.iter().map(|other| &other.name);
                problems.add(&format!("{place}.after"), no_such("step", &after.step, names));
                continue;
            };
            let Some(outcome) = &after.outcome else {
                continue;
            };
            let timed = found.timeout_ms.is_some() && outcome == TIMEOUT;
            if !found.then.contains(outcome) && !(timed && found.waits()) {
                problems.add(
                    &format!("{place}.after"),
                    no_such(&format!("outcome of `{}`", after.step), outcome, found.then.iter()),
                );
            }
        }
        if let Kind::Wait { step: of, .. } = &step.kind
            && !of.is_empty()
            && !step.after.iter().any(|after| after.step == *of)
        {
            problems.add(&format!("{place}.of"), format!("it must come `after: {of}`, whose field it waits by"));
        }
    }
    in_order(steps, place, problems)
}

impl Step {
    /// Whether it may come out as `outcome`. Only time makes it time out.
    pub fn takes(&self, outcome: Option<&str>) -> bool {
        outcome.map_or(self.then.is_empty(), |outcome| self.then.iter().any(|one| one == outcome))
    }

    /// Whether it waits for something from outside the flow.
    pub fn waits(&self) -> bool {
        matches!(self.kind, Kind::Wait { .. } | Kind::Ask(_))
    }
}

fn check_step(name: String, raw: RawStep, place: &str, roles: &[String], problems: &mut Problems) -> Step {
    let kinds = usize::from(raw.call) + usize::from(raw.wait.is_some()) + usize::from(raw.ask.is_some());
    if kinds > 1 {
        problems.add(place, "a step is one of `call`, `wait` and `ask`");
    }
    let kind = if let Some(signal) = raw.wait {
        let of = raw.of.unwrap_or_default();
        let (step, field) = of.split_once('.').unwrap_or_else(|| {
            problems.add(
                &format!("{place}.of"),
                "say which step's field names what is waited for, as in `of: pay.payment`",
            );
            ("", "")
        });
        Kind::Wait { signal, step: step.to_owned(), field: field.to_owned() }
    } else if let Some(role) = raw.ask {
        if role == roles[0] {
            let hint = "whoever signs up has this role: `ask: starter` asks who started the run";
            problems.add(&format!("{place}.ask"), hint);
        } else if role != STARTER {
            known_roles(vec![role.clone()], roles, &format!("{place}.ask"), problems);
        }
        Kind::Ask(role)
    } else if raw.call {
        Kind::Call
    } else {
        Kind::Do
    };
    let waits = matches!(kind, Kind::Wait { .. } | Kind::Ask(_));
    if waits && raw.undo {
        problems.add(place, "nothing is done by a step that waits, so there is nothing to `undo`");
    }
    let then = raw.then.list();
    if then.iter().any(|outcome| outcome == TIMEOUT) {
        problems.add(place, "`timeout` is what a `wait` or `ask` with a `timeout` comes out as; name this another way");
    }
    if raw.retry.is_some() && kind != Kind::Call {
        problems.add(place, "`retry` is for `call` steps");
    }
    if raw.timeout.is_some() && kind == Kind::Do {
        problems.add(place, "`timeout` is for `call`, `wait` and `ask` steps");
    }
    let timeout_ms = raw.timeout.map(|text| {
        duration_ms(&text).unwrap_or_else(|| {
            problems.add(&format!("{place}.timeout"), format!("`{text}` is not a time such as 30s, 5m, 3d"));
            CALL_TIMEOUT_MS
        })
    });
    let after = raw
        .after
        .list()
        .into_iter()
        .map(|text| match text.split_once('.') {
            Some((step, outcome)) => After { step: step.to_owned(), outcome: Some(outcome.to_owned()) },
            None => After { step: text, outcome: None },
        })
        .collect();
    Step {
        name,
        timeout_ms: if kind == Kind::Call { timeout_ms.or(Some(CALL_TIMEOUT_MS)) } else { timeout_ms },
        kind,
        after,
        any: raw.any,
        then,
        undo: raw.undo,
        retry: raw.retry.unwrap_or(CALL_RETRIES),
        shows: raw.shows.list(),
    }
}

/// `steps` with each after those it waits for, as written otherwise.
fn in_order(mut steps: Vec<Step>, place: &str, problems: &mut Problems) -> Vec<Step> {
    let mut ordered: Vec<Step> = Vec::with_capacity(steps.len());
    while !steps.is_empty() {
        let known: Vec<String> = steps.iter().map(|step| step.name.clone()).collect();
        let next = steps.iter().position(|step| {
            // One that is nowhere is told of already.
            step.after.iter().all(|after| !known.contains(&after.step))
        });
        let Some(next) = next else {
            problems.add(place, format!("{} wait for each other in a circle", known.join(", ")));
            ordered.append(&mut steps);
            break;
        };
        ordered.push(steps.remove(next));
    }
    ordered
}

fn known_roles(given: Vec<String>, roles: &[String], place: &str, problems: &mut Problems) -> Vec<String> {
    for role in &given {
        if !roles.contains(role) {
            problems.add(place, no_such("role", role, roles.iter()));
        }
    }
    given
}

fn no_such<'a>(what: &str, name: &str, known: impl Iterator<Item = &'a String>) -> String {
    let known = known.map(String::as_str).collect::<Vec<_>>().join(", ");
    let known = if known.is_empty() { "none".to_owned() } else { known };
    format!("no {what} `{name}` (there is: {known})")
}

fn name_ok(name: &str, place: &str, problems: &mut Problems) {
    let sound = name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !sound {
        problems.add(place, "a name is lowercase letters, digits and `_`, starting with a letter");
    }
}

/// `30s`, `5m`, `2h` or `3d` in milliseconds.
pub(crate) fn duration_ms(text: &str) -> Option<i64> {
    let (number, unit) = text.split_at_checked(text.len().checked_sub(1)?)?;
    let unit = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    number.parse::<u32>().ok().filter(|n| *n > 0).map(|n| i64::from(n) * unit)
}
