use std::sync::Arc;

use axum::{Router, extract::State, response::Sse, routing::get};

use crate::adapters::EventBus;

pub(super) fn routes(bus: Arc<EventBus>) -> Router {
    Router::new().route("/events", get(events)).with_state(bus)
}

async fn events(State(bus): State<Arc<EventBus>>) -> impl axum::response::IntoResponse {
    Sse::new({{project_name_snake}}_stream::events(bus.0.subscribe()))
        .keep_alive(axum::response::sse::KeepAlive::default())
}
