# Board layout

| Path | Contents |
| --- | --- |
| `frontend/` | React app |
| `crates/api/` | Axum routes and sample handlers |
| `crates/runtime/` | HTTP server |
| `crates/core/src/board/` | Models and permission checks |
| `crates/persistence/` | Store scaffold and migration directory |
| `docker-compose.yml` | PostgreSQL, MinIO, API, and frontend services |
| `e2e/` | Playwright fixtures and test cases |

The domain permission functions are separate from the HTTP handlers.

| Operation | Admin | Writer | Reader |
| --- | --- | --- | --- |
| Create post | Yes | Yes | No |
| Edit or delete post | Any | Own | No |
| Create comment | Yes | Yes | Yes |
| Edit or delete comment | Any | No | Own |
| Delete file | Any | Own | Own |
