# Browser tests

```sh
npm --prefix frontend install
cd e2e
npm install
npx playwright install chromium
npm test
```

Playwright starts the API on port 8080 and Vite on port 3000. The backend command uses `cargo watch`.

The test cases expect login and board pages, role enforcement, and test data. Wire these up before running the full suite against the scaffold.

| Command | Output |
| --- | --- |
| `npm run test:ui` | Playwright UI |
| `npm run test:headed` | Browser window |
| `npm run report` | HTML report |

Output files: `playwright-report/`, `test-results/`, `test-results.json`.
