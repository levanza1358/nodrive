//! The binary: configuration, the startup sequence, the hourly cache sweep, and the listener.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use nodrive_server::config::Config;
use nodrive_server::router::app;
use nodrive_server::server::AppState;

#[tokio::main]
async fn main() {
    let cfg = Config::from_env();
    let addr = cfg.listen_addr.clone();
    let data_dir = cfg.data_dir.clone();
    let state_dir = cfg.state_dir.clone();
    let state = match AppState::new(cfg) {
        Ok(state) => Arc::new(state),
        Err(e) => {
            eprintln!("nodrive-server: {e}");
            std::process::exit(1);
        }
    };
    println!("NoDrive listening on http://{addr} (data: {data_dir}, state: {state_dir})");

    let sweeper = {
        let state = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(3600));
            // The first tick fires immediately; skip it so startup is not doing cache work.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                {
                    let _guard = state.upload.lock().await;
                    state.cleanup_uploads();
                }
                // Both are cache sweeps: they touch only their own directories, never the metadata,
                // so they must not hold the write lock every upload waits on.
                state.cleanup_blocks();
                state.cleanup_index();
            }
        })
    };

    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("nodrive-server: cannot listen on {addr}: {e}");
            std::process::exit(1);
        }
    };
    let service = app(state.clone());
    if let Err(e) = axum::serve(
        listener,
        service.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    {
        eprintln!("nodrive-server: {e}");
    }
    sweeper.abort();
}

/// Ctrl-C on both platforms, plus SIGTERM on Unix so a service manager stops cleanly.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
