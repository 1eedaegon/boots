# {{project_name}}

```sh
boots dev                 # server on :8080, web app on http://localhost:3000
boots dev --desktop       # also the desktop app
boots check               # format, lint and test; prints only failures
```

The app is declared in `crates/core/app.yaml`. `AGENTS.md` documents the format.

## Upgrading the engine

```sh
cargo install --locked boots
boots upgrade --dry-run   # list the changes
boots upgrade             # replace the engine, then run boots check and the engine tests
```

This replaces `crates/flow`, `AGENTS.md`, and `api.ts`, `SignIn.tsx`, `Orgs.tsx`, `OrgProvider.tsx` and `Keys.tsx` of the web app. Commit your work first. If you edited one of these files
and the new version changes it too, nothing is written; `--force` replaces it and keeps yours as `FILE.orig`. With `--no-test`, run
`boots check && cargo test -p flow` yourself before you deploy.

## Settings

| Variable | |
|---|---|
| `APP_TOKEN_KEY` | signs sessions. Required unless the server listens on localhost. `openssl rand -hex 32` |
| `DATABASE_URL` | PostgreSQL. If unset, `boots dev` stores data in `target/dev-data.json` and the server alone stores it in memory |
| `APP_ADMIN` | `email:password` of the first admin |
| `APP_ORIGINS` | other web origins that may use the API, separated by commas |
| `APP_SIGNAL_SECRET` | `whsec_…` that signs `POST /api/signals` (Standard Webhooks) |
| `SMTP_URL` | SMTP server: `smtps://USER:PASSWORD@HOST:465`, or `smtp://…:587` for STARTTLS. Percent-encode special characters in the password |
| `MAIL_FROM` | sender address: `My app <no-reply@example.com>` |
| `APP_URL` | address of the web app, used in links in mail: `https://app.example.com`. If unset, no such mail is sent and sign-in with a provider is off |
| `SSO_GOOGLE_ID`, `SSO_GOOGLE_SECRET` | sign-in with Google: client id and secret of a web application in the Google Cloud console. Redirect URI: `<APP_URL>/api/sso/google/callback` |
| `DATABASE_CONNECTIONS` | maximum number of PostgreSQL connections per server. Default: 10 |
| `BIND_ADDRESS` | default: `127.0.0.1:8080` |
| `RUST_LOG` | log level. Default: `info`. Per crate: `warn,flow=debug`. Libraries may log request data at `debug` and `trace` |
| `LOG_FORMAT` | `json` or `text` (default) |
| `METRICS_ADDRESS` | address that serves `/metrics` for Prometheus, such as `0.0.0.0:9090`. It has no access control, so do not expose it to the internet. If unset, metrics are not served |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | OpenTelemetry collector for traces, over HTTP. Needs the `otel` feature; see `AGENTS.md` |
| `WEB_DIR` | directory of the web build to serve. Set in the image |

`boots dev` reads them from `.env.local`.

## Shipping

- Server and web app are one image. `boots deploy --backend` selects the target. The default is `deploy` in `boots.toml`.
  - `compose`: containers on one machine, with PostgreSQL. It reads `deploy/.env`.
  - `helm`, `kustomize`: containers on Kubernetes. Put the settings in a secret: `kubectl create secret generic {{project_name}}-env --from-env-file=deploy/.env`.
  - `aws`, `vercel`, `cloudflare`: managed services of a provider; see below.
- `postgres` in `boots.toml` is the major version for Compose (15 to 19). Before changing it, dump existing data with
  `pg_dumpall`: PostgreSQL cannot read the data directory of another major version.
- Desktop and mobile: set the server's address in `apps/client/web/.env.native`, then `boots build --component desktop --release`.

If the result of a step is unknown and cannot be recovered automatically, the engine records the event `run.stuck`. Check
`/api/events` for it, or start a flow `on: run.stuck`.

`/health` returns 200 while the server runs. `/ready` returns 503 while the database is unreachable. Use `/health` for liveness probes
and `/ready` for readiness probes.

Several servers can share one database. Run them behind a proxy that terminates TLS and rate-limits by IP address.

## Managed services

The deployed app is public and anyone can sign up. With `signup: closed` in `app.yaml`, only admins create accounts.
`boots deploy` writes the configuration files of a provider if they are missing and never overwrites them. Run the server and the
database in the same region.

### AWS

ECS Express Mode runs the image behind an HTTPS address, and RDS stores the data. `deploy/aws/stack.yaml` defines all resources and
generates the secrets. The stack is billed even without traffic. RDS supports PostgreSQL up to 18.

```sh
aws ecr create-repository --repository-name {{project_name}}-api
boots build --component api --output image --target x86_64-unknown-linux-gnu
docker tag {{project_name}}-api:amd64 ACCOUNT.dkr.ecr.REGION.amazonaws.com/{{project_name}}-api:v1
aws ecr get-login-password | docker login --username AWS --password-stdin ACCOUNT.dkr.ecr.REGION.amazonaws.com
docker push ACCOUNT.dkr.ecr.REGION.amazonaws.com/{{project_name}}-api:v1
boots deploy --backend aws --image ACCOUNT.dkr.ecr.REGION.amazonaws.com/{{project_name}}-api:v1    # prints the address
```

Use a new tag for each image; deploying the same tag changes nothing. Set the first admin once, later deployments keep it:
`aws cloudformation deploy --template-file deploy/aws/stack.yaml --stack-name {{deployment_name}} --capabilities CAPABILITY_IAM --parameter-overrides Admin=EMAIL:PASSWORD`.

### Vercel and Supabase

Vercel serves the web app and runs the API as a function. Functions stop between requests, so the function runs the server in
`answer` mode, and a daemon with the same image runs `call` steps and timers. Both are defined in `vercel.json`. Both
container features are in beta at Vercel. Supabase stores the data. Take the *session pooler* address (port 5432) from
Connect in its dashboard: the direct address is IPv6-only without the paid IPv4 add-on, and the transaction pooler (6543) does not support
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

- The daemon starts a `call` step up to one second after the request. Output of `cx.emit` is not streamed to clients here: they
  see each step when it ends.
- These settings are for production only, so the API of a preview deployment does not start. With its own database it starts, but
  `call` steps do not run, because daemons run in production only. The free plan stops daemons when their monthly hours are used up.
- If requests fail because there are no free connections, raise the pool size in Supabase's database settings.

### Cloudflare

Workers serves the web app, and the server runs in one container behind `/api`. It needs the paid Workers plan, a local Docker to
build the image, and a PostgreSQL reachable from the internet, such as Supabase or Neon. A cron trigger every minute keeps
the container running; a comment in `deploy/cloudflare/wrangler.jsonc` explains what stops working without it.

```sh
npx wrangler secret put DATABASE_URL --config deploy/cloudflare/wrangler.jsonc
npx wrangler secret put APP_TOKEN_KEY --config deploy/cloudflare/wrangler.jsonc
npx wrangler secret put APP_ADMIN --config deploy/cloudflare/wrangler.jsonc
boots deploy --backend cloudflare
```

All secrets of the Worker are passed to the server as environment variables. A new secret or image restarts the server within 5 minutes.
