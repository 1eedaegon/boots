//! The routes under `/api`, with a list of them, so that a test can see that
//! access to each one is checked.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Path};
use axum::handler::Handler;
use axum::http::Method;
use axum::routing::{MethodFilter, on};

use serde::Deserialize;

use super::http::Api;

/// What stands in the places of a route: `org`, and `p1`, `p2` and so on.
#[derive(Deserialize)]
#[serde(transparent)]
pub(super) struct Places(HashMap<String, String>);
pub(super) type Given = Path<Places>;

impl Places {
    pub fn org(&self) -> Option<&str> {
        self.0.get("org").map(String::as_str)
    }
}

pub(super) struct Routes {
    pub router: Router<Arc<Api>>,
    /// The method and path of each.
    #[allow(dead_code, reason = "only tests go through it")]
    pub all: Vec<(String, String)>,
}

impl Routes {
    pub fn new() -> Self {
        Self { router: Router::new(), all: Vec::new() }
    }

    /// Has `handler` answer `method` at `/api{path}`.
    pub fn add<H, T>(self, method: &str, path: &str, handler: H) -> Self
    where
        H: Handler<T, Arc<Api>>,
        T: 'static,
    {
        self.put(method, path, handler, None)
    }

    /// The same for bodies of up to `largest` bytes.
    pub fn add_large<H, T>(self, method: &str, path: &str, largest: usize, handler: H) -> Self
    where
        H: Handler<T, Arc<Api>>,
        T: 'static,
    {
        self.put(method, path, handler, Some(largest))
    }

    /// Adds it at `/api{path}` and, if it is `of_org`, at `/api/orgs/{org}{path}` as well.
    pub fn add_for<H, T>(self, of_org: bool, method: &str, path: &str, handler: H) -> Self
    where
        H: Handler<T, Arc<Api>>,
        T: 'static,
    {
        let routes = self.add(method, path, handler.clone());
        if of_org { routes.add(method, &format!("/orgs/{{org}}{path}"), handler) } else { routes }
    }

    fn put<H, T>(mut self, method: &str, path: &str, handler: H, largest: Option<usize>) -> Self
    where
        H: Handler<T, Arc<Api>>,
        T: 'static,
    {
        // `app.yaml` was checked: it names no other methods.
        let filter = Method::from_bytes(method.as_bytes()).ok().and_then(|method| MethodFilter::try_from(method).ok());
        let Some(filter) = filter else {
            return self;
        };
        let mut route = on(filter, handler);
        if let Some(largest) = largest {
            route = route.layer(DefaultBodyLimit::max(largest));
        }
        self.router = self.router.route(&format!("/api{path}"), route);
        self.all.push((method.to_owned(), path.to_owned()));
        self
    }
}

/// What the route has in the place called `name`.
pub(super) fn place<'a>(given: &'a Given, name: &str) -> &'a str {
    given.0.0.get(name).map_or("", String::as_str)
}
