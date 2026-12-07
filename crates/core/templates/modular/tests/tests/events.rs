use std::time::Duration;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use tower::ServiceExt;

#[tokio::test]
async fn publishing_over_http_delivers_an_sse_event() {
    let app = {{project_name_snake}}_api::router();
    let subscription = app
        .clone()
        .oneshot(Request::get("/events").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        subscription.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );

    let publication = app
        .oneshot(Request::post("/publish").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(publication.status(), StatusCode::ACCEPTED);

    let receipt = axum::body::to_bytes(publication.into_body(), 4096)
        .await
        .unwrap();
    let receipt: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
    let mut body = subscription.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .expect("event arrived")
        .unwrap()
        .unwrap();
    let data = frame.into_data().unwrap();
    let data = std::str::from_utf8(&data).unwrap();
    assert!(data.contains("event: published"));
    let json = data
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    let event: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(event, receipt);
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../contracts/event.schema.json")).unwrap();
    assert_eq!(event, schema["examples"][0]);
}
