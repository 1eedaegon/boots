use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[tokio::test]
async fn graphql_executes_query_and_mutation() {
    assert_eq!(
        execute("/graphql", "{ health }").await,
        json!({"data": {"health": true}})
    );
    assert_eq!(
        execute(
            "/api/graphql",
            "mutation { publish { version eventType data { message } } }"
        )
        .await,
        json!({"data": {"publish": {"version": 1, "eventType": "published", "data": {"message": "sample"}}}})
    );
}

async fn execute(path: &str, query: &str) -> Value {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(json!({"query": query}).to_string()))
        .unwrap();
    let response = {{project_name_snake}}_api::router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}
