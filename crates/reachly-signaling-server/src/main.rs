use std::net::SocketAddr;

use reachly_signaling_server::config::TurnConfig;
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let addr: SocketAddr = std::env::var("REACHLY_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_string())
        .parse()?;

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let hub = match TurnConfig::from_env_result()? {
        Some(turn) => Hub::with_turn(turn),
        None => Hub::new(),
    };
    tracing::info!(%addr, "signaling server listening");
    axum::serve(listener, router(AppState::new(hub))).await?;
    Ok(())
}
