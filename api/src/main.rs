mod convert_queue;
mod converter;
mod jellyfin;
mod jobs;
mod media;
mod net;
mod versions;

use anyhow::{Context, Result};
use axum::{Json, Router, extract::{Path, Request, State}, http::{StatusCode, header::AUTHORIZATION}, middleware::{self, Next}, response::{IntoResponse, Response}, routing::{get, post}};
use jellyfin::Jellyfin;
use jobs::{Job, Queue, Removal};
use media::Media;
use serde::Deserialize;
use std::{path::PathBuf, sync::Arc, time::Duration};
use url::Url;
use versions::Kind;

#[derive(Clone)]
pub struct Config {
    pub jellyfin: String,
    pub jellyfin_key: Option<String>,
    pub library: PathBuf,
    pub data: PathBuf,
    pub min_free: u64,
    pub allow_private: bool,
    /// Endereço do conversor; sem ele, só o original é guardado.
    pub converter: Option<String>,
    /// Pausa antes de tentar de novo uma conversão que não pôde andar.
    pub retry: Duration,
    /// A pasta `library`, no caminho que o Jellyfin enxerga.
    pub jellyfin_library: String,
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
struct NewImport { url: String, media: Media, #[serde(default)] versions: Vec<Kind> }
#[derive(Deserialize)]
struct Link { url: String }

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
    let bad = |e: String| ApiError(StatusCode::BAD_REQUEST, e);
    let link = move |text: &str| {
        if text.trim_start().to_ascii_lowercase().starts_with("magnet:") {
            return Err(bad("torrent está desligado neste servidor".into()));
        }
        let url = Url::parse(text.trim()).map_err(|_| bad("link inválido".into()))?;
        net::check_url(&url, allow_private).map_err(bad)?;
        Ok(url)
    };
    let create = move |State(app): State<App>, Json(new): Json<NewImport>| async move {
        let url = link(&new.url)?;
        new.media.validate().map_err(bad)?;
        if !new.versions.is_empty() && app.queue.cfg.converter.is_none() {
            return Err(bad("este servidor não faz versões menores".into()));
        }
        Ok::<_, ApiError>((StatusCode::CREATED, Json(app.queue.add(url, new.media, &new.versions)?)))
    };
    // Quanto as versões menores ocupariam, antes de importar. Sem resposta para um link não é erro.
    let estimate = move |State(app): State<App>, Json(new): Json<Link>| async move {
        let url = link(&new.url)?;
        let measured = app.queue.peek(url).await.unwrap_or_else(|_| None);
        let versions: Vec<_> = measured.iter().flat_map(|(p, _)| Kind::ALL.map(|k| match k.pointless(p) {
            Some(why) => serde_json::json!({ "kind": k, "skipped": why }),
            None => serde_json::json!({ "kind": k, "size": k.estimate(p) }),
        })).collect();
        Ok::<_, ApiError>(Json(serde_json::json!({
            "available": app.queue.cfg.converter.is_some(),
            "original": measured.and_then(|m| m.1), "versions": versions,
        })))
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
        .route("/autoflix/estimate", post(estimate))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_admin))
        .route("/autoflix/health", get(|| async { "ok" }))
        .with_state(app)
}

fn build(cfg: Config) -> Result<(Router, Arc<Queue>)> {
    let jellyfin = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(15)).build()?;
    let (base, allow_private) = (cfg.jellyfin.clone(), cfg.allow_private);
    let service = Jellyfin { http: jellyfin.clone(), base: base.clone(), key: cfg.jellyfin_key.clone(), library: cfg.jellyfin_library.clone() };
    let queue = Queue::open(cfg, service)?;
    Ok((router(App { queue: queue.clone(), jellyfin, base }, allow_private), queue))
}

async fn serve(app: Router, listen: String) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!("ouvindo em {}", listener.local_addr()?);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} } })
        .await?;
    Ok(())
}

/// Repete de tempos em tempos para alcançar usuários criados depois.
async fn keep_live_conversion_off(jellyfin: Jellyfin) {
    loop {
        let wait = match jellyfin.forbid_live_conversion().await {
            Ok(n) => { if n > 0 { tracing::info!("conversão ao vivo desligada para {n} usuário(s)"); } 600 }
            Err(e) => { tracing::warn!("não conferi a conversão ao vivo: {e:#}"); 30 }
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().init();
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let library: PathBuf = var("LIBRARY_PATH").context("defina LIBRARY_PATH")?.into();
    let data: PathBuf = var("DATA_PATH").context("defina DATA_PATH")?.into();
    if std::env::args().nth(1).as_deref() == Some("converter") {
        let bin = var("FFMPEG_DIR").unwrap_or("/usr/lib/jellyfin-ffmpeg".into()).into();
        let preset = var("X264_PRESET").unwrap_or("faster".into());
        let app = converter::Converter::new(library, data.join("staging"), bin, preset).router();
        return serve(app, var("LISTEN").unwrap_or("0.0.0.0:8098".into())).await;
    }
    let cfg = Config {
        jellyfin: var("JELLYFIN_URL").context("defina JELLYFIN_URL")?.trim_end_matches('/').into(),
        jellyfin_key: var("JELLYFIN_API_KEY"),
        jellyfin_library: var("JELLYFIN_LIBRARY_PATH").unwrap_or("/media".into()).trim_end_matches('/').into(),
        library, data,
        converter: var("CONVERTER_URL").map(|u| u.trim_end_matches('/').into()),
        retry: Duration::from_secs(30),
        min_free: var("MIN_FREE_GB").map_or(Ok(30), |v| v.parse::<u64>()).context("MIN_FREE_GB inválido")? << 30,
        allow_private: var("ALLOW_PRIVATE_HOSTS").as_deref() == Some("true"),
    };
    if cfg.allow_private { tracing::warn!("ALLOW_PRIVATE_HOSTS ligado: use só em testes"); }
    let (app, queue) = build(cfg)?;
    if var("ALLOW_LIVE_CONVERSION").as_deref() != Some("true") { tokio::spawn(keep_live_conversion_off(queue.jellyfin.clone())); }
    tokio::spawn(queue.clone().run_conversions());
    tokio::spawn(queue.run());
    serve(app, var("LISTEN").unwrap_or("0.0.0.0:8097".into())).await
}

#[cfg(test)]
mod tests;
