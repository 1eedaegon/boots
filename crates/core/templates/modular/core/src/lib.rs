#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainEvent {
    Published,
}

pub trait EventPublisher {
    fn publish(&self, event: DomainEvent);
}

pub fn publish_sample(publisher: &impl EventPublisher) -> DomainEvent {
    let event = DomainEvent::Published;
    publisher.publish(event);
    event
}
