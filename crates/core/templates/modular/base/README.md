# {{project_name}}

```sh
boots doctor
boots plan
boots build
boots test
```

- Targets: `boots.toml`
- Integration tests: `tests/tests/`
- Native Tauri tests: `boots test --native`
- API: `cargo run -p {{project_name}}-api` (port 8080, if selected)
- API deployment: `deploy/` and `boots deploy --help`
- API and event schemas: `contracts/`
- Frontend dev server: `npm install && npm run dev` from the app directory
