# {{project_name}}

```sh
boots dev                 # server on :8080, web app on http://localhost:3000
boots dev --desktop       # and the desktop app
boots check               # everything a change must pass, printing only what is wrong
```

What the app is stands in `crates/core/app.yaml`; `AGENTS.md` says how to write it.

## Settings

| Variable | |
|---|---|
| `APP_TOKEN_KEY` | signs sessions; needed unless the server listens on this machine only. `openssl rand -hex 32` |
| `DATABASE_URL` | PostgreSQL. Without it `boots dev` keeps everything in `target/dev-data.json`, and the server alone only in memory |
| `APP_ADMIN` | `email:password` of the first admin |
| `APP_ORIGINS` | other web origins that may use the API, separated by commas |
| `APP_SIGNAL_SECRET` | `whsec_…` that signs `POST /api/signals` (Standard Webhooks) |
| `BIND_ADDRESS` | `127.0.0.1:8080` |
| `WEB_DIR` | serves a web build next to the API; the image sets it |

`boots dev` reads them from `.env.local`.

## Shipping

- Server and web app are one image. `boots deploy --backend` says where to; `deploy` in `boots.toml` is used if it is left out.
  - `compose`: containers on one machine, with PostgreSQL. It reads `deploy/.env`.
  - `helm`, `kustomize`: containers on Kubernetes. Put the settings in a secret: `kubectl create secret generic {{project_name}}-env --from-env-file=deploy/.env`.
  - `cloud-run`: serverless on Google Cloud, over a database of yours. Put the settings in Secret Manager under the names in
    `deploy/cloud-run/service.yaml`, and build for x86: `boots build --component api --output image --target x86_64-unknown-linux-gnu`.
    Anyone on the internet can reach it and sign up; `signup: closed` in `app.yaml` leaves that to admins.
    With `minScale: "0"` waits that run out and `every` flows go on only with the next request.
- `postgres` in `boots.toml` is the major version Compose runs (15 to 19). To change it once there is data, save the data with
  `pg_dumpall` first: PostgreSQL does not read that of another major version.
- Desktop and mobile: set the server's address in `apps/client/web/.env.native`, then `boots build --component desktop --release`.

When a step is left half done and nobody can tell how it stands, the event `run.stuck` says so: look for it at
`/api/events`, or start a flow `on: run.stuck`.

Many servers may run over one database. Put them behind a proxy that ends TLS and limits requests by address.
