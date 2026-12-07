use std::cell::Cell;

use {{project_name_snake}}_core::{DomainEvent, EventPublisher, publish_sample};

#[derive(Default)]
struct Recorder(Cell<Option<DomainEvent>>);

impl EventPublisher for Recorder {
    fn publish(&self, event: DomainEvent) {
        self.0.set(Some(event));
    }
}

#[test]
fn publishes_the_domain_event_through_the_port() {
    let recorder = Recorder::default();
    publish_sample(&recorder);
    assert_eq!(recorder.0.get(), Some(DomainEvent::Published));
}
