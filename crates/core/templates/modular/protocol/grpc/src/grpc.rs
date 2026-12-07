use std::sync::Arc;

use axum::Router;
use tonic::{Request, Response, Status};

use crate::{adapters::EventBus, rpc};

struct Api(Arc<EventBus>);

#[tonic::async_trait]
impl rpc::api_server::Api for Api {
    async fn health(
        &self,
        _: Request<rpc::HealthRequest>,
    ) -> Result<Response<rpc::HealthResponse>, Status> {
        Ok(Response::new(rpc::HealthResponse { healthy: true }))
    }

    async fn publish(
        &self,
        _: Request<rpc::PublishRequest>,
    ) -> Result<Response<rpc::EventEnvelope>, Status> {
        let event = crate::publish_event(self.0.as_ref());
        Ok(Response::new(rpc::EventEnvelope {
            version: event.version,
            event_type: event.event_type,
            data: Some(rpc::EventData {
                message: event.data.message,
            }),
        }))
    }
}

pub(super) fn routes(bus: Arc<EventBus>) -> Router {
    tonic::service::Routes::new(rpc::api_server::ApiServer::new(Api(bus)))
        .into_axum_router()
        .reset_fallback()
}
