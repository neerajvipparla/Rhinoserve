//! The dashboard, JSON API and deploy pipeline.

pub mod account;
pub mod alerts;
pub mod api;
#[cfg(test)]
mod api_tests;
#[cfg(test)]
mod auth_tests;
pub mod background;
pub mod background_ui;
pub mod caddy;
pub mod charts;
pub mod domaincheck;
pub mod deploy;
pub mod doppler;
pub mod fit;
pub mod hooks;
pub mod https;
pub mod https_ui;
pub mod jobs;
pub mod kept;
pub mod logs;
pub mod monitor;
pub mod poller;
pub mod ports;
pub mod previews;
pub mod routes;
pub mod setup;
#[cfg(test)]
mod setup_tests;
pub mod source_ui;
pub mod sources;
#[cfg(test)]
mod sources_tests;
pub mod state;
pub mod tokens;
pub mod tools;
pub mod ui;
pub mod uploads;
pub mod views;

use anyhow::{Context, Result};
use rhinoserve_proxy::{DASHBOARD, Upstream};
use state::AppState;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;

/// After a shutdown signal, servers get this long to finish requests. Open SSE log streams
/// and WebSockets would otherwise keep them waiting forever.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Serve the dashboard (and the proxy, if `opts.proxy_bind` is set) until Ctrl-C or SIGTERM,
/// then stop every app this process started.
pub async fn serve(state: AppState, bind: SocketAddr) -> Result<()> {
    rhinoserve_proxy::raise_open_files_limit();
    deploy::reconcile(&state).await;

    let dashboard = TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    tracing::info!("dashboard listening on http://{bind}");
    for host in https::dashboard_hosts(&state) {
        let port = dashboard.local_addr()?.port();
        state.proxy.set_upstream(DASHBOARD, Some(Upstream::new(0, port)), None);
        tracing::info!("dashboard also served through the proxy on host {host}");
    }
    if state.opts.trust_local_proxy {
        state.proxy.trust_local_forwarding(true);
    }
    // The proxy can move later, without a restart, when HTTPS is turned on or off.
    https::startup(&state).await?;

    // Projects with a fixed public port get their listeners now (failures are logged and shown on
    // the project page; they never stop rhinoserve from starting).
    if state.opts.proxy_bind.is_some() {
        ports::sync(&state).await;
    }

    let (stop_tx, stop_rx) = watch::channel(false);
    let shutting_down = state.clone();
    let stopping = tokio::spawn(async move {
        shutdown_signal().await;
        let _ = stop_tx.send(true);
        shutting_down.proxy_ctl.shutdown();
        // At once, not when the servers have ended: an open log page keeps those going for a while,
        // and a build that ends meanwhile would let the next deploy begin.
        deploy::stop_builds(&shutting_down).await;
    });
    if let Some(interval) = state.opts.poll_interval {
        tokio::spawn(poller::run(state.clone(), interval, stop_rx.clone()));
    }
    tokio::spawn(monitor::run(state.clone(), stop_rx.clone()));
    tokio::spawn(jobs::run(state.clone(), stop_rx.clone()));
    tokio::spawn(fit::run(state.clone(), stop_rx.clone()));
    if let Some(interval) = state.opts.check_interval {
        tokio::spawn(monitor::run_checks(state.clone(), interval, stop_rx.clone()));
    }

    let dashboard_server = with_deadline(
        state.proxy.clone().serve_router(dashboard, routes::router(state.clone()), stopped(stop_rx.clone())),
        stop_rx.clone(),
    );
    let proxy_server = async {
        with_deadline(
            async {
                state.proxy_ctl.wait().await;
                Ok(())
            },
            stop_rx.clone(),
        )
        .await
    };
    let served = tokio::try_join!(dashboard_server, proxy_server);
    match &served {
        Ok(_) => stopping.await?,
        // A server broke down; nobody asked rhinoserve to stop.
        Err(_) => deploy::stop_builds(&state).await,
    }
    served?;

    if state.runner.survives_restart() {
        tracing::info!("shutting down: apps keep running and will be adopted on the next start");
    } else {
        tracing::info!("shutting down: stopping apps");
        state.runner.stop_all().await;
    }
    Ok(())
}

async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// Run `server`; once shutdown is signalled give it `SHUTDOWN_GRACE` and then give up on it.
async fn with_deadline(
    server: impl Future<Output = std::io::Result<()>>,
    rx: watch::Receiver<bool>,
) -> Result<()> {
    tokio::select! {
        result = server => result.map_err(Into::into),
        _ = async {
            stopped(rx).await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => {
            tracing::warn!("closing connections that were still open after {}s", SHUTDOWN_GRACE.as_secs());
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("installing SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}
