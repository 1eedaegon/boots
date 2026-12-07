use {{project_name_snake}}_core::DomainEvent;
use {{project_name_snake}}_lib::EventEnvelope;

use axum::response::sse::Event;
use tokio::sync::broadcast;
use tokio_stream::{Stream, StreamExt, wrappers::BroadcastStream};

pub fn events(
    receiver: broadcast::Receiver<DomainEvent>,
) -> impl Stream<Item = Result<Event, serde_json::Error>> {
    BroadcastStream::new(receiver).map(|event| {
        let envelope = match event {
            Ok(event) => EventEnvelope::from(event),
            Err(_) => EventEnvelope::stream_lagged(),
        };
        let data = serde_json::to_string(&envelope)?;
        Ok(Event::default().event(&envelope.event_type).data(data))
    })
}
