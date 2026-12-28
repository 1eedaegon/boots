//! What clients need to know of the app: TypeScript types and an OpenAPI
//! document, both read off `app.yaml`.

use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use crate::fields::Fields;
use crate::spec::{Flow, Spec, Trigger};

/// `line_item` as `LineItem`.
fn type_name(name: &str) -> String {
    name.split('_')
        .map(|word| {
            let mut letters = word.chars();
            letters.next().map(|first| first.to_ascii_uppercase().to_string() + letters.as_str()).unwrap_or_default()
        })
        .collect()
}

pub(super) fn typescript(spec: &Spec) -> String {
    let mut out = String::from("// Made from app.yaml by `boots check` and `boots dev`; do not edit.\n");
    let roles = spec.roles.iter().map(|role| format!("{role:?}")).collect::<Vec<_>>().join(" | ");
    let _ = writeln!(out, "\nexport type Role = {roles};");
    for (name, record) in &spec.records {
        let _ = writeln!(out, "\nexport interface {} {{\n  id: string;\n  owner: string;", type_name(name));
        for (field, kind) in &record.fields {
            // One only handlers write may not be written yet.
            let sure = kind.required && !kind.read_only;
            let _ = writeln!(out, "  {field}{}: {};", if sure { "" } else { "?" }, kind.kind.typescript());
        }
        out.push_str("}\n");
    }
    out.push_str("\n/** Each record, and what a client may write of it. */\nexport interface Records {\n");
    for (name, record) in &spec.records {
        let input = if record.crud.is_empty() { "never".to_owned() } else { input_type(&record.fields) };
        let _ = writeln!(out, "  {name}: {{ is: {}; input: {input} }};", type_name(name));
    }
    out.push_str("}\n\n/** Each flow started over HTTP: its input, the `{…}` of its route, and what its steps show. */\nexport interface Flows {\n");
    let started: Vec<(&String, &Flow, &String, &String)> = spec
        .flows
        .iter()
        .filter_map(|(name, flow)| match &flow.on {
            Trigger::Http { method, path } => Some((name, flow, method, path)),
            _ => None,
        })
        .collect();
    for (name, flow, _, path) in &started {
        let params = params(path).map(|param| format!("{param}: string")).collect::<Vec<_>>().join("; ");
        let params = if params.is_empty() { "Record<string, never>".to_owned() } else { format!("{{ {params} }}") };
        let steps = flow.steps.iter().map(|step| {
            let outcomes: Vec<String> = step.then.iter().map(|one| format!("{one:?}")).collect();
            let outcome = if outcomes.is_empty() { "null".to_owned() } else { outcomes.join(" | ") };
            let shows = step.shows.iter().map(|field| format!("{field}?: any")).collect::<Vec<_>>().join("; ");
            let shows = if shows.is_empty() { "null".to_owned() } else { format!("{{ {shows} }}") };
            format!("{}: Step<{outcome}, {shows}>", step.name)
        });
        let steps = steps.collect::<Vec<_>>().join("; ");
        let _ = writeln!(
            out,
            "  {name}: {{ input: {}; params: {params}; steps: {{ {steps} }} }};",
            input_type(&flow.input)
        );
    }
    out.push_str(
        "}\n\nexport interface Step<Outcome, Out> {\n  state: \"todo\" | \"running\" | \"waiting\" | \"done\" | \"skipped\" | \"failed\" | \"undoing\" | \"undone\";\n  outcome: Outcome | \"timeout\" | null;\n  out: Out | null;\n}\n\nexport const routes: Record<keyof Flows, readonly [method: string, path: string]> = {\n",
    );
    for (name, _, method, path) in &started {
        let _ = writeln!(out, "  {name}: [{method:?}, {path:?}],");
    }
    out.push_str("};\n");
    // One without members is written another way.
    ["Records", "Flows"].iter().fold(out, |out, name| {
        out.replace(&format!("interface {name} {{\n}}"), &format!("type {name} = Record<never, never>"))
    })
}

fn params(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter_map(|part| part.strip_prefix('{')?.strip_suffix('}'))
}

fn input_type(fields: &Fields) -> String {
    let written = fields.iter().filter(|(_, field)| !field.read_only);
    let fields: Vec<String> = written
        .map(|(name, field)| {
            let (mark, none) = if field.required { ("", "") } else { ("?", " | null") };
            format!("{name}{mark}: {}{none}", field.kind.typescript())
        })
        .collect();
    if fields.is_empty() { "Record<string, never>".to_owned() } else { format!("{{ {} }}", fields.join("; ")) }
}

fn object(fields: &Fields, input: bool, whole: bool) -> Value {
    let taken = fields.iter().filter(|(_, field)| !(input && field.read_only));
    let properties: Map<String, Value> =
        taken.clone().map(|(name, field)| (name.clone(), field.kind.schema())).collect();
    let required: Vec<&String> =
        taken.filter(|(_, field)| whole && field.required && !field.read_only).map(|(name, _)| name).collect();
    json!({"type": "object", "properties": properties, "required": required, "additionalProperties": !input})
}

fn answers(status: &str, what: &str, schema: Value) -> Value {
    let failed = json!({"description": "`error` says why", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Error"}}}});
    let content = if schema.is_null() { json!({}) } else { json!({"application/json": {"schema": schema}}) };
    json!({status: {"description": what, "content": content}, "default": failed})
}

fn operation(summary: &str, path: &str, input: Option<Value>, responses: Value) -> Value {
    let parameters: Vec<Value> = params(path)
        .map(|name| json!({"name": name, "in": "path", "required": true, "schema": {"type": "string"}}))
        .collect();
    let mut operation = json!({"summary": summary, "parameters": parameters, "responses": responses});
    if let Some(input) = input {
        operation["requestBody"] = json!({"required": true, "content": {"application/json": {"schema": input}}});
    }
    operation
}

fn named(name: &str) -> Value {
    json!({"$ref": format!("#/components/schemas/{name}")})
}

fn run(status: &str, what: &str) -> Value {
    answers(status, what, named("Run"))
}

fn record_paths(spec: &Spec, add: &mut impl FnMut(&str, &str, Value), schemas: &mut Map<String, Value>) {
    for (name, record) in &spec.records {
        let is = type_name(name);
        let mut whole = object(&record.fields, false, true);
        whole["properties"]["id"] = json!({"type": "string"});
        whole["properties"]["owner"] = json!({"type": "string"});
        schemas.insert(is.clone(), whole);
        let (all, one) = (format!("/{name}"), format!("/{name}/{{id}}"));
        let page = json!({"type": "object", "properties": {"items": {"type": "array", "items": named(&is)}, "next": {"type": ["string", "null"]}}});
        let mut list = operation(&format!("List {name}, newest first"), &all, None, answers("200", "a page", page));
        let query = |name: &str, kind: &str| json!({"name": name, "in": "query", "schema": {"type": kind}});
        let paged = [query("before", "string"), query("limit", "integer"), query("mine", "boolean")];
        let by = record
            .fields
            .iter()
            .filter(|(name, field)| field.kind.is_asked() && !paged.iter().any(|one| one["name"] == **name));
        let by = by.map(|(name, field)| json!({"name": name, "in": "query", "schema": field.kind.schema()}));
        list["parameters"] = Value::Array(paged.iter().cloned().chain(by).collect());
        add("get", &all, list);
        add("get", &one, operation(&format!("Read a {name}"), &one, None, answers("200", "the record", named(&is))));
        if record.crud.is_empty() {
            continue;
        }
        let made = answers("201", "the record", named(&is));
        add("post", &all, operation(&format!("Create a {name}"), &all, Some(object(&record.fields, true, true)), made));
        let changed = answers("200", "the record", named(&is));
        add(
            "patch",
            &one,
            operation(&format!("Change a {name}"), &one, Some(object(&record.fields, true, false)), changed),
        );
        add("delete", &one, operation(&format!("Delete a {name}"), &one, None, answers("204", "gone", Value::Null)));
    }
}

fn flow_paths(spec: &Spec, add: &mut impl FnMut(&str, &str, Value)) {
    for (name, flow) in &spec.flows {
        let Trigger::Http { method, path } = &flow.on else {
            continue;
        };
        let mut responses = run("200", "done");
        responses["202"] = json!({"description": "it goes on; watch the run", "content": {"application/json": {"schema": named("Run")}}});
        responses["422"] = json!({"description": "it failed, and nothing of it is left", "content": {"application/json": {"schema": named("Run")}}});
        let input = (!flow.input.is_empty()).then(|| object(&flow.input, true, true));
        let mut operation = operation(&format!("{name}, for: {}", flow.roles.join(", ")), path, input, responses);
        operation["operationId"] = json!(name);
        let key = json!({"name": "Idempotency-Key", "in": "header", "schema": {"type": "string"}});
        operation["parameters"].as_array_mut().into_iter().for_each(|all| all.push(key.clone()));
        add(method, path, operation);
    }
}

pub(super) fn openapi(spec: &Spec) -> Value {
    let mut paths = Map::new();
    let mut add = |method: &str, path: &str, operation: Value| {
        let entry = paths.entry(format!("/api{path}")).or_insert_with(|| json!({}));
        entry[method.to_lowercase()] = operation;
    };
    let credentials = json!({"type": "object", "required": ["email", "password"], "properties": {"email": {"type": "string"}, "password": {"type": "string"}, "device": {"type": ["string", "null"]}}});
    let mut open = |path: &str, summary: &str, status: &str| {
        let mut operation =
            operation(summary, path, Some(credentials.clone()), answers(status, "signed in", named("SignedIn")));
        operation["security"] = json!([]);
        add("post", path, operation);
    };
    open("/login", "Sign in", "200");
    if spec.signup {
        open("/signup", "Sign up", "201");
    }
    add(
        "post",
        "/logout",
        operation("Sign this device out", "/logout", None, answers("204", "signed out", Value::Null)),
    );
    add("get", "/me", operation("Who I am", "/me", None, answers("200", "the account", named("Account"))));
    add("get", "/runs/{id}", operation("How a run stands", "/runs/{id}", None, run("200", "the run")));
    let said = json!({"type": "object", "properties": {"outcome": {"type": "string"}, "data": {}}});
    let answer =
        operation("Answer a step that asks a person", "/runs/{id}/{step}", Some(said), run("200", "the run after"));
    add("post", "/runs/{id}/{step}", answer);
    let mut schemas = Map::new();
    record_paths(spec, &mut add, &mut schemas);
    flow_paths(spec, &mut add);
    let text = json!({"type": "string"});
    let account = json!({"type": "object", "properties": {"id": text, "email": text, "role": {"enum": spec.roles}, "blocked": {"type": "boolean"}}});
    schemas.insert(
        "SignedIn".to_owned(),
        json!({"type": "object", "properties": {"token": text, "device": text, "account": account}}),
    );
    schemas.insert("Account".to_owned(), account);
    schemas.insert("Error".to_owned(), json!({"type": "object", "properties": {"error": text}}));
    let step =
        json!({"type": "object", "properties": {"state": text, "outcome": {"type": ["string", "null"]}, "out": {}}});
    schemas.insert(
        "Run".to_owned(),
        json!({"type": "object", "properties": {
            "id": text, "flow": text, "about": text, "error": {"type": ["string", "null"]},
            "state": {"enum": ["running", "waiting", "done", "undoing", "failed"]},
            "steps": {"type": "object", "additionalProperties": step}
        }}),
    );
    json!({
        "openapi": "3.1.0",
        "info": {"title": spec.name, "version": "1"},
        "paths": paths,
        "components": {"schemas": schemas, "securitySchemes": {"token": {"type": "http", "scheme": "bearer"}}},
        "security": [{"token": []}],
    })
}
