# {{project_name}}

One backend and one UI for web, desktop and mobile. Edit only these files:

| File | Content |
|---|---|
| `crates/core/app.yaml` | records, roles, flows: defines the API |
| `crates/core/src/lib.rs` | a handler for each `do` and `call` step |
| `tests/tests/app.rs` | tests, run in memory |
| `apps/client/web/src/App.tsx` | the UI of all three apps |

Routes, sign-in, storage, retries, OpenAPI, TypeScript types and the API client are provided or generated. Do not read or change
`crates/flow`, `api.ts`, `SignIn.tsx`, `Orgs.tsx`, `OrgProvider.tsx`, `Keys.tsx` or `schema.ts`; this page documents what you need from
them. Run `boots check` after each change. It prints only failures.

## app.yaml

```yaml
name: shop
roles: [customer, clerk]        # new accounts get the first; `admin` always exists and has all permissions,
                                # including starting any flow and answering any `ask`
signup: open                    # or closed: only admins create accounts
records:
  item:
    fields: { name: text(80)!, price: int(0..)!, stock: int(0..)! }
    crud: clerk                 # role(s) that create, change and delete their own over HTTP; default: none
    read: all                   # who can read everyone's: all, or role(s); default: only their own
  order:                        # no crud: written only by handlers
    fields: { item: text!, count: int!, state: reserved|paid|cancelled ro }
flows:
  buy:
    on: POST /buy               # or an event `order.created|updated|deleted`, or `every 10m`
    as: customer                # role(s) that may start it
    input: { item: text!, count: int(1..100)! }
    steps:                      # run in the order given by `after`; steps without it start immediately
      reserve: { undo: true }                                  # do: reads and writes records
      pay: { after: reserve, call: true, undo: true, shows: [url] }  # call: requests to other services
      paid: { after: pay, wait: payment.done, of: pay.payment, timeout: 1h, then: [ok, declined] }
      ship: { after: paid.ok }
      stop: { after: [paid.declined, paid.timeout], any: true }
  refund:
    on: POST /order/{id}/refund
    as: customer
    about: order                # needed with {id}: one of their own; `any order`: one they may read
    steps:
      check: { undo: true }                                    # refuses unless it is paid; marks it `refunding`
      review: { after: check, ask: clerk, then: [approve, reject] }  # someone with that role, not the starter;
      give: { after: review.approve }                          # `ask: starter` asks the starter
      keep: { after: review.reject }
```

- Runs, keys and events are kept forever by default. To remove old ones:

  ```yaml
  keep:
    runs: 90d       # after they ended; active and waiting runs are not removed
    keys: 30d       # deduplication data: Idempotency-Key, processed signals and webhooks, single usage records
    events: 730d    # `GET /api/events` and the `/history` of records
  ```

  `keys` must be at least 7 days, because providers retry webhooks for days. After that, a repeated key counts as a new request. If the
  run was removed but its key was not, the request returns 410. A run of an `every 7d` flow is kept until the next one is due, even if
  `runs` is shorter. Each server removes up to 1,000 of each kind per second. PostgreSQL reuses the space but does not shrink its files.
  Records and hourly usage totals are never removed.
- Store unbounded data, such as the messages of a conversation, as one record per item with the id of its parent
  (`message: { fields: { conversation: text!, ... } }`), not as a `list` in one record: every change stores a full copy of the record.
- Types: `text`, `text(80)`, `int`, `int(1..)`, `int(1..100)`, `num`, `bool`, `list`, `map`, `any`, `a|b|c`. `!`: required. ` ro`: written only by handlers.
  Every record also has `id` and `owner`. Money is `int`, in the smallest unit.
- `after: step` waits until that step is done; `after: step.outcome` until it is done with that outcome. A list requires all of them, or one with
  `any: true`. A step whose conditions can no longer be met is skipped.
- Consecutive `do` steps commit in one transaction. If a step fails, the run fails and each
  finished step with `undo: true` is undone, in reverse order.
- `call` steps cannot write records; they return a value for a later `do` step. They are retried (`retry: 3`,
  `timeout: 60s`) with the same `cx.key()`. After a crash another server retries within seconds, regardless of the timeout.
  Run blocking work in `tokio::task::spawn_blocking`.
- `wait` needs `of: step.field`, the reference in the signal. Use an id created for this run (such as a payment id from
  the provider), never one from the input. If a wait times out and no step handles `.timeout`, the run fails. A signal that arrives
  later records the event `run.late` with `{flow, step, ref, told: {outcome, data}}`, even if the run was removed. Start a flow
  `on: run.late` to refund such payments.
- A flow can be started several times for one record, also concurrently. Check and change the state of the record in the first `do` step.
- `shows` lists the output fields that are returned to clients.

## Organizations

For apps whose customers are companies or teams. Enabled by `orgs`.

```yaml
orgs: [owner, member, viewer]     # grades within an organization; its creator gets the first, which can manage members
records:
  project:
    of: org                       # owned by the organization, not an account: `owner` is the organization id
    fields: { name: text! }
    crud: [owner, member]         # grades, not roles; these can also read
    read: all                     # all members, or grades. Without `crud` and `read`, only handlers have access
flows:
  archive:
    on: POST /project/{id}/archive   # or an event: `project.created`, `org.joined`
    of: org                       # required for flows about a record `of: org` or on an event of one
    as: [owner, member]           # grades; `ask` also takes a grade (`ask: owner`)
    about: project
    steps: { mark: }
```

- Requests for anything `of: org` must name the organization: `x-org: <id>` or `/api/orgs/<id>/project`. Otherwise the server returns
  400. Data of another organization, or of one the caller is not a member of, returns 404. Membership is checked on every request.
- In a flow `of: org`, `cx.org()` is the organization and `cx.grade()` the grade of the starter. `cx.get`, `cx.mine`,
  `cx.list(record, None, n)`, `cx.find` and `cx.put` only access records of that organization, and new records belong to it.
- Ids are global across organizations. If an id is not random, include `cx.org()`: `format!("{}-2027-01", cx.org())`.
- A flow without `of: org`, such as one that runs `every 1h`, can access the records of all organizations. It can change them
  but not create new ones: `cx.tell("project.due", id, data)` starts a flow `of: org` in the organization of that record.
- A run is visible to its starter and to the people it asks, while they are members.
- Members join with a code that works once and expires after 7 days: `POST /api/orgs/{org}/invites {"grade": "member"}`, then
  `POST /api/join {"code": "..."}`. A code becomes invalid when its creator loses the permission to invite. The last member with the first grade cannot leave or change grade.
- `admin` can access every organization. Only an admin can omit `x-org`, to list or read records of all organizations.
- Adding `of: org` to an existing record type does not migrate stored records: they still belong to accounts.
- UI: add `<Orgs />` (from `./Orgs`) to `App.tsx` to select, create, join and manage organizations. `useOrg()` returns the id of the
  selected one, or null. The client sends it with every request. `api.orgs` has the API calls.
- Tests: `let ann = tester.org().await` creates an account with a new organization, `tester.member(&ann, "viewer").await` a
  new member of it. `ann.org()` is the organization id. `bob.within(id)` sends requests as bob for another organization.

## Handlers

`.on("<flow>.<step>", handler)`, and `.on("<flow>.<step>.undo", handler)` if it has `undo`.

```rust
async fn buy_reserve(cx: Cx) -> Result {
    let input: Buy = cx.input()?;                       // the body, or the record of an event
    let mut item: Item = cx.get("item", &input.item).await?.ok_or_else(|| refuse("no such item"))?;
    if item.stock < input.count { return Err(refuse("out of stock")); }  // ends the run; the caller sees this message
    item.stock -= input.count;
    cx.put("item", &input.item, &item).await?;          // replaces the record
    cx.put("order", cx.id(), Order { state: "reserved".into(), .. }).await?;
    Ok(Reply::out(json!({"total": 1200})))              // or Reply::done(), Reply::to("ok"), Reply::to("ok").with(..)
}
```

- `cx.id()`: the `{id}` of the route, the record of the event, or a new id for the record that the flow creates.
- `cx.by()`, `cx.role()`: account and role of the starter. `cx.param("name")`: another `{name}` of the route.
- `cx.get(record, id)` reads any record; use `cx.mine(record, id)` for an id from the input.
- `cx.list(record, Some(owner), limit)`, `cx.find(record, json!({"conversation": id}), limit)` (all owners): newest first.
  They are not protected against concurrent changes. Keep totals and limits in a separate record and read it with `get`.
- `cx.from::<T>("step")`, `cx.outcome("step")`: output and outcome of an earlier step.
- `cx.key()`: the idempotency key for requests to other services; an undo step has a different one. `cx.emit(value)`: streams to the UI.
- `cx.tell("order.shipped", id, data)`: records a custom event. `cx.delete(record, id)`. `cx.now()` in ms.
- `cx.email(account)`: the email of `cx.by()` or of an `owner`, or none.
- `?` works on any error. Return your own with `Err(broken("why"))`. Errors are logged, and the caller sees "something went
  wrong".
- `put` replaces the whole record, so use a struct with all fields when you write.

Read your own settings (keys, addresses) in `crates/server/api/src/main.rs` and pass them to `app(...)`.
For HTTP requests to other services run `cargo add reqwest -p {{project_name}}-core --no-default-features -F rustls,json`.

Mail is sent from a `call` step: `cx.send(Mail::new(&to, "Your receipt", text)).await?`, with `.html(html)` for an HTML version
(escape user input). It is sent over SMTP, configured by `SMTP_URL` and `MAIL_FROM`. Without `SMTP_URL`, `boots dev` prints
the mail and a deployed server fails the step. For a mail service with its own API: `App::new(..).mailer(|mail: Mail| async move {...})`, with
`mail.key` as the idempotency key. In tests no mail is sent: `tester.mails("ann@example.com")` returns it.

A webhook can end a `wait`. Its signature is checked with the secret in the given environment variable:

```rust
.hook("stripe", Signed::Stripe("STRIPE_WEBHOOK_SECRET"), |event: Value| {   // POST /api/hooks/stripe
    let id = event["data"]["object"]["id"].as_str()?;
    (event["type"] == "payment_intent.succeeded").then(|| Signal::new("payment.done", id).to("ok"))
})
```

A `Signal` ends one `wait`, once per reference. For things that change repeatedly, such as a subscription, return a
`WebhookEvent`. It starts every flow that is `on` its name; `cx.id()` is the given id and `cx.input()` the data.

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
step. If a hook returns both types, convert each with `.into()`. In tests: `tester.webhook("stripe", event)`.

Also `Signed::Paddle` and `Signed::Standard` (Standard Webhooks). An admin can send a signal
manually: `POST /api/signals {"name": "payment.done", "ref": "...", "outcome": "ok"}`.

## Tests

The engine has its own tests for the behavior described here (transactions, concurrency, idempotency, retries, undo, crash
recovery, signatures, sign-in), in memory and on PostgreSQL. Test only your own rules.

```rust
let tester = Tester::new(app());
let (ann, clerk) = (tester.customer().await, tester.someone("clerk").await);   // or tester.admin()
let run = ann.post("/buy", json!({"item": id, "count": 1})).await;             // also get, patch, delete
assert_eq!((run.status, run.state(), run.error()), (202, "waiting", ""));      // 200 done, 202 still running, 422 failed
tester.signal(Signal::new("payment.done", "pay_1").to("ok")).await;
tester.later("1h").await;                                                      // timeouts and `every`
assert_eq!(ann.get(&format!("/order/{}", run.about())).await.body["state"], "paid");
```

## UI

```tsx
const account = useAccount()                                  // {id, email, role} or null
const { items, loaded, error } = useRecords('item')           // refetched after every write by this client; also
                                                              // {mine, limit, where: {field: value}, every: 2000}:
                                                              // poll interval in ms, to see changes by others
const { data } = useQuery(() => api.get('order', id), [id])
await api.create('item', { name, price, stock })              // update(record, id, changes), remove(record, id)
const buy = useFlow('buy')                                    // one per button or form
buy.start({ item, count }, {})                                // second argument: route parameters {id: ...}
// live: buy.busy, buy.error, buy.run?.state, buy.run?.steps.pay.out?.url, buy.sent.<step> (output of cx.emit; reset on retry)
await openPage(url)                                           // opens an external page, such as a checkout
const { data: tasks } = useQuery(api.tasks, [])               // open `ask` steps for this user: api.answer(task, 'approve')
```

Record types come from `./schema` (`import type { Item } from './schema'`). `app.css` styles plain elements;
add `.card`, `.quiet` and `button.link`.

## Accounts

New accounts get the first role. `APP_ADMIN` creates the first admin. Admins create and change accounts, from the UI with
`api.accounts.list()`, `.open({ email, password, role })`, `.change(id, { role, password, blocked })`, or with `GET`, `POST`
`/api/accounts` and `PATCH /api/accounts/{id}`. `role` is `admin` or one of `roles`.

With mail configured (`SMTP_URL`, `MAIL_FROM`, `APP_URL`), the engine sends these links:

- *New password*: included in `<SignIn />`; `api.forgotPassword(email)`, `api.resetPassword(token, password)`. The response does
  not reveal whether the email has an account. A link is valid for one hour, works once and ends all sessions.
- *Confirm the address*: sent at sign-up and by `api.sendConfirm()`. The link is valid for one day and only works while signed in to
  that account. `account.confirmed` is the result. Creating or joining an organization requires it if the app sends mail or offers
  sign-in with a provider. Nothing else requires it unless you check it. An unconfirmed address may belong to someone else, so do
  not grant access based on it.
- *Invitation*: `api.orgs.invite(org, grade, email)`, or `email` in `POST /api/orgs/{org}/invites`.
- Limits: 3 mails of each kind per address and hour; 3 invitations per address and organization per hour and 20 per address and
  day; 50 invitations per sending account and day.
- Resetting the password by mail also confirms the address. If it was not confirmed before, someone else may have created the account,
  so its API keys and invitations are revoked. This includes accounts created before the app sent mail. Existing organization
  memberships are kept: ask the user to review the members.
- Custom text: `App::new(..).letters(|to, letter, link| match letter { Letter::Reset => Mail::new(to, "...", format!("{link}")), .. })`.
- Tests: `tester.link("ann@example.com", "reset")` returns the token of the latest link. Other kinds: `"confirm"`, `"invite"`.

## Signing in with a provider

`Sso::google()` in `app()` enables Google when `SSO_GOOGLE_ID`, `SSO_GOOGLE_SECRET` and `APP_URL` are set. Other OpenID Connect
providers: `.sso(Sso::new("okta", "Okta", "https://example.okta.com"))`, with `SSO_OKTA_ID` and `SSO_OKTA_SECRET`. The redirect
URI is `<APP_URL>/api/sso/<name>/callback`. `<SignIn />` shows a button for each.

- The account is looked up by its earlier sign-in with this provider, then by email. If there is none, a new account is created, unless
  `signup: closed`.
- The provider must report the email as verified. Microsoft Entra does not by default, and such sign-ins are refused.
- If the account with that email was not confirmed, its password, sessions and API keys are revoked, because someone else may have created it.
- A provider can sign in to any account by reporting its email, so enable only providers you trust with all accounts. Admin accounts
  are the exception: they are not matched by email.
- Blocking a user at the provider does not end their session in the app, which lasts 30 days. Block the account too.
- Rate-limit requests by IP address in front of the server: anyone can start a sign-in, and each one sends a request to the provider.
- The desktop and mobile apps sign in through the browser, which returns to the app by `app_link`, a URL scheme that must also be in
  `tauri.conf.json`. macOS opens it only if the app is installed in `/Applications`, not under `boots dev --desktop`.
- Another app on the device can register the same scheme and receive the session of a sign-in it started. For mobile
  apps, use an address before you release: `.app_link("https://example.com/open")`, with
  `"mobile": [{ "host": "example.com", "pathPrefix": ["/open"], "appLink": true }]` in `tauri.conf.json` and the files at that domain
  that name the app (<https://v2.tauri.app/plugin/deep-linking/>). Desktop systems have no equivalent.
- An app made by an older `boots` needs the plugins `deep-link` and `single-instance` in `src-tauri`; compare with a newly created app.
- Tests: `tester.sso("ann@example.com")` signs in with a provider that reports this email as verified.

### The provider of an organization

With `orgs` and `APP_URL`, the managers of an organization can configure its own OpenID Connect provider for its members, in
`<Orgs />` or with `PUT /api/orgs/{org}/provider {"issuer", "client_id", "client_secret", "grade", "enforced"}`. `GET` also returns the
`redirect_uri` for the provider and the `link` where members sign in.

- Such a session is valid for one day and only for that organization. Everything else returns 403: records that are not `of: org`, other
  organizations, the password. `account.via` in the UI is that organization, and `caller.role` is empty.
- The first sign-in always creates a separate account with `grade`, even for existing members. Existing accounts are not linked,
  because the operator of the provider could then sign in to them. The email from the provider counts as unconfirmed: it is not used
  to find an account, and `cx.email` returns none.
- `enforced: true`: sessions by password or another provider get 403 for the organization. Only a member with the first grade who signed
  in with this provider can set it: sign in with the provider, give the new account that grade, then enforce. An `admin`
  still has access and can remove the provider with `DELETE`. Existing API keys of members stay valid: revoke those you do not want.
- Changing the secret ends the sessions of the provider and requires `enforced: false`: sign in again, then enforce again. API
  keys and invitations created by accounts of the provider stay valid until the provider is removed or its issuer or client id
  changes.
- A removed member who still has access at the provider can join again. Remove that access first.
- The provider must be on the public internet, unless `APP_URL` is `http://localhost`. The secret is stored encrypted with
  `APP_TOKEN_KEY`; if that key changes, enter the secret again.

## API keys

For programs that call the API, sent as `Authorization: Bearer boots_key_...`. With `orgs`, a member with the first grade creates
keys for the organization with `POST /api/orgs/{org}/api-keys {"name", "grade", "days"}`; without `orgs`, users create their own with
`POST /api/api-keys {"name", "days"}`, and the key has their role. The key is returned once and only its hash is stored. `GET` lists
keys, `DELETE .../{id}` revokes one. UI: `<Keys grades={["owner", "member"]} />` from `./Keys`, without `grades` if there are no `orgs`.

- A key can access records, flows and the runs it started. Accounts, passwords, members, keys, tasks and answering an `ask`
  return 403. No key has admin rights: without `orgs`, admins cannot create keys.
- A key stops working when it is revoked or expires, or when its creator leaves the organization, loses the first grade,
  is blocked or gets another role. It stays invalid if that is reverted; create a new one. Runs it already started continue.
- Changing the password does not revoke keys, except for the first reset by mail of an unconfirmed address (see "Accounts"). If an
  account was compromised, review and revoke its keys.
- In events, `by` is `key:<id>`. In a flow, `cx.by()` is the creator of the key and `cx.api_key()` its id. The creator cannot answer an
  `ask` for a role or grade in a run started by the key, but can answer `ask: starter`.
- Tests: `ann.with_key(made.body["key"].as_str().unwrap())`.

## Usage

For values that change with every request, such as model tokens. They are stored outside of records, because a total in one record would
serialize all requests of an organization. Concurrent usage records are written in one batch.

```rust
cx.record("tokens", 1200).await?;                          // in a `call` step, once for each metric; a retry counts once
let left = cx.within(100_000, "tokens", since).await?;     // ends the run if nothing is left
server.record(Usage::new(&org, "tokens", 1200, &request_id)).await?;   // in a route of your own
server.within(100_000, &org, "tokens", since).await?;                  // or 402
```

- `cx.record` counts for the organization of the run, or for the starter if there is none. In an `every` flow use `server.record`. `since` is
  in milliseconds, such as the start of the billing period, rounded down to the hour.
- The same key of the same owner counts once. With PostgreSQL, `Ok` means that it is committed. After an error it may or may not be
  stored: record it again with the same key.
- `used` includes everything recorded before the call. `within` is not a reservation: concurrent requests do not see each other, and
  a request can use more than was left. For a hard limit, keep the balance in a record and change it in a flow.
- Late usage with `.at(ms)` counts for its hour. A background job sums records by hour, at most 100,000 at a time.
- For billing, `cx.usage_since(cursor, limit)` returns the hours that changed. `crates/flow/tests/common/billing.rs` and `usage.yaml` send
  each difference to a Stripe meter once. They retry for 35 days, the maximum age of usage that Stripe accepts. A failed `bill` run
  means that usage was not billed. Stripe deduplicates by `identifier` for 24 hours only.
- Benchmark on your database: `DATABASE_URL=... cargo run --release -p flow --example usage --features load`.
- Tests: `tester.record(Usage::new(org, "tokens", 5, "key"))`, `tester.used(org, "tokens", 0)`.

## Logs and metrics

- Requests are logged with route, status and duration, without path, query, headers or body. Log lines of handlers and step errors
  include `run`, `flow`, `step`, `org` and the id of the request that caused them. The response has that id as `x-request-id`; an id sent by a proxy is reused.
- In a handler: `use flow::tracing;`, then `tracing::info!(count, "sent")`. Error messages are logged too, including errors returned
  with `?`. Do not put passwords, tokens or personal data in either. `reqwest` errors contain the URL: call `.without_url()` if it has a secret.
- `METRICS_ADDRESS=127.0.0.1:9090` serves `/metrics`: `flow_requests_total`, `flow_request_seconds`, `flow_runs_total` (`done`, `failed`),
  `flow_retries_total`, `flow_races_total`, `flow_runs_overdue`, `flow_database_up`. It is served on its own address and is not a route of the app.
- If the app defines its own route `/ready`, it replaces the one of the engine.
- Traces are sent to an OpenTelemetry collector if `crates/server/api/Cargo.toml` has `flow = { ..., features = ["server", "otel"] }` and
  `OTEL_EXPORTER_OTLP_ENDPOINT` is set.

## Not included

Deleting an organization, file upload, push messages, full-text search. For axum routes of your own,
`flow::main_with(app(), |server| Router::new()...)` in `crates/server/api/src/main.rs`. They are public by default: start each
with `let caller = server.caller(&headers).await?` (`caller.account`, `caller.role`, and `caller.member` with `org` and `grade` if `x-org` is set) unless it should be public.
`server.caller` rejects API keys; `server.caller_or_key` accepts them and sets `caller.key` to the id. `caller.account` is then the creator
of the key; do not return that person's own data. Read the organization from `caller.member`, not from the request.

## Commands

`boots dev` runs the server and the web app (add `--desktop`, `--ios` or `--android` for the native apps). `boots check` formats, lints and tests.
`.env.local` holds settings for `boots dev`: `DATABASE_URL` (PostgreSQL; memory if unset), `APP_ADMIN=email:password`, `SMTP_URL`, `MAIL_FROM`, `APP_URL`,
`SSO_GOOGLE_ID`, `SSO_GOOGLE_SECRET`.
