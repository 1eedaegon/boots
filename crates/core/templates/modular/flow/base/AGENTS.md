# {{project_name}}

One backend and one UI, shipped as web, desktop and mobile apps. Write only these:

| File | What it holds |
|---|---|
| `crates/core/app.yaml` | records, roles, flows: the whole API |
| `crates/core/src/lib.rs` | a handler for each `do` and `call` step |
| `tests/tests/app.rs` | tests, in memory |
| `apps/client/web/src/App.tsx` | the UI of all three apps |

Routes, sign-in, storage, retries, OpenAPI, TypeScript types and the API client follow
from these. Do not read or change `crates/flow`, `api.ts`, `SignIn.tsx`, `Orgs.tsx`, `OrgProvider.tsx`, `Keys.tsx` or `schema.ts`: this page says all
there is to know. Run `boots check` after each change; it prints only what is wrong.

## app.yaml

```yaml
name: shop
roles: [customer, clerk]        # the first is given at sign-up; `admin` always exists and may do everything,
                                # also start any flow and answer any `ask`
signup: open                    # or closed: only an admin opens accounts
records:
  item:
    fields: { name: text(80)!, price: int(0..)!, stock: int(0..)! }
    crud: clerk                 # role(s) that create, change and delete their own over HTTP; none if left out
    read: all                   # who sees everyone's: all, or role(s); only their own if left out
  order:                        # no crud: only handlers write it
    fields: { item: text!, count: int!, state: reserved|paid|cancelled ro }
flows:
  buy:
    on: POST /buy               # or an event `order.created|updated|deleted`, or `every 10m`
    as: customer                # role(s) that may start it
    input: { item: text!, count: int(1..100)! }
    steps:                      # run in order of `after`; without it, at once
      reserve: { undo: true }                                  # do: reads and writes records
      pay: { after: reserve, call: true, undo: true, shows: [url] }  # call: the outside world
      paid: { after: pay, wait: payment.done, of: pay.payment, timeout: 1h, then: [ok, declined] }
      ship: { after: paid.ok }
      stop: { after: [paid.declined, paid.timeout], any: true }
  refund:
    on: POST /order/{id}/refund
    as: customer
    about: order                # needed with {id}: one of their own; `any order`: one they may read
    steps:
      check: { undo: true }                                    # refuses unless it is paid; marks it `refunding`
      review: { after: check, ask: clerk, then: [approve, reject] }  # a person of that role, never who started it;
      give: { after: review.approve }                          # `ask: starter` asks who did
      keep: { after: review.reject }
```

- Runs, keys and events are kept for good, unless `app.yaml` says how long:

  ```yaml
  keep:
    runs: 90d       # from when they ended; those that go on or wait stay
    keys: 30d       # what stops something from being done twice: Idempotency-Key, processed signals and webhooks, single records of usage
    events: 730d    # `GET /api/events` and the `/history` of records
  ```

  `keys` is 7 days or more, since a provider may send a webhook again for days. The same key after that is a new request. If the run is
  gone and the key is not, the request answers 410. A run of `every 7d` stays until its next time, whatever `runs` says. The sweep removes up to 1,000 of each
  a second for each server. PostgreSQL uses the space again but does not give it back to the disk. Records are never removed, nor hourly sums of usage.
- What grows without end, such as the messages of a conversation, is a record each with the id of what it belongs to
  (`message: { fields: { conversation: text!, ... } }`), not a `list` in one record: each change keeps a copy.
- Types: `text`, `text(80)`, `int`, `int(1..)`, `int(1..100)`, `num`, `bool`, `list`, `map`, `any`, `a|b|c`. `!` required, ` ro` only handlers write it.
  Every record also has `id` and `owner`. Money is `int`, in the smallest unit.
- `after: step` needs it done; `after: step.outcome` needs that outcome; a list needs all, `any: true` one of them.
  A step nothing leads to is skipped.
- `do` steps that follow each other commit together or not at all. If a step fails, the run fails and each
  finished step with `undo: true` is undone, the last first.
- `call` steps cannot write; they hand on a value for a `do` step after. They are tried again (`retry: 3`,
  `timeout: 60s`) with the same `cx.key()`; after a crash another server does so within seconds, however long the timeout.
  Work that blocks its thread goes in `tokio::task::spawn_blocking`.
- `wait` needs `of: step.field`, the reference the signal comes with. It is one made for this run (the id a
  provider gave), never one from the input. A wait that times out with no `.timeout` step fails the run; a signal after
  that tells `run.late` with `{flow, step, ref, told: {outcome, data}}`, so start a flow `on: run.late` to give money back, also after the run itself was removed.
- A flow may be started many times for one record, at once too: have its first `do` step check the state and change it.
- `shows` names the output fields a client may see.

## Organizations

For an app whose customers are companies or teams. Without `orgs` there are none.

```yaml
orgs: [owner, member, viewer]     # grades within an organization; whoever makes one has the first, which manages members
records:
  project:
    of: org                       # belongs to the organization, not to an account: `owner` is the id of the organization
    fields: { name: text! }
    crud: [owner, member]         # grades, not roles; these also read
    read: all                     # every member; or grades. With neither `crud` nor `read`, only handlers get at it
flows:
  archive:
    on: POST /project/{id}/archive   # or an event: `project.created`, `org.joined`
    of: org                       # needed if it is about a record `of: org` or on an event of one
    as: [owner, member]           # grades; so is the one that a step asks (`ask: owner`)
    about: project
    steps: { mark: }
```

- Requests for what is `of: org` name the organization: `x-org: <id>` or `/api/orgs/<id>/project`. Without one the answer is
  400. What is of another organization, or of one the caller is not in, is 404. Membership is read at each request.
- In a flow `of: org`, `cx.org()` is the organization and `cx.grade()` the grade of who started it. `cx.get`, `cx.mine`,
  `cx.list(record, None, n)`, `cx.find` and `cx.put` get only at records of that organization, and a new one belongs to it.
- Ids are shared by all organizations. Put `cx.org()` in one that is not chance: `format!("{}-2027-01", cx.org())`.
- A flow without `of: org`, such as one that runs `every 1h`, gets at the records of all organizations. It can change them
  but not make new ones: `cx.tell("project.due", id, data)` starts a flow `of: org` in the organization of that record.
- A run is seen by who started it and by those it asks, as long as they are members.
- Members join with a code that holds once and for 7 days: `POST /api/orgs/{org}/invites {"grade": "member"}`, then
  `POST /api/join {"code": "..."}`. A code stops when whoever made it may not invite any more. The last member of the first grade cannot leave or be given another.
- `admin` gets at every organization; only an admin may leave out `x-org`, to list or read records of all.
- Adding `of: org` to a record there already is does not move what is kept: that still belongs to accounts.
- UI: put `<Orgs />` (from `./Orgs`) in `App.tsx` to choose, make, join and manage. `useOrg()` is the id of the one chosen,
  which every request is for, or null. `api.orgs` has the calls.
- Tests: `let ann = tester.org().await` is someone new with a new organization, `tester.member(&ann, "viewer").await` someone
  new in it. `ann.org()` is its id, and `bob.within(id)` the same person asking for another.

## Handlers

`.on("<flow>.<step>", handler)`, and `.on("<flow>.<step>.undo", handler)` if it has `undo`.

```rust
async fn buy_reserve(cx: Cx) -> Result {
    let input: Buy = cx.input()?;                       // the body, or the record of an event
    let mut item: Item = cx.get("item", &input.item).await?.ok_or_else(|| refuse("no such item"))?;
    if item.stock < input.count { return Err(refuse("out of stock")); }  // ends the run; the caller is told
    item.stock -= input.count;
    cx.put("item", &input.item, &item).await?;          // replaces the record
    cx.put("order", cx.id(), Order { state: "reserved".into(), .. }).await?;
    Ok(Reply::out(json!({"total": 1200})))              // or Reply::done(), Reply::to("ok"), Reply::to("ok").with(..)
}
```

- `cx.id()`: the `{id}` of the route, the record of the event, or else a new id for the record the flow makes.
- `cx.by()`, `cx.role()`: who started it. `cx.param("name")`: another `{name}` of the route.
- `cx.get(record, id)` reads anyone's; use `cx.mine(record, id)` for an id that came in the input.
- `cx.list(record, Some(owner), limit)`, `cx.find(record, json!({"conversation": id}), limit)` (anyone's): newest first.
  They do not guard against changes meanwhile, so keep totals and limits in a record of their own and `get` that.
- `cx.from::<T>("step")`, `cx.outcome("step")`: what an earlier step gave.
- `cx.key()`: the idempotency key to send with an outside call; an undo has its own. `cx.emit(value)`: streams to the UI.
- `cx.tell("order.shipped", id, data)`: an event of your own. `cx.delete(record, id)`. `cx.now()` in ms.
- `cx.email(account)`: the email of `cx.by()` or of an `owner`, if there is one.
- `?` works on any error, and `Err(broken("why"))` is one of your own: it is logged, and the caller sees "something went
  wrong".
- Structs read from records may leave out fields, but `put` replaces everything: use a struct with all of them.

Settings of your own (keys, addresses): read them in `crates/server/api/src/main.rs` and hand them to `app(...)`.
For outside calls run `cargo add reqwest -p {{project_name}}-core --no-default-features -F rustls,json`.

Mail is sent from a `call` step: `cx.send(Mail::new(&to, "Your receipt", text)).await?`, with `.html(html)` for an HTML version
(escape what users wrote). It goes over SMTP as `SMTP_URL` and `MAIL_FROM` say. `boots dev` prints it
unless `SMTP_URL` is set; a deployed server without it fails the step. For a service with an API of its own: `App::new(..).mailer(|mail: Mail| async move {...})`, with
`mail.key` as the idempotency key. In tests nothing is sent: `tester.mails("ann@example.com")` returns what would have been.

Webhooks end a `wait`; the signature is checked with the secret in that environment variable:

```rust
.hook("stripe", Signed::Stripe("STRIPE_WEBHOOK_SECRET"), |event: Value| {   // POST /api/hooks/stripe
    let id = event["data"]["object"]["id"].as_str()?;
    (event["type"] == "payment_intent.succeeded").then(|| Signal::new("payment.done", id).to("ok"))
})
```

A `Signal` ends one `wait`, once per reference. For what changes again and again, such as a subscription, return a
`WebhookEvent`: it starts every flow that is `on` its name, with `cx.id()` the id given and `cx.input()` the data.

```rust
.hook("stripe", Signed::Stripe("STRIPE_WEBHOOK_SECRET"), |event: Value| {
    let sub = &event["data"]["object"];
    event["type"].as_str()?.starts_with("customer.subscription.").then_some(())?;
    Some(WebhookEvent::new("subscription.changed", sub["id"].as_str()?)     // flow: on: subscription.changed
        .once(event["id"].as_str()?)                                        // repeated deliveries are ignored
        .with(json!({"status": sub["status"], "created": event["created"]})))
})
```

Webhooks can arrive out of order. Keep `created` in the record and skip older events, or fetch the current state in a `call`
step. A hook that returns both types converts each with `.into()`. In tests: `tester.webhook("stripe", event)`.

Also `Signed::Paddle` and `Signed::Standard` (Standard Webhooks). An admin may send
`POST /api/signals {"name": "payment.done", "ref": "...", "outcome": "ok"}` by hand.

## Tests

The engine's own tests cover the promises made here (all or nothing, many at once, the same key once, retries, undoing, a
server that is killed and what others take up, signatures, sign-in), over memory and PostgreSQL. Test your own rules, not these.

```rust
let tester = Tester::new(app());
let (ann, clerk) = (tester.customer().await, tester.someone("clerk").await);   // or tester.admin()
let run = ann.post("/buy", json!({"item": id, "count": 1})).await;             // also get, patch, delete
assert_eq!((run.status, run.state(), run.error()), (202, "waiting", ""));      // 200 done, 202 goes on, 422 failed
tester.signal(Signal::new("payment.done", "pay_1").to("ok")).await;
tester.later("1h").await;                                                      // timeouts and `every`
assert_eq!(ann.get(&format!("/order/{}", run.about())).await.body["state"], "paid");
```

## UI

```tsx
const account = useAccount()                                  // {id, email, role} or null
const { items, loaded, error } = useRecords('item')           // read again after every write here; also
                                                              // {mine, limit, where: {field: value}, every: 2000}:
                                                              // every so many ms, to see what others change
const { data } = useQuery(() => api.get('order', id), [id])
await api.create('item', { name, price, stock })              // update(record, id, changes), remove(record, id)
const buy = useFlow('buy')                                    // one per button or form
buy.start({ item, count }, {})                                // the last is the route's {id: ...}
// live: buy.busy, buy.error, buy.run?.state, buy.run?.steps.pay.out?.url, buy.sent.<step> (what it emitted; a new try begins anew)
await openPage(url)                                           // a page outside, such as one to pay at
const { data: tasks } = useQuery(api.tasks, [])               // who an `ask` asks: api.answer(task, 'approve')
```

Record types come from `./schema` (`import type { Item } from './schema'`). `app.css` styles plain elements;
add `.card`, `.quiet` and `button.link`.

## Accounts

Who signs up gets the first role. `APP_ADMIN` makes the first admin, who opens and changes the others, from the UI with
`api.accounts.list()`, `.open({ email, password, role })`, `.change(id, { role, password, blocked })`, or at `GET`, `POST`
`/api/accounts` and `PATCH /api/accounts/{id}`. `role` is `admin` or one of `roles`.

With mail set up (`SMTP_URL`, `MAIL_FROM`, `APP_URL`), the app sends links on its own:

- *New password*: `<SignIn />` has it; `api.forgotPassword(email)`, `api.resetPassword(token, password)`. The answer is the same
  whether or not the email has an account. A link holds for an hour, works once and signs out everywhere.
- *Confirm the address*: sent at sign-up and by `api.sendConfirm()`. It works for whoever is signed in to that account, for a
  day. `account.confirmed` tells. Making or joining an organization takes it, if the app sends mail or offers a provider to
  sign in with; nothing else does unless you ask for it. An address of an account that is not confirmed may belong to
  someone else, so do not give access by it.
- *Invitation*: `api.orgs.invite(org, grade, email)`, or `email` in `POST /api/orgs/{org}/invites`.
- An address gets at most 3 of a kind in an hour, of invitations 3 per organization and 20 in a day; an account mails at most
  50 invitations in a day.
- A new password by mail also confirms the address. If it was not confirmed before, whoever signed up may be someone else, so
  the API keys and invitations of the account end as well. That goes for accounts from before the app sent mail, too. If it is
  in organizations from that time, it stays there: tell the person to look at who else is a member.
- Words of your own: `App::new(..).letters(|to, letter, link| match letter { Letter::Reset => Mail::new(to, "...", format!("{link}")), .. })`.
- Tests: `tester.link("ann@example.com", "reset")` is the token of the newest link, also of `"confirm"` and `"invite"`.

## Signing in with a provider

`Sso::google()` in `app()` offers Google once `SSO_GOOGLE_ID`, `SSO_GOOGLE_SECRET` and `APP_URL` are set. Any other provider of
OpenID Connect: `.sso(Sso::new("okta", "Okta", "https://example.okta.com"))`, with `SSO_OKTA_ID` and `SSO_OKTA_SECRET`. The redirect
URI to enter there is `<APP_URL>/api/sso/<name>/callback`. `<SignIn />` shows a button for each.

- The account is the one that signed in this way before, else the one with that email, else a new one (none if `signup: closed`).
- The provider has to say that the email is verified. Microsoft Entra does not say so by default, and is refused then.
- If the account with that email was not confirmed, its password, sessions and API keys end: someone else may have signed up with it.
- A provider can sign in as whoever it says an email belongs to, so offer only those you trust with all accounts. An admin's
  account is the exception: it is not found by its email.
- Blocking someone at the provider does not end their session here, which holds for 30 days. Block the account too.
- Put a limit on requests per address in front of the server: anyone can begin a sign-in, and each has the provider asked.
- The desktop and mobile apps sign in through the browser, which leads back by `app_link`: a scheme, which `tauri.conf.json` has too.
  macOS opens the app that way only when it is installed in `/Applications`, not under `boots dev --desktop`.
- Another app on the device can register the same scheme and, if someone signs in from there, get their session. For mobile
  apps, use an address before you release: `.app_link("https://example.com/open")`, with
  `"mobile": [{ "host": "example.com", "pathPrefix": ["/open"], "appLink": true }]` in `tauri.conf.json` and the files at that domain
  that name the app (<https://v2.tauri.app/plugin/deep-linking/>). Desktop systems have nothing like it.
- An app made by an older `boots` needs the plugins `deep-link` and `single-instance` in `src-tauri` for it; a new app shows how.
- Tests: `tester.sso("ann@example.com")` is whoever signs in with a provider that vouches for this email.

### The provider of an organization

With `orgs` and `APP_URL`, who manages an organization can have its members sign in with its own provider of OpenID Connect, in
`<Orgs />` or with `PUT /api/orgs/{org}/provider {"issuer", "client_id", "client_secret", "grade", "enforced"}`. `GET` also gives the
`redirect_uri` to enter at the provider and the `link` at which members begin.

- Such a session holds for a day and for that organization alone. The rest answers 403: records that are not `of: org`, other
  organizations, the password. `account.via` in the UI is that organization, and `caller.role` is empty.
- The first time, everyone gets a new account of its own for it, with `grade`, also who is a member already. No account of before is
  linked, since whoever runs the provider could then sign in to it. The email that the provider names is not confirmed: it leads to
  no account, and `cx.email` gives none.
- `enforced: true`: a session by password or another provider gets 403 at the organization. It is set in a session by the
  provider, of a member with the first grade: sign in with it, have the new account given that grade, and set it there. An `admin`
  still gets in and can remove the provider with `DELETE`. API keys that members made before go on: revoke those you do not want.
- A new secret ends the sessions by the provider and can only be set with `enforced: false`: sign in again, then enforce again. API
  keys and invitations made by whom the provider let in hold until the organization leaves the provider.
- Who is put out of the organization and still has access at the provider joins again. End it there first.
- The provider has to be on the public internet, except if `APP_URL` is `http://localhost`. The secret is kept encrypted with
  `APP_TOKEN_KEY`; after another key, it has to be entered again.

## API keys

For programs that call the API, sent as `Authorization: Bearer boots_key_...`. With `orgs`, a member of the first grade makes
one for the organization at `POST /api/orgs/{org}/api-keys {"name", "grade", "days"}`; without, everyone makes their own at
`POST /api/api-keys {"name", "days"}`, with the role they have. The key is told once and only a hash is kept. `GET` lists them,
`DELETE .../{id}` revokes one. UI: `<Keys grades={["owner", "member"]} />` from `./Keys`, without `grades` if there are no `orgs`.

- A key gets at records, flows and the runs it started. It is refused with 403 at accounts, passwords, members, keys, tasks,
  and at answering an `ask`. None can be an admin's.
- It is refused from the moment it is revoked or runs out, or whoever made it leaves the organization, may not manage it any more,
  is blocked or gets another role: they may still have a copy. It does not work again if that is undone; make a new one.
  Runs it started before go on.
- A new password does not end keys, except the first by mail for an address that was not confirmed (see "Accounts"). If someone else had the account, look through its keys and revoke them.
- In the events, `by` is `key:<id>`. In a flow, `cx.by()` is who made it and `cx.api_key()` its id. For an `ask` of a role or
  grade, who made it does not count as someone else; an `ask: starter` is theirs to answer.
- Tests: `ann.with_key(made.body["key"].as_str().unwrap())`.

## Usage

What is counted often, such as the tokens of a model, is recorded beside the flows: a total in one record would make all requests of
an organization wait for each other. Records that come at the same time are written together.

```rust
cx.record("tokens", 1200).await?;                          // in a `call` step, once for each metric; a retry counts once
let left = cx.within(100_000, "tokens", since).await?;     // ends the run if nothing is left
server.record(Usage::new(&org, "tokens", 1200, &request_id)).await?;   // in a route of your own
server.within(100_000, &org, "tokens", since).await?;                  // or 402
```

- It counts for the organization of the run, or for whoever started it; in a flow that runs `every` so often, use `server.record`. `since` is in milliseconds, such as when the period began, and
  counts from the start of its hour.
- The same key of the same owner counts once. With PostgreSQL it is kept after `Ok`, also if the server is killed then. After an error it may be kept
  or not: record it again with the same key.
- `used` is exact for what was recorded before. `within` is not a reservation: requests at the same moment do not see each other, and
  a request may use more than was left. For a limit that must not be passed, keep the balance in a record and change it in a flow.
- What comes late, with `.at(ms)`, counts for its hour. The sweep adds records up by the hour, at most 100,000 at a time.
- To bill it: `cx.usage_since(cursor, limit)` gives the hours that changed. `crates/flow/tests/common/billing.rs` and `usage.yaml` send
  each difference to a Stripe meter once. It tries for 35 days, the oldest
  usage that Stripe takes. A `bill` run that failed is usage that was not billed. Stripe knows a repeated `identifier` for 24 hours only.
- To measure it on your database: `DATABASE_URL=... cargo run --release -p flow --example usage --features load`.
- Tests: `tester.record(Usage::new(org, "tokens", 5, "key"))`, `tester.used(org, "tokens", 0)`.

## Logs and metrics

- A request is logged by its route, status and time, never with its path, query, headers or body. What handlers log and what goes wrong
  in a step has `run`, `flow`, `step` and `org`, and the id of the request that led to it. The answer has that id as `x-request-id`; one that a proxy sent is kept.
- In a handler: `use flow::tracing;`, then `tracing::info!(count, "sent")`. The text of an error is logged as well, also of one passed on with `?`.
  Put no passwords, tokens or personal data in either. A `reqwest` error contains the URL: use `.without_url()` if that has a secret.
- `METRICS_ADDRESS=127.0.0.1:9090` serves `/metrics`: `flow_requests_total`, `flow_request_seconds`, `flow_runs_total` (`done`, `failed`),
  `flow_retries_total`, `flow_races_total`, `flow_runs_overdue`, `flow_database_up`. It is not among the routes of the app.
- An app with a route `/ready` of its own keeps it in place of that of the engine.
- Traces go to an OpenTelemetry collector if `crates/server/api/Cargo.toml` has `flow = { ..., features = ["server", "otel"] }` and
  `OTEL_EXPORTER_OTLP_ENDPOINT` is set.

## Not included

Deleting an organization, file upload, push messages, full-text search. For axum routes of your own,
`flow::main_with(app(), |server| Router::new()...)` in `crates/server/api/src/main.rs`. Anyone may call them: start each
with `let caller = server.caller(&headers).await?` (`caller.account`, `caller.role`, and `caller.member` with `org` and `grade` if `x-org` names one) unless it is public.
`server.caller` refuses API keys; `server.caller_or_key` takes them too, with the id in `caller.key`. `caller.account` is then who made
the key, whose own data it is not to get at. Take the organization from `caller.member` and not from the request.

## Commands

`boots dev` runs the server and the web app (`--desktop`, `--ios`, `--android` for the others). `boots check` checks and tests.
`.env.local` holds settings for `boots dev`: `DATABASE_URL` (PostgreSQL; memory if unset), `APP_ADMIN=email:password`, `SMTP_URL`, `MAIL_FROM`, `APP_URL`,
`SSO_GOOGLE_ID`, `SSO_GOOGLE_SECRET`.
