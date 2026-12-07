use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use {{project_name_snake}}_api::{router, rpc};

#[tokio::test]
async fn grpc_and_http_share_the_listener() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router()).await.unwrap() });

    let mut client = rpc::api_client::ApiClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    assert!(
        client
            .health(rpc::HealthRequest {})
            .await
            .unwrap()
            .into_inner()
            .healthy
    );
    let event = client
        .publish(rpc::PublishRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!((event.version, event.event_type.as_str()), (1, "published"));
    assert_eq!(event.data.unwrap().message, "sample");

    assert!(
        http_status(address, "/health")
            .await
            .starts_with("HTTP/1.1 200")
    );
    assert!(
        http_status(address, "/missing")
            .await
            .starts_with("HTTP/1.1 404")
    );
    server.abort();
}

async fn http_status(address: std::net::SocketAddr, path: &str) -> String {
    let mut http = TcpStream::connect(address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    http.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    http.read_to_string(&mut response).await.unwrap();
    response
}
