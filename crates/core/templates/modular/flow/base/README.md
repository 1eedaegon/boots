# {{project_name}}

```sh
boots dev                 # server on :8080, web app on http://localhost:3000
boots dev --desktop       # and the desktop app
boots check               # everything a change must pass, printing only what is wrong
```

What the app is stands in `crates/core/app.yaml`; `AGENTS.md` says how to write it.

## Upgrading the engine

```sh
cargo install --locked boots
boots upgrade --dry-run   # list the changes
boots upgrade             # replace the engine, then run boots check and the engine tests
```

This replaces `crates/flow`, `AGENTS.md`, `api.ts` and `SignIn.tsx`. Commit your work first. If you edited one of these files
and the new version changes it too, nothing is written; `--force` replaces it and keeps yours as `FILE.orig`. With `--no-test`, run
`boots check && cargo test -p flow` yourself before you deploy.

## Settings

| Variable | |
|---|---|
| `APP_TOKEN_KEY` | signs sessions; needed unless the server listens on this machine only. `openssl rand -hex 32` |
| `DATABASE_URL` | PostgreSQL. Without it `boots dev` keeps everything in `target/dev-data.json`, and the server alone only in memory |
| `APP_ADMIN` | `email:password` of the first admin |
| `APP_ORIGINS` | other web origins that may use the API, separated by commas |
| `APP_SIGNAL_SECRET` | `whsec_…` that signs `POST /api/signals` (Standard Webhooks) |
| `SMTP_URL` | the server that sends mail: `smtps://USER:PASSWORD@HOST:465`, or `smtp://…:587` for STARTTLS. Percent-encode special characters in the password |
| `MAIL_FROM` | the address mail is from: `My app <no-reply@example.com>` |
| `APP_URL` | the address of the web app, which links in mail begin with: `https://app.example.com`. Without it no such mail is sent, and nobody signs in with a provider |
| `SSO_GOOGLE_ID`, `SSO_GOOGLE_SECRET` | to sign in with Google: the client id and secret of a web application made in the Google Cloud console, with `<APP_URL>/api/sso/google/callback` as its redirect URI |
| `DATABASE_CONNECTIONS` | how many connections to PostgreSQL a server opens at most: 10 |
| `BIND_ADDRESS` | `127.0.0.1:8080` |
| `RUST_LOG` | what is logged: `info`, or such as `warn,flow=debug`. `debug` and `trace` of a library may show what was sent |
| `LOG_FORMAT` | `json` for one object a line; `text` if unset |
| `METRICS_ADDRESS` | serves `/metrics` for Prometheus there, such as `0.0.0.0:9090`. Anyone who reaches it can read it, so keep it from the internet. Not served if unset |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | sends traces to an OpenTelemetry collector over HTTP. The server has to be built for it: see `AGENTS.md` |
| `WEB_DIR` | serves a web build next to the API; the image sets it |

`boots dev` reads them from `.env.local`.

## Shipping

- Server and web app are one image. `boots deploy --backend` says where to; `deploy` in `boots.toml` is used if it is left out.
  - `compose`: containers on one machine, with PostgreSQL. It reads `deploy/.env`.
  - `helm`, `kustomize`: containers on Kubernetes. Put the settings in a secret: `kubectl create secret generic {{project_name}}-env --from-env-file=deploy/.env`.
  - `aws`, `vercel`, `cloudflare`: a provider's own stack; see below.
- `postgres` in `boots.toml` is the major version Compose runs (15 to 19). To change it once there is data, save the data with
  `pg_dumpall` first: PostgreSQL does not read that of another major version.
- Desktop and mobile: set the server's address in `apps/client/web/.env.native`, then `boots build --component desktop --release`.

When a step is left half done and nobody can tell how it stands, the event `run.stuck` says so: look for it at
`/api/events`, or start a flow `on: run.stuck`.

`/health` answers as long as the server runs, `/ready` only while its database answers (503 if not). Restart by the first, send
requests by the second.

Many servers may run over one database. Put them behind a proxy that ends TLS and limits requests by address.

## A provider's stack

Anyone on the internet can reach the app and sign up; `signup: closed` in `app.yaml` leaves that to admins. Each stack is
described in files of your own, which `boots deploy` writes if they are missing and never changes. Choose regions that keep
the server next to the database.

### AWS

ECS Express Mode runs the image behind an HTTPS address, and RDS keeps the data. `deploy/aws/stack.yaml` has all of it and
makes the secrets itself. It is billed whether or not anyone uses the app. RDS has PostgreSQL up to 18.

```sh
aws ecr create-repository --repository-name {{project_name}}-api
boots build --component api --output image --target x86_64-unknown-linux-gnu
docker tag {{project_name}}-api:amd64 ACCOUNT.dkr.ecr.REGION.amazonaws.com/{{project_name}}-api:v1
aws ecr get-login-password | docker login --username AWS --password-stdin ACCOUNT.dkr.ecr.REGION.amazonaws.com
docker push ACCOUNT.dkr.ecr.REGION.amazonaws.com/{{project_name}}-api:v1
boots deploy --backend aws --image ACCOUNT.dkr.ecr.REGION.amazonaws.com/{{project_name}}-api:v1    # tells the address
```

Give each image a new tag: the same one changes nothing. Name the first admin once, and later deployments keep it:
`aws cloudformation deploy --template-file deploy/aws/stack.yaml --stack-name {{deployment_name}} --capabilities CAPABILITY_IAM --parameter-overrides Admin=EMAIL:PASSWORD`.

### Vercel and Supabase

Vercel serves the web app from its network and runs the API as a function. A function stops between requests, so it runs the
server as `answer`, and a daemon of the same image makes the calls and keeps the time. Both are in `vercel.json`, and both
container features are in beta at Vercel. Supabase keeps the data. Take the *session pooler* address (port 5432) from
Connect in its dashboard: the direct one is on IPv6 alone unless you pay for IPv4, and the transaction pooler (6543) does not keep
the prepared statements that the server uses.

```sh
npx vercel link
npx vercel env add DATABASE_URL --environment production    # postgres://postgres.REF:PASSWORD@….pooler.supabase.com:5432/postgres?sslmode=require
npx vercel env add APP_TOKEN_KEY --environment production   # openssl rand -hex 32
npx vercel env add APP_ADMIN --environment production       # EMAIL:PASSWORD
npx vercel env add PORT --environment production --value 8080 --no-sensitive --yes
npx vercel env add DATABASE_CONNECTIONS --environment production --value 3 --no-sensitive --yes
boots deploy --backend vercel
```

- The daemon begins a call up to a second after the request. What a step sends with `cx.emit` stays in the daemon: a watcher
  of the run sees each step as it ends, but not the pieces of an answer as they are written.
- Preview deployments get none of these settings, and their API does not start. Given a database of its own one answers, but
  its calls wait, because daemons run in production only. The free plan stops daemons once their monthly hours are used up.
- When requests fail for lack of connections, raise the pool size in Supabase's database settings.

### Cloudflare

Workers serves the web app, and the server runs in one container behind `/api`. It needs the paid Workers plan, Docker here to
build the image, and a PostgreSQL that the internet can reach, such as one at Supabase or Neon. A trigger every minute keeps
the container running; `deploy/cloudflare/wrangler.jsonc` says what is lost without it.

```sh
npx wrangler secret put DATABASE_URL --config deploy/cloudflare/wrangler.jsonc
npx wrangler secret put APP_TOKEN_KEY --config deploy/cloudflare/wrangler.jsonc
npx wrangler secret put APP_ADMIN --config deploy/cloudflare/wrangler.jsonc
boots deploy --backend cloudflare
```

The server gets every secret of the Worker as its environment. A new secret or a new image restarts it, up to 5 minutes later.
