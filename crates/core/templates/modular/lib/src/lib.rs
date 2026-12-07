use {{project_name_snake}}_core::DomainEvent;

#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
pub struct Health {
    pub healthy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
{{graphql_object}}
pub struct EventEnvelope {
    pub version: u32,
    pub event_type: String,
    pub data: EventData,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
{{graphql_object}}
pub struct EventData {
    pub message: String,
}

impl EventEnvelope {
    pub fn stream_lagged() -> Self {
        Self {
            version: 1,
            event_type: "lagged".into(),
            data: EventData {
                message: "some events were missed".into(),
            },
        }
    }
}

impl From<DomainEvent> for EventEnvelope {
    fn from(event: DomainEvent) -> Self {
        match event {
            DomainEvent::Published => Self {
                version: 1,
                event_type: "published".into(),
                data: EventData { message: "sample".into() },
            },
        }
    }
}
