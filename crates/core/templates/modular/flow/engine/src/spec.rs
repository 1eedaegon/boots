//! Parses and checks `app.yaml`. All problems are reported at once, each with its location and a
//! suggestion.

use std::fmt;

use indexmap::IndexMap;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::fields::{Fields, parse_fields};

/// The role with all permissions.
pub const ADMIN: &str = "admin";
/// The default timeout of a `call` step.
pub(crate) const CALL_TIMEOUT_MS: i64 = 60_000;
/// The default number of retries of a `call` step.
const CALL_RETRIES: u32 = 3;
const DAY_MS: i64 = 86_400_000;
/// The minimum for `keep.keys`. Stripe and Paddle retry webhooks for three days, and an invitation
/// is valid for a week.
const SHORTEST_KEYS_MS: i64 = 7 * DAY_MS;
/// Names reserved by the API under `/api`.
const TAKEN: [&str; 14] = [
    "accounts",
    "api-keys",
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
    "sso",
    "tasks",
];
/// The outcome of a waiting step after its timeout.
pub(crate) const TIMEOUT: &str = "timeout";
/// The `ask` value for the person who started the run.
pub(crate) const STARTER: &str = "starter";
/// Reserved words among roles.
const NOT_ROLES: [&str; 4] = [STARTER, "owner", "all", "any"];
/// Reserved words among grades. `owner` is an ordinary grade.
const NOT_GRADES: [&str; 4] = [STARTER, "all", "any", ADMIN];
/// The subject of organization events, such as `org.joined`.
pub(crate) const ORG: &str = "org";
/// Names also reserved if there are organizations.
const TAKEN_BY_ORGS: [&str; 5] = [ORG, "orgs", "members", "invites", "join"];

#[derive(Debug, Clone)]
pub struct Spec {
    pub name: String,
    /// The roles. New accounts get the first.
    pub roles: Vec<String>,
    /// Whether sign-up is open, or only admins create accounts.
    pub signup: bool,
    /// The grades in an organization. Its creator gets the first. Empty if the app has no
    /// organizations.
    pub grades: Vec<String>,
    pub records: IndexMap<String, Record>,
    pub flows: IndexMap<String, Flow>,
    pub keep: Keep,
}

/// How long old data is kept, in milliseconds; forever if none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Keep {
    /// Runs, counted from their end.
    pub runs: Option<i64>,
    /// Deduplication data: idempotency keys, processed signals, webhook ids, and usage records that
    /// were already summed.
    pub keys: Option<i64>,
    /// The events, which are also the history of records.
    pub events: Option<i64>,
}

/// A record type.
#[derive(Debug, Clone)]
pub struct Record {
    pub fields: Fields,
    /// Whether its records belong to organizations. `crud` and `readers` are then grades.
    pub of_org: bool,
    /// Who can create, change and delete their own over HTTP; nobody if empty.
    pub crud: Vec<String>,
    /// Who can read all of them, besides admins. Others can read their own.
    pub readers: Readers,
}

#[derive(Debug, Clone)]
pub struct Flow {
    pub on: Trigger,
    /// Whether it runs for an organization. `roles` are then grades.
    pub of_org: bool,
    pub roles: Vec<String>,
    /// The record type of `{id}` in the route.
    pub about: Option<About>,
    pub input: Fields,
    /// Sorted so that each step follows the ones it depends on.
    pub steps: Vec<Step>,
}

impl Record {
    /// Whether `role`, or grade, may read everyone's.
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
    /// Whether any readable record is accepted, not only the caller's own.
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
    /// Runs when any of `after` is met, instead of all.
    pub any: bool,
    /// The possible outcomes; empty if it has none.
    pub then: Vec<String>,
    pub undo: bool,
    pub retry: u32,
    pub timeout_ms: Option<i64>,
    pub shows: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Kind {
    /// Reads and writes records. Committed together with adjacent `do` steps.
    Do,
    /// Calls another service. Retried with the same key.
    Call,
    /// Waits for `signal` with the reference in the output `field` of `step`.
    Wait { signal: String, step: String, field: String },
    /// Waits for a person with this role who did not start the run, or for the starter if it is
    /// `starter`.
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
    orgs: Vec<String>,
    #[serde(default)]
    records: IndexMap<String, RawRecord>,
    #[serde(default)]
    flows: IndexMap<String, RawFlow>,
    #[serde(default)]
    keep: RawKeep,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecord {
    #[serde(default)]
    of: Option<String>,
    #[serde(default)]
    fields: IndexMap<String, String>,
    #[serde(default)]
    crud: Many,
    #[serde(default)]
    read: Many,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawKeep {
    runs: Option<String>,
    keys: Option<String>,
    events: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFlow {
    on: String,
    #[serde(default)]
    of: Option<String>,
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
                // Read as text, because YAML would turn `yes` and `no` into booleans.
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
    /// Parses `text`, or returns all problems.
    pub fn parse(text: &str) -> Result<Self, Vec<String>> {
        let raw: RawSpec = serde_saphyr::from_str(text).map_err(|error| vec![format!("app.yaml: {error}")])?;
        let mut problems = Problems::default();
        let spec = check(raw, &mut problems);
        if problems.0.is_empty() { Ok(spec) } else { Err(problems.0) }
    }

    /// The required handlers, named as in `App::on`.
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

    /// Whether records of this kind belong to organizations.
    pub fn of_org(&self, record: &str) -> bool {
        self.records.get(record).is_some_and(|record| record.of_org)
    }

    /// Whether `role` is included in `allowed`.
    pub fn allows(allowed: &[String], role: &str) -> bool {
        role == ADMIN || allowed.iter().any(|one| one == role)
    }
}

/// Query parameters of lists other than field names.
pub(crate) const PAGED: [&str; 4] = ["before", "after", "limit", "mine"];

fn check(raw: RawSpec, problems: &mut Problems) -> Spec {
    let mut roles = raw.roles;
    if roles.is_empty() {
        roles.push("customer".to_owned());
    }
    if roles[0] == ADMIN {
        problems.add("roles", "new accounts get the first role, so it cannot be admin");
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
        problems.add("roles", format!("`{role}` is reserved; use another name for this role"));
    }
    let grades = raw.orgs;
    check_grades(&grades, problems);
    let names = Names { roles: &roles, grades: &grades };
    let mut records = IndexMap::new();
    for (name, record) in raw.records {
        let place = format!("records.{name}");
        name_ok(&name, &place, problems);
        if names.taken(&name) {
            problems.add(&place, "this name is reserved by the API");
        }
        records.insert(name, check_record(record, &place, &names, problems));
    }
    let mut flows = IndexMap::new();
    let mut taken = record_routes(&records);
    for (name, flow) in raw.flows {
        let place = format!("flows.{name}");
        name_ok(&name, &place, problems);
        let flow = check_flow(flow, &place, &names, &records, &mut taken, problems);
        flows.insert(name, flow);
    }
    let keep = check_keep(&raw.keep, problems);
    Spec { name: raw.name, roles, signup, grades, records, flows, keep }
}

fn check_keep(raw: &RawKeep, problems: &mut Problems) -> Keep {
    let mut time = |name: &str, text: &Option<String>, shortest: i64| {
        let place = format!("keep.{name}");
        let text = text.as_ref()?;
        let Some(ms) = duration_ms(text) else {
            problems.add(&place, format!("`{text}` is not a time such as `30d` (s, m, h, d)"));
            return None;
        };
        if ms < shortest {
            problems.add(&place, format!("the minimum is {}d, because repeats can still arrive", shortest / DAY_MS));
        }
        Some(ms)
    };
    Keep {
        runs: time("runs", &raw.runs, 0),
        keys: time("keys", &raw.keys, SHORTEST_KEYS_MS),
        events: time("events", &raw.events, 0),
    }
}

/// The valid roles and grades.
struct Names<'a> {
    roles: &'a [String],
    grades: &'a [String],
}

impl Names<'_> {
    fn taken(&self, name: &str) -> bool {
        TAKEN.contains(&name) || (!self.grades.is_empty() && TAKEN_BY_ORGS.contains(&name))
    }

    /// Whether `of` is `org`.
    fn of_org(&self, of: Option<&str>, place: &str, problems: &mut Problems) -> bool {
        match of {
            None => return false,
            Some(ORG) if self.grades.is_empty() => {
                problems.add(place, "`of: org` requires the grades of members, as in `orgs: [owner, member]`");
            }
            Some(ORG) => {}
            Some(other) => problems.add(&format!("{place}.of"), format!("`{other}` is not `org`")),
        }
        true
    }

    /// Checks that each of `given` is a known grade or role.
    fn known(&self, given: Vec<String>, of_org: bool, place: &str, problems: &mut Problems) -> Vec<String> {
        let (what, known) = if of_org { ("grade", self.grades) } else { ("role", self.roles) };
        for name in given.iter().filter(|name| !known.contains(name)) {
            problems.add(place, no_such(what, name, known.iter()));
        }
        given
    }
}

fn check_grades(grades: &[String], problems: &mut Problems) {
    for (nth, grade) in grades.iter().enumerate() {
        name_ok(grade, "orgs", problems);
        if NOT_GRADES.contains(&grade.as_str()) {
            problems.add("orgs", format!("`{grade}` is reserved; use another name for this grade"));
        }
        if grades[..nth].contains(grade) {
            problems.add("orgs", format!("`{grade}` is defined twice"));
        }
    }
}

fn check_record(raw: RawRecord, place: &str, names: &Names, problems: &mut Problems) -> Record {
    let of_org = names.of_org(raw.of.as_deref(), place, problems);
    let crud = names.known(raw.crud.list(), of_org, &format!("{place}.crud"), problems);
    let mut read = raw.read.list();
    if !of_org {
        read.retain(|who| who != "owner");
    }
    let readers = if read.iter().any(|who| who == "all") {
        Readers::Everyone
    } else {
        let mut read = names.known(read, of_org, &format!("{place}.read"), problems);
        if of_org {
            // Records of an organization have no single owner, so a type that can be written must
            // also be readable by those roles.
            read.extend(crud.iter().cloned());
        }
        Readers::Roles(read)
    };
    for name in raw.fields.keys().filter(|name| PAGED.contains(&name.as_str())) {
        problems.add(&format!("{place}.fields.{name}"), "this is a query parameter of lists; use another name");
    }
    let fields = parse_fields(raw.fields, &format!("{place}.fields"), &mut problems.0);
    Record { fields, of_org, crud, readers }
}

/// The routes used by records with `crud`, which flows cannot use.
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
    names: &Names,
    records: &IndexMap<String, Record>,
    taken: &mut Vec<(String, String)>,
    problems: &mut Problems,
) -> Flow {
    let on = trigger(&raw.on, &format!("{place}.on"), problems);
    let of_org = names.of_org(raw.of.as_deref(), place, problems);
    let flow_roles = names.known(raw.roles.list(), of_org, &format!("{place}.as"), problems);
    if let Trigger::Http { method, path } = &on {
        let route = (method.clone(), route_shape(path));
        if taken.contains(&route) {
            problems.add(&format!("{place}.on"), format!("`{}` is already a route", raw.on));
        }
        taken.push(route);
        let first = path.split('/').nth(1).unwrap_or("");
        if names.taken(first) {
            problems.add(&format!("{place}.on"), format!("`/{first}` is reserved by the API"));
        }
        if flow_roles.is_empty() {
            problems.add(place, "define who can start it, as in `as: customer`");
        }
        let has_id = path.split('/').any(|part| part == "{id}");
        match (&raw.about, has_id) {
            (None, true) => problems.add(
                place,
                "the route has `{id}`: add `about: <record>` for the caller's own records, or `about: any <record>` for all that they can read",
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
        check_event_org(&on, of_org, names, records, place, problems);
    }
    let about = raw.about.map(|about| {
        let any = about.strip_prefix("any ");
        About { record: any.unwrap_or(&about).trim().to_owned(), any: any.is_some() }
    });
    if let Some(About { record, .. }) = &about {
        match records.get(record) {
            None => problems.add(&format!("{place}.about"), no_such("record", record, records.keys())),
            Some(found) => same_org(found.of_org, of_org, record, place, problems),
        }
    }
    let input = parse_fields(raw.input, &format!("{place}.input"), &mut problems.0);
    let steps = check_steps(raw.steps, &format!("{place}.steps"), names, of_org, problems);
    Flow { on, of_org, roles: flow_roles, about, input, steps }
}

/// A flow and its record must both be `of: org`, or neither.
fn same_org(record: bool, flow: bool, name: &str, place: &str, problems: &mut Problems) {
    if record && !flow {
        problems.add(place, format!("a `{name}` belongs to an organization, so this flow must be `of: org` too"));
    } else if flow && !record {
        problems.add(place, format!("a `{name}` does not belong to an organization, so this flow cannot be `of: org`"));
    }
}

/// A flow that is not started by a request gets its organization from the event.
fn check_event_org(
    on: &Trigger,
    of_org: bool,
    names: &Names,
    records: &IndexMap<String, Record>,
    place: &str,
    problems: &mut Problems,
) {
    let Trigger::Event(event) = on else {
        if of_org {
            problems.add(place, "`every` starts one run for the whole app, so this flow cannot be `of: org`");
        }
        return;
    };
    let kind = event.split('.').next().unwrap_or(event);
    if kind == ORG && !names.grades.is_empty() {
        same_org(true, of_org, kind, place, problems);
    } else if let Some(record) = records.get(kind) {
        same_org(record.of_org, of_org, kind, place, problems);
    }
}

/// `path` with normalized parameter names.
fn route_shape(path: &str) -> String {
    path.split('/').map(|part| if part.starts_with('{') { "{}" } else { part }).collect::<Vec<_>>().join("/")
}

fn trigger(on: &str, place: &str, problems: &mut Problems) -> Trigger {
    let (first, rest) = on.split_once(' ').unwrap_or((on, ""));
    if first == "every" {
        return Trigger::Every(duration_ms(rest.trim()).unwrap_or_else(|| {
            problems.add(place, "add an interval, as in `every 10m` (s, m, h, d)");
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
            problems.add(place, "flows change data, so GET is not allowed; records are read at `/<record>`");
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
    names: &Names,
    of_org: bool,
    problems: &mut Problems,
) -> Vec<Step> {
    if raw.is_empty() {
        problems.add(place, "a flow needs at least one step");
    }
    let mut steps = Vec::new();
    for (name, step) in raw {
        let place = format!("{place}.{name}");
        name_ok(&name, &place, problems);
        steps.push(check_step(name, step.unwrap_or_default(), &place, names, of_org, problems));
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
            problems.add(
                &format!("{place}.of"),
                format!("it needs `after: {of}`, because it waits for a field of that step"),
            );
        }
    }
    in_order(steps, place, problems)
}

impl Step {
    /// Whether a signal, an answer or a handler can give `outcome`. `timeout` is not accepted: it
    /// only results from expiry.
    pub fn takes(&self, outcome: Option<&str>) -> bool {
        outcome.map_or(self.then.is_empty(), |outcome| self.then.iter().any(|one| one == outcome))
    }

    /// Whether it waits for a signal or a person.
    pub fn waits(&self) -> bool {
        matches!(self.kind, Kind::Wait { .. } | Kind::Ask(_))
    }
}

fn check_step(name: String, raw: RawStep, place: &str, names: &Names, of_org: bool, problems: &mut Problems) -> Step {
    let kinds = usize::from(raw.call) + usize::from(raw.wait.is_some()) + usize::from(raw.ask.is_some());
    if kinds > 1 {
        problems.add(place, "a step can only have one of `call`, `wait` and `ask`");
    }
    let kind = if let Some(signal) = raw.wait {
        let of = raw.of.unwrap_or_default();
        let (step, field) = of.split_once('.').unwrap_or_else(|| {
            problems.add(&format!("{place}.of"), "add the step and field with the reference, as in `of: pay.payment`");
            ("", "")
        });
        Kind::Wait { signal, step: step.to_owned(), field: field.to_owned() }
    } else if let Some(role) = raw.ask {
        if !of_org && role == names.roles[0] {
            let hint = "every new account has this role; use `ask: starter` to ask the person who started the run";
            problems.add(&format!("{place}.ask"), hint);
        } else if role != STARTER {
            names.known(vec![role.clone()], of_org, &format!("{place}.ask"), problems);
        }
        Kind::Ask(role)
    } else if raw.call {
        Kind::Call
    } else {
        Kind::Do
    };
    let waits = matches!(kind, Kind::Wait { .. } | Kind::Ask(_));
    if waits && raw.undo {
        problems.add(place, "a waiting step has nothing to `undo`");
    }
    let then = raw.then.list();
    if then.iter().any(|outcome| outcome == TIMEOUT) {
        problems.add(place, "`timeout` is the outcome of an expired `wait` or `ask`; use another name");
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

/// `steps` sorted by dependency, otherwise in the given order.
fn in_order(mut steps: Vec<Step>, place: &str, problems: &mut Problems) -> Vec<Step> {
    let mut ordered: Vec<Step> = Vec::with_capacity(steps.len());
    while !steps.is_empty() {
        let known: Vec<String> = steps.iter().map(|step| step.name.clone()).collect();
        let next = steps.iter().position(|step| {
            // Unknown steps were already reported.
            step.after.iter().all(|after| !known.contains(&after.step))
        });
        let Some(next) = next else {
            problems.add(place, format!("{} depend on each other in a cycle", known.join(", ")));
            ordered.append(&mut steps);
            break;
        };
        ordered.push(steps.remove(next));
    }
    ordered
}

pub(crate) fn no_such<'a>(what: &str, name: &str, known: impl Iterator<Item = &'a String>) -> String {
    let known = known.map(String::as_str).collect::<Vec<_>>().join(", ");
    let known = if known.is_empty() { "none".to_owned() } else { known };
    format!("no {what} `{name}` (there is: {known})")
}

fn name_ok(name: &str, place: &str, problems: &mut Problems) {
    let sound = name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !sound {
        problems.add(place, "a name must consist of lowercase letters, digits and `_`, and start with a letter");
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
