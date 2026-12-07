#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let address = std::env::var("BIND_ADDRESS").unwrap_or_else(|_| "127.0.0.1:8080".to_owned());
    let listener = tokio::net::TcpListener::bind(address).await?;
    eprintln!("Listening on {}", listener.local_addr()?);
    axum::serve(listener, {{project_name_snake}}_api::router()).await?;
    Ok(())
}
