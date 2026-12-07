use std::sync::Arc;

use async_graphql::{Context, EmptySubscription, Object, Request, Response, Schema};
use axum::{Json, Router, extract::State, routing::post};

use {{project_name_snake}}_lib::EventEnvelope;

use crate::adapters::EventBus;

struct Query;

#[Object]
impl Query {
    async fn health(&self) -> bool {
        true
    }
}

struct Mutation;

#[Object]
impl Mutation {
    async fn publish(&self, ctx: &Context<'_>) -> async_graphql::Result<EventEnvelope> {
        let bus = ctx.data::<Arc<EventBus>>()?;
        Ok(crate::publish_event(bus.as_ref()))
    }
}

type ApiSchema = Schema<Query, Mutation, EmptySubscription>;

pub(super) fn routes(bus: Arc<EventBus>) -> Router {
    let schema = Schema::build(Query, Mutation, EmptySubscription)
        .data(bus)
        .limit_depth(8)
        .limit_complexity(64)
        .finish();
    Router::new()
        .route("/graphql", post(execute))
        .with_state(schema)
}

async fn execute(State(schema): State<ApiSchema>, Json(request): Json<Request>) -> Json<Response> {
    Json(schema.execute(request).await)
}
