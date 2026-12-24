mod jobs;
mod media;
mod net;

use anyhow::{Context, Result};
use axum::{Json, Router, extract::{Path, Request, State}, http::{StatusCode, header::AUTHORIZATION}, middleware::{self, Next}, response::{IntoResponse, Response}, routing::get};
use jobs::{Job, Queue, Removal};
use media::Media;
use serde::Deserialize;
use std::{path::PathBuf, sync::Arc, time::Duration};
use url::Url;

#[derive(Clone)]
pub struct Config {
    pub jellyfin: String,
    pub jellyfin_key: Option<String>,
    pub library: PathBuf,
    pub data: PathBuf,
    pub min_free: u64,
    pub allow_private: bool,
}

#[derive(Clone)]
struct App { queue: Arc<Queue>, jellyfin: reqwest::Client, base: String }

struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response { (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response() }
}
impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("{e:#}");
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, "erro interno".into())
    }
}

#[derive(Deserialize)]
struct NewImport { url: String, media: Media }

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JellyfinUser { policy: Policy }
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Policy { is_administrator: bool }

/// Aceita só administradores do Jellyfin: o próprio Jellyfin confere o token a cada chamada.
async fn require_admin(State(app): State<App>, req: Request, next: Next) -> Result<Response, ApiError> {
    let denied = || ApiError(StatusCode::UNAUTHORIZED, "entre com sua conta do Jellyfin".into());
    let down = |_| ApiError(StatusCode::BAD_GATEWAY, "o Jellyfin não respondeu".into());
    let auth = req.headers().get(AUTHORIZATION).cloned().ok_or_else(denied)?;
    let res = app.jellyfin.get(format!("{}/Users/Me", app.base)).header(AUTHORIZATION, auth).send().await.map_err(down)?;
    if res.status().is_client_error() { return Err(denied()); }
    let user: JellyfinUser = res.error_for_status().map_err(down)?.json().await.map_err(down)?;
    if !user.policy.is_administrator {
        return Err(ApiError(StatusCode::FORBIDDEN, "só administradores podem importar".into()));
    }
    Ok(next.run(req).await)
}

fn router(app: App, allow_private: bool) -> Router {
    let create = move |State(app): State<App>, Json(new): Json<NewImport>| async move {
        let bad = |e: String| ApiError(StatusCode::BAD_REQUEST, e);
        if new.url.trim_start().to_ascii_lowercase().starts_with("magnet:") {
            return Err(bad("torrent está desligado neste servidor".into()));
        }
        let url = Url::parse(new.url.trim()).map_err(|_| bad("link inválido".into()))?;
        net::check_url(&url, allow_private).map_err(bad)?;
        new.media.validate().map_err(bad)?;
        Ok::<_, ApiError>((StatusCode::CREATED, Json(app.queue.add(url, new.media)?)))
    };
    let missing = || ApiError(StatusCode::NOT_FOUND, "importação não encontrada".into());
    let one = move |State(app): State<App>, Path(id): Path<String>| async move { app.queue.get(&id).map(Json).ok_or_else(missing) };
    let remove = move |State(app): State<App>, Path(id): Path<String>| async move {
        match app.queue.remove(&id)? {
            Removal::Cancelled | Removal::Removed => Ok(StatusCode::NO_CONTENT),
            Removal::Busy => Err(ApiError(StatusCode::CONFLICT, "o arquivo já está sendo salvo na biblioteca".into())),
            Removal::NotFound => Err(missing()),
        }
    };
    Router::new()
        .route("/autoflix/imports", get(|State(app): State<App>| async move { Json::<Vec<Job>>(app.queue.list()) }).post(create))
        .route("/autoflix/imports/{id}", get(one).delete(remove))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_admin))
        .route("/autoflix/health", get(|| async { "ok" }))
        .with_state(app)
}

fn build(cfg: Config) -> Result<(Router, Arc<Queue>)> {
    let jellyfin = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(15)).build()?;
    let (base, allow_private) = (cfg.jellyfin.clone(), cfg.allow_private);
    let queue = Queue::open(cfg, jellyfin.clone())?;
    Ok((router(App { queue: queue.clone(), jellyfin, base }, allow_private), queue))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().init();
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let cfg = Config {
        jellyfin: var("JELLYFIN_URL").context("defina JELLYFIN_URL")?.trim_end_matches('/').into(),
        jellyfin_key: var("JELLYFIN_API_KEY"),
        library: var("LIBRARY_PATH").context("defina LIBRARY_PATH")?.into(),
        data: var("DATA_PATH").context("defina DATA_PATH")?.into(),
        min_free: var("MIN_FREE_GB").map_or(Ok(30), |v| v.parse::<u64>()).context("MIN_FREE_GB inválido")? << 30,
        allow_private: var("ALLOW_PRIVATE_HOSTS").as_deref() == Some("true"),
    };
    if cfg.allow_private { tracing::warn!("ALLOW_PRIVATE_HOSTS ligado: use só em testes"); }
    let (app, queue) = build(cfg)?;
    let listener = tokio::net::TcpListener::bind(var("LISTEN").unwrap_or("0.0.0.0:8097".into())).await?;
    tracing::info!("ouvindo em {}", listener.local_addr()?);
    tokio::spawn(queue.run());
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} } })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
