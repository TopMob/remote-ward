#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use client_app::{launch_from_args, log_buffer::InAppLogLayer};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _timer = core_transport::ScopedTimerPeriod::set(1);

    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info,client_app=debug".into()),
        ))
        .with(tracing_subscriber::fmt::layer())
        .with(InAppLogLayer)
        .init();

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        protocol = core_protocol::PROTOCOL_VERSION,
        "client build"
    );
    // Если передан адрес хоста в аргументах (например, из launcher.bat 192.168.1.4), сохраняем в конфиг
    let res = launch_from_args().await;
    res.map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}
