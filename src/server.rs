use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use anyhow::Context;
use axum::extract::{FromRequest, FromRequestParts};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{any, get, post};
use axum::{Json, Router};
use log::info;

use crate::api;
use crate::assets;
use crate::auth::{self, Auth, parse_credential};
use crate::cli::{Bind, ServerArgs};
use crate::db::Db;
use crate::error::AppError;

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub auth: Arc<Auth>,
}

/// `axum::extract::Path` with a JSON 422 rejection.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(AppError))]
pub struct ApiPath<T>(pub T);

/// `axum::extract::Query` with a JSON 422 rejection.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(AppError))]
pub struct ApiQuery<T>(pub T);

/// `axum::Json` with a JSON 422 rejection.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(AppError))]
pub struct ApiJson<T>(pub T);

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn api_not_found() -> impl IntoResponse {
    AppError::not_found("Not Found")
}

async fn method_not_allowed() -> impl IntoResponse {
    AppError::status(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed")
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/check", get(auth::check))
        .nest("/api/app", api::routes(state.clone()))
        // Unknown API paths are JSON 404s, not the SPA.
        .route("/api", any(api_not_found))
        .route("/api/", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found))
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(assets::static_handler)
        .with_state(state)
}

pub async fn run(args: ServerArgs) -> anyhow::Result<()> {
    let credential = if args.auth_disabled {
        log::warn!("AUTH_DISABLED is set: authentication is disabled");
        None
    } else {
        let encoded = args
            .auth_credential_b64
            .context("AUTH_CREDENTIAL_B64 is required when authentication is enabled")?;
        Some(parse_credential(&encoded)?)
    };
    let db = Db::open(&args.db.path).await?;
    crate::db::warn_if_outdated(&db).await?;
    let state = AppState {
        db: db.clone(),
        auth: Arc::new(Auth::new(credential)),
    };
    let listener = listen(&args.bind).await?;
    info!("mdviewer running at http://{}", listener.local_addr()?);
    let result = axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("server error");
    db.close().await;
    result
}

async fn listen(bind: &Bind) -> anyhow::Result<tokio::net::TcpListener> {
    match bind {
        Bind::Addr(addr) => tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("failed to bind to {addr}")),
        Bind::AnyInterface(port) => match listen_dual_stack(*port) {
            Ok(listener) => Ok(listener),
            Err(err) => {
                log::warn!("cannot listen on [::]:{port} ({err}); falling back to IPv4 only");
                let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, *port));
                tokio::net::TcpListener::bind(addr)
                    .await
                    .with_context(|| format!("failed to bind to {addr}"))
            }
        },
    }
}

/// `[::]:port` with `IPV6_V6ONLY` off, so it takes IPv4 connections too
/// whatever the OS default is.
fn listen_dual_stack(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    let socket = tokio::net::TcpSocket::new_v6()?;
    socket2::SockRef::from(&socket).set_only_v6(false)?;
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)))?;
    socket.listen(1024)
}

pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    info!("shutting down");
}
