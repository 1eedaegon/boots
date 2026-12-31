# Changelog

## [Unreleased]

## [0.2.2](https://github.com/1eedaegon/boots/compare/boots-core-v0.2.1...boots-core-v0.2.2) - 2026-12-31

### Added

- add structured logs, metrics and a readiness route
- remove old runs, keys and events as app.yaml says
- record what organizations use, for limits and billing
- let an organization sign its members in with its own OpenID Connect provider
- sign in with OpenID Connect providers such as Google
- reset passwords, confirm addresses and invite by mail
- send mail from flows, over SMTP or a sender of the app
- API keys for programs
- organizations with members, grades and invitations
- let webhooks start flows
- add boots upgrade to replace the engine in existing apps

### Fixed

- ask a provider once per sign-in, and keep unconfirmed accounts out of organizations
- name what the settings of the native plugins need
- end what an account made before its address was confirmed, and limit mail
- print mail only when SMTP_URL is `print`, as boots dev sets it
- end API keys and invitations for good, found in review
- close gaps between organizations found in review

### Other

- correct comments and messages after review
- do not assume that every summing call gets the lock
- use plain wording in comments, messages and test names
- use plain wording in the README files and the guide
- a handler is not given the email that a provider names
- Merge branch 'account-mail' into oidc
- wait for the request and not for a time
- do not wait for ever
- Merge branch 'api-keys' into mail
- Merge branch 'organizations' into api-keys

## [0.2.1](https://github.com/1eedaegon/boots/compare/boots-core-v0.2.0...boots-core-v0.2.1) - 2026-12-28

### Added

- deploy to AWS, Vercel with Supabase, or Cloudflare
- choose the PostgreSQL version and where the app runs
- one command makes a backend and its web, desktop and mobile apps
- deploy the API with Compose, Helm, Kustomize or systemd
- bootstrap modular workspaces and shared API contracts

### Other

- trim boilerplate and document the actual sample routes
- streamline docs and update build tooling

## [0.2.0](https://github.com/1eedaegon/boots/compare/boots-core-v0.1.4...boots-core-v0.2.0) - 2026-01-20

### Added

- add sample board service into template
- add base application setup for service/cli/libs

### Other

- cargo lint
- lint and clippy
- update readme
- update license link on readme
- update readme for others

## [0.1.4](https://github.com/1eedaegon/boots/compare/boots-core-v0.1.3...boots-core-v0.1.4) - 2025-10-02

### Fixed

- update for openssl and platform build

### Other

- Merge branch 'main' into release-plz-2025-10-02T18-43-12Z
- release v0.1.3

## [0.1.3](https://github.com/1eedaegon/boots/compare/boots-core-v0.1.2...boots-core-v0.1.3) - 2025-10-02

### Fixed
- update for openssl and platform build

### Other

- update how to use binary

## [0.1.2](https://github.com/1eedaegon/boots/compare/boots-core-v0.1.1...boots-core-v0.1.2) - 2025-10-02

### Other

- fix crates badge path

## [0.1.1](https://github.com/1eedaegon/boots/compare/boots-core-v0.1.0...boots-core-v0.1.1) - 2025-10-02

### Fixed

- update docs for crates
