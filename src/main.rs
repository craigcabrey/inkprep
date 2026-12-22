use std::env;
use std::net::SocketAddr;
use std::sync::Arc;

use inkprep::auth::{AuthMode, AuthState};
use inkprep::server::{AppState, build_app_router, build_health_router};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let listen_addr: SocketAddr = env::var("LISTEN_ADDR")
        .unwrap_or_else(|_| "[::]:8080".to_owned())
        .parse()
        .expect("LISTEN_ADDR must be a valid socket address");

    let health_addr: SocketAddr = env::var("HEALTH_ADDR")
        .unwrap_or_else(|_| "[::]:8081".to_owned())
        .parse()
        .expect("HEALTH_ADDR must be a valid socket address");

    let max_concurrency: usize = env::var("MAX_CONCURRENCY")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .max(1);

    let auth_mode = AuthMode::from_env();
    match &auth_mode {
        AuthMode::Disabled => {
            warn!("Cloudflare Access verification is DISABLED (REQUIRE_CF_ACCESS=false)");
        }
        AuthMode::Unconfigured => {
            warn!(
                "Cloudflare Access is UNCONFIGURED; app will fail closed with HTTP 503 until CF_ACCESS_TEAM_DOMAIN and CF_ACCESS_AUD are set"
            );
        }
        AuthMode::Enforced { team_domain, .. } => {
            info!(
                team_domain = %team_domain,
                aud_configured = true,
                "Cloudflare Access JWT verification enabled"
            );
        }
    }

    let app_state = AppState::new(Arc::new(AuthState::new(auth_mode)), max_concurrency);
    let app_router = build_app_router(app_state);
    let health_router = build_health_router();

    let app_listener = TcpListener::bind(listen_addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind app listener on {listen_addr}: {e}"));
    let health_listener = TcpListener::bind(health_addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind health listener on {health_addr}: {e}"));

    info!(%listen_addr, %health_addr, max_concurrency, "InkPrep server started");

    let (shutdown_tx, mut shutdown_rx_app) = watch::channel(false);
    let mut shutdown_rx_health = shutdown_rx_app.clone();

    let signal_task = tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    let app_server = axum::serve(app_listener, app_router).with_graceful_shutdown(async move {
        let _ = shutdown_rx_app.changed().await;
    });

    let health_server =
        axum::serve(health_listener, health_router).with_graceful_shutdown(async move {
            let _ = shutdown_rx_health.changed().await;
        });

    let (app_res, health_res) = tokio::join!(app_server, health_server);
    signal_task.abort();

    if let Err(err) = app_res {
        error!(error = %err, "app server exited with error");
    }
    if let Err(err) = health_res {
        error!(error = %err, "health server exited with error");
    }
    info!("InkPrep server stopped");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => info!("received SIGINT, shutting down"),
        () = terminate => info!("received SIGTERM, shutting down"),
    }
}
