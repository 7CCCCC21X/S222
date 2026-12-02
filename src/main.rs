//! Spread Radar: finds price gaps between Predict (predict.fun) and Polymarket
//! on the markets both list, and serves a dashboard of them.

mod api;
mod arb;
mod config;
mod depth;
mod http;
mod model;
mod polymarket;
mod predict;
mod scanner;
#[cfg(test)]
mod tests;
mod translate;

use std::io::IsTerminal;
use std::net::SocketAddr;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::scanner::App;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        // Colour codes only help in a terminal; a log collector shows them as noise.
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    // reqwest is built without a bundled TLS backend choice; pick ring once, up front.
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("a TLS crypto provider was already installed"))?;

    let cfg = Config::from_env();
    tracing::info!(
        network = cfg.network(),
        predict = %cfg.predict_base,
        api_key = cfg.predict_api_key.is_some(),
        scan_secs = cfg.scan_interval.as_secs(),
        catalog_secs = cfg.catalog_interval.as_secs(),
        "starting spread-radar {}",
        env!("CARGO_PKG_VERSION")
    );
    let port = cfg.port;
    let app = App::new(cfg);
    app.spawn();

    // Listen on every interface: a container's port is reached from outside it.
    let address = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on {address}"))?;
    tracing::info!("listening on http://{address}");
    axum::serve(listener, api::router(app))
        .with_graceful_shutdown(shutdown())
        .await
        .context("server failed")?;
    Ok(())
}

/// Resolves when the process is asked to stop, so requests in flight can finish.
async fn shutdown() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}
