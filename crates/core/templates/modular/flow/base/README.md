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

- Server and web app: one image, `boots deploy --backend compose` (or `helm`, `kustomize`). Compose reads
  `deploy/.env`; on Kubernetes put the settings in a secret: `kubectl create secret generic {{project_name}}-env --from-env-file=deploy/.env`.
- Desktop and mobile: set the server's address in `apps/client/web/.env.native`, then `boots build --component desktop --release`.

When a step is left half done and nobody can tell how it stands, the event `run.stuck` says so: look for it at
`/api/events`, or start a flow `on: run.stuck`.

Many servers may run over one database. Put them behind a proxy that ends TLS and limits requests by address.
