use {{project_name_snake}}_core::{DomainEvent, EventPublisher, publish_sample};

struct PrintEvent;

impl EventPublisher for PrintEvent {
    fn publish(&self, event: DomainEvent) {
        println!("{event:?}");
    }
}

fn main() {
    publish_sample(&PrintEvent);
}
