# Board API

Base URL: `http://localhost:8080`

| Method | Route | JSON fields |
| --- | --- | --- |
| GET | `/health`, `/api/health` | |
| GET | `/metrics` | |
| GET | `/api/posts`, `/api/posts/{id}` | |
| POST | `/api/posts` | `title`, `content` |
| PUT | `/api/posts/{id}` | `title`, `content` |
| DELETE | `/api/posts/{id}` | |
| GET | `/api/posts/{id}/comments` | |
| POST | `/api/posts/{id}/comments` | `content` |
| PUT | `/api/comments/{id}` | `content` |
| DELETE | `/api/comments/{id}` | |
| POST | `/api/auth/login` | `email`, `password` |
| POST | `/api/auth/logout` | |
| GET | `/api/auth/me` | |

Post, comment, and auth handlers return sample responses. Persistence and auth middleware need implementation. Routes live in [`routes.rs`](../crates/api/src/routes.rs).
