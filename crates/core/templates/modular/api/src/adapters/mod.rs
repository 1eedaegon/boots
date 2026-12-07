use std::sync::Arc;

use {{project_name_snake}}_core::{DomainEvent, EventPublisher};

use tokio::sync::broadcast;

const EVENT_CAPACITY: usize = 64;

pub(super) fn event_bus() -> Arc<EventBus> {
    Arc::new(EventBus(broadcast::channel(EVENT_CAPACITY).0))
}

pub(super) struct EventBus(pub(super) broadcast::Sender<DomainEvent>);

impl EventPublisher for EventBus {
    fn publish(&self, event: DomainEvent) {
        // The sample delivers events to live subscribers only.
        let _ = self.0.send(event);
    }
}
