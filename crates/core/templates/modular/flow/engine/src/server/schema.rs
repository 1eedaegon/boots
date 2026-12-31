//! Generates the TypeScript types and the OpenAPI document from `app.yaml`.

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
    let mut out = String::from("// Generated from app.yaml by `boots check` and `boots dev`; do not edit.\n");
    let roles = spec.roles.iter().map(|role| format!("{role:?}")).collect::<Vec<_>>().join(" | ");
    let _ = writeln!(out, "\nexport type Role = {roles};");
    if !spec.grades.is_empty() {
        let grades = spec.grades.iter().map(|grade| format!("{grade:?}")).collect::<Vec<_>>().join(" | ");
        let _ = writeln!(out, "\nexport type Grade = {grades};");
    }
    for (name, record) in &spec.records {
        let _ = writeln!(out, "\nexport interface {} {{\n  id: string;\n  owner: string;", type_name(name));
        for (field, kind) in &record.fields {
            // A field written only by handlers may still be missing.
            let sure = kind.required && !kind.read_only;
            let _ = writeln!(out, "  {field}{}: {};", if sure { "" } else { "?" }, kind.kind.typescript());
        }
        out.push_str("}\n");
    }
    out.push_str("\n/** Each record, and the fields a client can write. */\nexport interface Records {\n");
    for (name, record) in &spec.records {
        let input = if record.crud.is_empty() { "never".to_owned() } else { input_type(&record.fields) };
        let _ = writeln!(out, "  {name}: {{ is: {}; input: {input} }};", type_name(name));
    }
    out.push_str("}\n\n/** Each flow started over HTTP: its input, route parameters and visible step outputs. */\nexport interface Flows {\n");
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
    // A type without fields has a different syntax.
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

/// Adds `operation`. If it is `of_org`, adds it with the `x-org` header and with the organization
/// in the path.
fn add_for(add: &mut impl FnMut(&str, &str, Value), of_org: bool, method: &str, path: &str, mut operation: Value) {
    if !of_org {
        return add(method, path, operation);
    }
    let mut named = operation.clone();
    let place =
        |kind: &str, name: &str| json!({"name": name, "in": kind, "required": true, "schema": {"type": "string"}});
    let put = |operation: &mut Value, place: Value| {
        operation["parameters"].as_array_mut().into_iter().for_each(|all| all.insert(0, place.clone()));
    };
    put(&mut operation, place("header", "x-org"));
    put(&mut named, place("path", "org"));
    if let Some(id) = operation["operationId"].as_str() {
        named["operationId"] = json!(format!("{id}_in_org"));
    }
    add(method, path, operation);
    add(method, &format!("/orgs/{{org}}{path}"), named);
}

fn org_paths(add: &mut impl FnMut(&str, &str, Value), spec: &Spec, schemas: &mut Map<String, Value>) {
    let text = json!({"type": "string"});
    let grade = json!({"enum": spec.grades});
    let of = |fields: Value| json!({"type": "object", "properties": fields});
    let needs =
        |name: &str, schema: &Value| json!({"type": "object", "required": [name], "properties": {name: schema}});
    let count = json!({"type": "object", "additionalProperties": {"type": "integer"}});
    // Record names cannot contain `_` here, so there is no collision. An admin has the grade
    // `admin` in every organization.
    schemas.insert("Org".to_owned(), of(json!({"id": text, "name": text, "grade": text, "provider": {"enum": ["required", "offered", null], "description": "whether the organization has its own sign-in provider"}, "members": count, "grades": {"type": "array", "items": text}})));
    schemas.insert(
        "Org_Member".to_owned(),
        of(json!({"id": text, "email": {"type": ["string", "null"]}, "grade": grade})),
    );
    schemas.insert(
        "Org_Invite".to_owned(),
        of(json!({"id": text, "grade": grade, "until": {"type": "integer"}, "email": {"type": ["string", "null"]}, "code": text})),
    );
    let maybe = json!({"type": ["string", "null"]});
    schemas.insert(
        "Org_Provider".to_owned(),
        of(json!({"issuer": maybe, "client_id": maybe, "grade": maybe, "enforced": {"type": "boolean"}, "redirect_uri": maybe, "link": maybe})),
    );
    let connection = json!({"type": "object", "required": ["issuer", "client_id", "grade"], "properties": {
        "issuer": text, "client_id": text,
        "client_secret": {"type": "string", "description": "if missing, the existing one is kept"},
        "grade": {"enum": spec.grades, "description": "the grade after the first sign-in"},
        "enforced": {"type": "boolean", "description": "whether members can only sign in with this provider"},
    }});
    let page = |name: &str| {
        of(json!({"items": {"type": "array", "items": named(name)}, "next": {"type": ["string", "null"]}}))
    };
    let (name, graded, code) = (needs("name", &text), needs("grade", &grade), needs("code", &text));
    let (org, members, invites) = ("/orgs/{org}", "/orgs/{org}/members", "/orgs/{org}/invites");
    let (member, invite) = ("/orgs/{org}/members/{id}", "/orgs/{org}/invites/{id}");
    let provider = "/orgs/{org}/provider";
    let mut invited = graded.clone();
    invited["properties"]["email"] = json!({"type": "string", "description": "the address to mail it to"});
    let all = [
        ("get", "/orgs", "List my organizations", None, "200", page("Org")),
        ("post", "/orgs", "Make an organization", Some(&name), "201", named("Org")),
        ("get", org, "Read an organization", None, "200", named("Org")),
        ("patch", org, "Rename an organization", Some(&name), "200", named("Org")),
        ("get", members, "List its members", None, "200", page("Org_Member")),
        ("patch", member, "Change the grade of a member", Some(&graded), "200", named("Org_Member")),
        ("delete", member, "Remove a member, or leave", None, "204", Value::Null),
        ("get", invites, "List its invitations", None, "200", page("Org_Invite")),
        (
            "post",
            invites,
            "Create an invitation; its `code` is returned once",
            Some(&invited),
            "201",
            named("Org_Invite"),
        ),
        ("delete", invite, "Revoke an invitation", None, "204", Value::Null),
        ("get", provider, "Read its provider", None, "200", named("Org_Provider")),
        ("put", provider, "Set the sign-in provider for members", Some(&connection), "200", named("Org_Provider")),
        ("delete", provider, "Remove its provider", None, "204", Value::Null),
        ("post", "/join", "Join with an invitation code", Some(&code), "201", named("Org")),
    ];
    for (method, path, summary, input, status, schema) in all {
        let input: Option<&Value> = input;
        add(method, path, operation(summary, path, input.cloned(), answers(status, "done", schema)));
    }
}

fn key_paths(add: &mut impl FnMut(&str, &str, Value), spec: &Spec, schemas: &mut Map<String, Value>) {
    let (text, when) = (json!({"type": "string"}), json!({"type": ["integer", "null"]}));
    let fields = json!({"id": text, "name": text, "grade": text, "by": text, "until": when, "used": when, "key": text});
    schemas.insert("ApiKey".to_owned(), json!({"type": "object", "properties": fields}));
    let mut new =
        json!({"type": "object", "required": ["name"], "properties": {"name": text, "days": {"type": "integer"}}});
    let mut all = "/api-keys";
    if !spec.grades.is_empty() {
        all = "/orgs/{org}/api-keys";
        new["properties"]["grade"] = json!({"enum": spec.grades});
        new["required"] = json!(["name", "grade"]);
    }
    let one = format!("{all}/{{id}}");
    let page = json!({"type": "object", "properties": {"items": {"type": "array", "items": named("ApiKey")}, "next": {"type": ["string", "null"]}}});
    add("get", all, operation("List API keys", all, None, answers("200", "a page", page)));
    let made = answers("201", "the key, returned once as `key`", named("ApiKey"));
    add("post", all, operation("Create an API key", all, Some(new), made));
    add("delete", &one, operation("Revoke an API key", &one, None, answers("204", "gone", Value::Null)));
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
        let mut paged = vec![query("before", "string"), query("limit", "integer")];
        if !record.of_org {
            paged.push(query("mine", "boolean"));
        }
        let by = record
            .fields
            .iter()
            .filter(|(name, field)| field.kind.is_asked() && !paged.iter().any(|one| one["name"] == **name));
        let by = by.map(|(name, field)| json!({"name": name, "in": "query", "schema": field.kind.schema()}));
        list["parameters"] = Value::Array(paged.iter().cloned().chain(by).collect());
        add_for(add, record.of_org, "get", &all, list);
        add_for(
            add,
            record.of_org,
            "get",
            &one,
            operation(&format!("Read a {name}"), &one, None, answers("200", "the record", named(&is))),
        );
        if record.crud.is_empty() {
            continue;
        }
        let made = answers("201", "the record", named(&is));
        add_for(
            add,
            record.of_org,
            "post",
            &all,
            operation(&format!("Create a {name}"), &all, Some(object(&record.fields, true, true)), made),
        );
        let changed = answers("200", "the record", named(&is));
        add_for(
            add,
            record.of_org,
            "patch",
            &one,
            operation(&format!("Change a {name}"), &one, Some(object(&record.fields, true, false)), changed),
        );
        add_for(
            add,
            record.of_org,
            "delete",
            &one,
            operation(&format!("Delete a {name}"), &one, None, answers("204", "gone", Value::Null)),
        );
    }
}

fn flow_paths(spec: &Spec, add: &mut impl FnMut(&str, &str, Value)) {
    for (name, flow) in &spec.flows {
        let Trigger::Http { method, path } = &flow.on else {
            continue;
        };
        let mut responses = run("200", "done");
        responses["202"] = json!({"description": "still running; watch the run", "content": {"application/json": {"schema": named("Run")}}});
        responses["422"] = json!({"description": "it failed, and its steps were undone", "content": {"application/json": {"schema": named("Run")}}});
        let input = (!flow.input.is_empty()).then(|| object(&flow.input, true, true));
        let mut operation = operation(&format!("{name}, for: {}", flow.roles.join(", ")), path, input, responses);
        operation["operationId"] = json!(name);
        let key = json!({"name": "Idempotency-Key", "in": "header", "schema": {"type": "string"}});
        operation["parameters"].as_array_mut().into_iter().for_each(|all| all.push(key.clone()));
        add_for(add, flow.of_org, method, path, operation);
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
    let of = |names: &[&str]| {
        let fields: Map<String, Value> =
            names.iter().map(|name| ((*name).to_owned(), json!({"type": "string"}))).collect();
        json!({"type": "object", "required": names, "properties": fields})
    };
    let page = json!({"type": "object", "required": ["url", "secret"], "properties": {
        "url": {"type": "string", "description": "the sign-in page of the provider"},
        "secret": {"type": "string", "description": "keep it, and send it with the token from the redirect"},
    }});
    let offered =
        json!({"type": "object", "properties": {"items": {"type": "array", "items": of(&["name", "label"])}}});
    let from = json!({"type": "object", "properties": {"app": {"type": "boolean", "description": "true for a desktop or mobile app"}}});
    for (method, path, summary, input, answers) in [
        ("get", "/sso", "List the sign-in providers", None, answers("200", "the providers", offered)),
        (
            "post",
            "/sso/{provider}",
            "Start a sign-in with a provider",
            Some(from),
            answers("200", "the address to open", page),
        ),
        (
            "post",
            "/sso",
            "Sign in with the token from the redirect",
            Some(of(&["token", "secret"])),
            answers("200", "signed in", named("SignedIn")),
        ),
    ] {
        let mut operation = operation(summary, path, input, answers);
        operation["security"] = json!([]);
        add(method, path, operation);
    }
    let mailed = "the link will be sent; for /password/forgot, only if the email has an account";
    for (path, summary, input, answer, signed_in) in [
        (
            "/password/forgot",
            "Mail a link that sets a new password",
            Some(of(&["email"])),
            answers("204", mailed, Value::Null),
            false,
        ),
        (
            "/password/reset",
            "Set a new password with the token of that link",
            Some(of(&["token", "password"])),
            answers("200", "signed in", named("SignedIn")),
            false,
        ),
        (
            "/password",
            "Change my password",
            Some(of(&["old", "new"])),
            answers("200", "signed in", named("SignedIn")),
            true,
        ),
        ("/me/confirm/send", "Mail a link that confirms my address", None, answers("204", mailed, Value::Null), true),
        (
            "/me/confirm",
            "Confirm my address with the token of that link",
            Some(of(&["token"])),
            answers("200", "the account", named("Account")),
            true,
        ),
    ] {
        let mut operation = operation(summary, path, input, answer);
        if !signed_in {
            operation["security"] = json!([]);
        }
        add("post", path, operation);
    }
    add(
        "post",
        "/logout",
        operation("End the session of this device", "/logout", None, answers("204", "signed out", Value::Null)),
    );
    add("get", "/me", operation("Who I am", "/me", None, answers("200", "the account", named("Account"))));
    add("get", "/runs/{id}", operation("The state of a run", "/runs/{id}", None, run("200", "the run")));
    let said = json!({"type": "object", "properties": {"outcome": {"type": "string"}, "data": {}}});
    let answer = operation("Answer an `ask` step", "/runs/{id}/{step}", Some(said), run("200", "the run after"));
    add("post", "/runs/{id}/{step}", answer);
    let mut schemas = Map::new();
    record_paths(spec, &mut add, &mut schemas);
    flow_paths(spec, &mut add);
    key_paths(&mut add, spec, &mut schemas);
    if !spec.grades.is_empty() {
        org_paths(&mut add, spec, &mut schemas);
    }
    let text = json!({"type": "string"});
    let account = json!({"type": "object", "properties": {"id": text, "email": text, "role": {"enum": spec.roles}, "blocked": {"type": "boolean"}, "confirmed": {"type": "boolean"}, "via": {"type": ["string", "null"], "description": "the organization whose provider signed them in"}}});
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
        "components": {"schemas": schemas, "securitySchemes": {"token": {"type": "http", "scheme": "bearer", "description": "a token of /login, or an API key"}}},
        "security": [{"token": []}],
    })
}
