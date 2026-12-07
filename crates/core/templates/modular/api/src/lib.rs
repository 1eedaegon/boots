mod adapters;{{api_protocol_modules}}

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use std::sync::Arc;

use {{project_name_snake}}_lib::{EventEnvelope, Health};

use adapters::{EventBus, event_bus};

pub fn router() -> Router {
    let bus = event_bus();
    let routes = Router::new()
        .route("/health", get(|| async { Json(Health { healthy: true }) }))
        .route("/publish", post(publish))
        .with_state(bus.clone()){{api_http_routes}};
    Router::new().nest("/api", routes.clone()).merge(routes){{api_grpc_routes}}
}

async fn publish(State(bus): State<Arc<EventBus>>) -> (StatusCode, Json<EventEnvelope>) {
    (StatusCode::ACCEPTED, Json(publish_event(bus.as_ref())))
}

fn publish_event(bus: &EventBus) -> EventEnvelope {
    {{project_name_snake}}_core::publish_sample(bus).into()
}
