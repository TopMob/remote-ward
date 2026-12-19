use host_server::{HostConfig, RemoteWardHost};
use std::io::IsTerminal;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _timer = core_transport::ScopedTimerPeriod::set(1);

    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info,host_server=debug".into()),
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = HostConfig::default();
    if std::io::stderr().is_terminal() {
        eprintln!(
            "Токен доступа (не включайте в отчёты): {:016x}",
            config.auth_token
        );
    }
    let host = RemoteWardHost::new(config);

    host.run().await.map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}
