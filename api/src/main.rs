mod anime;
mod backup;
mod carry;
mod convert_queue;
mod converter;
mod drive;
mod finder;
mod follow;
mod jellyfin;
mod jobs;
mod library;
mod loans;
mod media;
mod net;
mod release;
mod retag;
mod subtitles;
mod tmdb;
mod torrents;
mod uploads;
mod versions;

use anyhow::{Context, Result};
use axum::{Json, Router, body::{Body, Bytes}, extract::{DefaultBodyLimit, Path, Query, Request, State}, http::{StatusCode, header::AUTHORIZATION}, middleware::{self, Next}, response::{IntoResponse, Response}, routing::{get, post, put}};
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
    /// Quanto os downloads e as conversões em andamento ocupam juntos, no máximo.
    pub max_staging: u64,
    pub allow_private: bool,
    /// Endereço do conversor; sem ele, só o original é guardado.
    pub converter: Option<String>,
    /// Pausa antes de tentar de novo uma conversão que não pôde andar.
    pub retry: Duration,
    /// A pasta `library`, no caminho que o Jellyfin enxerga.
    pub jellyfin_library: String,
    /// Sem sinal de um PC por este tempo, a tarefa dele volta para a fila.
    pub loan_ttl: Duration,
    /// Quanto as versões esperam por um PC antes de o servidor assumir.
    pub pc_wait: Duration,
    /// A biblioteca vem de outro lugar, como o Google Drive, e pode não estar montada.
    pub library_is_mount: bool,
    /// Endereço e chave do TMDB; sem a chave, não há busca de títulos.
    pub tmdb: String,
    pub tmdb_token: Option<String>,
    /// De onde vêm as legendas que faltam.
    pub subtitles: finder::Access,
    pub anilist: String,
    /// A lista que liga os animes do AniList aos do TMDB.
    pub anime_list: String,
    /// Endereço e chave do qBittorrent; sem eles, nada de torrent.
    pub qbittorrent: Option<(String, String)>,
    /// Endereço e chave do Prowlarr, que procura os torrents.
    pub prowlarr: Option<(String, String)>,
    /// De quanto em quanto tempo ver como vão os torrents.
    pub torrent_poll: Duration,
    /// De quanto em quanto tempo conferir as séries acompanhadas.
    pub follow_every: Duration,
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
struct NewImport { #[serde(default)] url: String, #[serde(default)] torrent: Option<torrents::Pick>, media: Media, #[serde(default)] ids: Option<tmdb::Ids>, #[serde(default)] versions: Vec<Kind>, #[serde(default)] prefer_pc: bool, #[serde(skip)] voice: Option<release::Voice> }
#[derive(Deserialize)]
struct Link { url: String }
#[derive(Deserialize)]
struct Open { release: Option<String>, url: Option<String> }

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

type Reply<T> = Result<T, ApiError>;

#[derive(Deserialize)]
struct Item { item: String }
async fn estimate_copies(State(app): State<App>, Json(i): Json<Item>) -> Reply<Response> {
    Ok(Json(app.queue.estimate_copies(&i.item).await?).into_response())
}
async fn add_copies(State(app): State<App>, Json(c): Json<library::Copies>) -> Reply<Response> {
    if app.queue.cfg.converter.is_none() { return Err(ApiError(StatusCode::BAD_REQUEST, "este servidor não faz versões menores".into())); }
    Ok(Json(serde_json::json!({ "added": app.queue.add_copies(&c).await? })).into_response())
}
async fn claim(State(app): State<App>, Json(c): Json<loans::Claim>) -> Reply<Response> {
    Ok(app.queue.claim(c.pc)?.map_or_else(|| StatusCode::NO_CONTENT.into_response(), |t| Json(t).into_response()))
}
async fn received(State(app): State<App>, Path(loan): Path<String>) -> Reply<Response> {
    Ok(Json(serde_json::json!({ "received": app.queue.received(&loan).await? })).into_response())
}
async fn beat(State(app): State<App>, Path(loan): Path<String>, Json(b): Json<loans::Beat>) -> Reply<StatusCode> {
    app.queue.beat(&loan, b.progress).map(|()| StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
struct Offset { offset: u64 }
async fn receive(State(app): State<App>, Path(loan): Path<String>, Query(at): Query<Offset>, bytes: Bytes) -> Reply<Response> {
    let (code, received) = match app.queue.receive(&loan, at.offset, &bytes).await? {
        Ok(n) => (StatusCode::OK, n),
        Err(n) => (StatusCode::CONFLICT, n),
    };
    Ok((code, Json(serde_json::json!({ "received": received }))).into_response())
}
#[derive(Deserialize)]
struct Beside { item: String, file: PathBuf }
#[derive(Deserialize)]
struct Named { name: String }
async fn list_subtitles(State(app): State<App>, Query(i): Query<Item>) -> Reply<Response> {
    Ok(Json(app.queue.shelves(&i.item).await?).into_response())
}
async fn add_subtitle(State(app): State<App>, Query(at): Query<Beside>, Query(tags): Query<subtitles::Tags>, bytes: Bytes) -> Reply<StatusCode> {
    app.queue.add_subtitle(&at.item, &at.file, &tags, &bytes).await.map(|()| StatusCode::NO_CONTENT)
}
async fn remove_subtitle(State(app): State<App>, Query(at): Query<Beside>, Query(n): Query<Named>) -> Reply<StatusCode> {
    app.queue.remove_subtitle(&at.item, &at.file, &n.name).await.map(|()| StatusCode::NO_CONTENT)
}
async fn find_subtitles(State(app): State<App>, Query(at): Query<Beside>) -> Reply<Response> {
    Ok(Json(app.queue.find_subtitles(&at.item, &at.file).await?).into_response())
}
#[derive(Deserialize)]
struct Chosen { id: String }
async fn take_subtitle(State(app): State<App>, Query(at): Query<Beside>, Json(c): Json<Chosen>) -> Reply<StatusCode> {
    app.queue.take_subtitle(&at.item, &at.file, &c.id).await.map(|()| StatusCode::NO_CONTENT)
}
async fn last_backup(State(app): State<App>) -> Reply<Response> {
    Ok(Json(backup::last(&app.queue.cfg.data).await?).into_response())
}
async fn torrents_here(State(app): State<App>) -> Response {
    Json(serde_json::json!({ "enabled": app.queue.torrents.is_some(), "search": app.queue.torrents.is_some() && app.queue.prowlarr.is_some() })).into_response()
}
async fn open_torrent_file(State(app): State<App>, bytes: Bytes) -> Reply<Response> {
    Ok(Json(serde_json::json!({ "id": app.queue.open_torrent(torrents::Source::File(bytes.to_vec())).await? })).into_response())
}
async fn opened_torrent(State(app): State<App>, Path(id): Path<String>) -> Reply<Response> { Ok(Json(app.queue.opened(&id).await?).into_response()) }
async fn close_torrent(State(app): State<App>, Path(id): Path<String>) -> Reply<StatusCode> {
    app.queue.close_torrent(&id).await.map(|()| StatusCode::NO_CONTENT)
}
async fn releases(State(app): State<App>, Json(w): Json<torrents::Wanted>) -> Reply<Response> { Ok(Json(app.queue.find_releases(w).await?).into_response()) }
async fn followed(State(app): State<App>) -> Response { Json(app.queue.followed()).into_response() }
async fn series_of(State(app): State<App>, Query(i): Query<Item>) -> Reply<Response> {
    Ok(Json(serde_json::json!({ "series": app.queue.series_of(&i.item).await? })).into_response())
}
async fn follow_series(State(app): State<App>, Path(id): Path<u32>, Json(c): Json<follow::Choice>) -> Reply<StatusCode> {
    app.queue.follow(id, c).await.map(|()| StatusCode::NO_CONTENT)
}
async fn unfollow(State(app): State<App>, Path(id): Path<u32>) -> Reply<StatusCode> { app.queue.unfollow(id).map(|()| StatusCode::NO_CONTENT) }
async fn search_followed(State(app): State<App>, Path(id): Path<u32>) -> Reply<StatusCode> { app.queue.search_now(id).map(|()| StatusCode::NO_CONTENT) }
async fn waiting_for_drive(State(app): State<App>) -> Response { Json(app.queue.waiting_for_drive().await).into_response() }
async fn search(State(app): State<App>, Query(s): Query<tmdb::Search>) -> Reply<Response> {
    Ok(Json(app.queue.search_titles(&s).await?).into_response())
}
async fn title(State(app): State<App>, Path((kind, id)): Path<(tmdb::TitleKind, u32)>, Query(at): Query<tmdb::In>) -> Reply<Response> {
    Ok(Json(app.queue.title(kind, id, &at).await?).into_response())
}
async fn choose_numbering(State(app): State<App>, Path(id): Path<u32>, Json(c): Json<anime::Chosen>) -> Reply<StatusCode> {
    app.queue.choose_numbering(id, c).map(|()| StatusCode::NO_CONTENT)
}
async fn retag(State(app): State<App>, Json(r): Json<retag::Retag>) -> Reply<Response> {
    let (changed, item) = app.queue.retag(r).await?;
    Ok(Json(serde_json::json!({ "changed": changed, "item": item })).into_response())
}
async fn attach_subtitle(State(app): State<App>, Path(id): Path<String>, Query(tags): Query<subtitles::Tags>, bytes: Bytes) -> Reply<StatusCode> {
    app.queue.attach_subtitle(&id, &tags, &bytes).await.map(|()| StatusCode::NO_CONTENT)
}
async fn start_upload(State(app): State<App>, Json(new): Json<uploads::NewUpload>) -> Reply<Response> {
    new.media.validate().map_err(|e| ApiError(StatusCode::BAD_REQUEST, e))?;
    if !new.versions.is_empty() && app.queue.cfg.converter.is_none() { return Err(ApiError(StatusCode::BAD_REQUEST, "este servidor não faz versões menores".into())); }
    Ok((StatusCode::CREATED, Json(app.queue.add_upload(new)?)).into_response())
}
async fn uploaded(State(app): State<App>, Path(id): Path<String>) -> Reply<Response> {
    Ok(Json(serde_json::json!({ "received": app.queue.uploaded(&id).await?, "chunk": loans::CHUNK })).into_response())
}
async fn upload(State(app): State<App>, Path(id): Path<String>, Query(at): Query<Offset>, bytes: Bytes) -> Reply<Response> {
    let (code, received) = match app.queue.upload(&id, at.offset, &bytes).await? {
        Ok(n) => (StatusCode::OK, n),
        Err(n) => (StatusCode::CONFLICT, n),
    };
    Ok((code, Json(serde_json::json!({ "received": received }))).into_response())
}
async fn finish(State(app): State<App>, Path(loan): Path<String>, Json(f): Json<loans::Finish>) -> Reply<StatusCode> {
    app.queue.finish_loan(&loan, f.size).await.map(|()| StatusCode::NO_CONTENT)
}
async fn give_back(State(app): State<App>, Path(loan): Path<String>, Query(r): Query<loans::Return>) -> StatusCode {
    if app.queue.give_back(&loan, r.failed, r.failed) { StatusCode::NO_CONTENT } else { StatusCode::NOT_FOUND }
}
async fn original(State(app): State<App>, Path(loan): Path<String>, req: Request) -> Reply<Response> {
    let file = app.queue.loan_original(&loan)?;
    let served = tower_http::services::ServeFile::new(file).try_call(req).await.map_err(anyhow::Error::from)?;
    Ok(served.map(Body::new))
}

fn router(app: App, allow_private: bool) -> Router {
    let bad = |e: String| ApiError(StatusCode::BAD_REQUEST, e);
    let link = move |text: &str| {
        if torrents::is_magnet(text) { return Err(bad("um torrent precisa ser aberto antes de importar".into())); }
        let url = Url::parse(text.trim()).map_err(|_| bad("link inválido".into()))?;
        net::check_url(&url, allow_private).map_err(bad)?;
        Ok(url)
    };
    let create = move |State(app): State<App>, Json(mut new): Json<NewImport>| async move {
        let pick = new.torrent.take();
        let url = if pick.is_none() { Some(link(&new.url)?) } else { None };
        new.media.validate().map_err(bad)?;
        if !new.versions.is_empty() && app.queue.cfg.converter.is_none() {
            return Err(bad("este servidor não faz versões menores".into()));
        }
        let job = match (url, pick) {
            (Some(url), _) => app.queue.add(url, new.media, new.ids, &new.versions, new.prefer_pc)?,
            (None, Some(pick)) => app.queue.add_from_torrent(pick, new).await?,
            (None, None) => return Err(bad("falta o link".into())),
        };
        Ok::<_, ApiError>((StatusCode::CREATED, Json(job)))
    };
    // De um resultado da busca, de um magnet ou do endereço de um .torrent.
    let open = move |State(app): State<App>, Json(o): Json<Open>| async move {
        let source = match (o.release, o.url) {
            (Some(id), _) => app.queue.release_source(&id).await?,
            (None, Some(url)) if torrents::is_magnet(&url) => torrents::Source::Magnet(url.trim().into()),
            (None, Some(url)) => app.queue.fetch_torrent(link(&url)?).await?,
            (None, None) => return Err(bad("falta o link".into())),
        };
        Ok::<_, ApiError>(Json(serde_json::json!({ "id": app.queue.open_torrent(source).await? })))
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
            // HDR fica com o servidor; sem medir, o PC ainda pode tentar.
            "pc": app.queue.cfg.converter.is_some() && measured.as_ref().is_none_or(|(p, _)| !p.hdr),
            "duration": measured.as_ref().map(|(p, _)| p.duration),
            "original": measured.and_then(|m| m.1), "versions": versions,
        })))
    };
    let missing = || ApiError(StatusCode::NOT_FOUND, "importação não encontrada".into());
    let one = move |State(app): State<App>, Path(id): Path<String>| async move {
        let job = app.queue.get(&id).ok_or_else(missing)?;
        app.queue.with_drive(vec![job]).await.pop().map(Json).ok_or_else(missing)
    };
    let remove = move |State(app): State<App>, Path(id): Path<String>| async move {
        match app.queue.remove(&id)? {
            Removal::Cancelled | Removal::Removed => Ok(StatusCode::NO_CONTENT),
            Removal::Busy => Err(ApiError(StatusCode::CONFLICT, "o arquivo já está sendo salvo na biblioteca".into())),
            Removal::NotFound => Err(missing()),
        }
    };
    Router::new()
        .route("/autoflix/imports", get(|State(app): State<App>| async move { Json::<Vec<Job>>(app.queue.with_drive(app.queue.list()).await) }).post(create))
        .route("/autoflix/imports/{id}", get(one).delete(remove))
        .route("/autoflix/search", get(search))
        .route("/autoflix/titles/{kind}/{id}", get(title))
        .route("/autoflix/titles/series/{id}/numbering", put(choose_numbering))
        .route("/autoflix/releases", post(releases))
        .route("/autoflix/torrents", get(torrents_here).post(open))
        .route("/autoflix/torrents/file", post(open_torrent_file).layer(DefaultBodyLimit::max(torrents::MAX_FILE)))
        .route("/autoflix/torrents/{id}", get(opened_torrent).delete(close_torrent))
        .route("/autoflix/follows", get(followed))
        .route("/autoflix/follows/{id}", put(follow_series).delete(unfollow))
        .route("/autoflix/follows/{id}/search", post(search_followed))
        .route("/autoflix/backup", get(last_backup))
        .route("/autoflix/drive", get(waiting_for_drive))
        .route("/autoflix/estimate", post(estimate))
        .route("/autoflix/library/series", get(series_of))
        .route("/autoflix/library/estimate", post(estimate_copies))
        .route("/autoflix/library/copies", post(add_copies))
        .route("/autoflix/library/audio", put(retag))
        .route("/autoflix/library/subtitles", get(list_subtitles).put(add_subtitle).delete(remove_subtitle).layer(DefaultBodyLimit::max(loans::CHUNK)))
        .route("/autoflix/library/subtitles/found", get(find_subtitles).post(take_subtitle))
        .route("/autoflix/imports/{id}/subtitles", put(attach_subtitle).layer(DefaultBodyLimit::max(loans::CHUNK)))
        .route("/autoflix/uploads", post(start_upload))
        .route("/autoflix/uploads/{id}", get(uploaded).put(upload).layer(DefaultBodyLimit::max(loans::CHUNK)))
        .route("/autoflix/loans", post(claim))
        .route("/autoflix/loans/{loan}", get(received).delete(give_back))
        .route("/autoflix/loans/{loan}/progress", post(beat))
        .route("/autoflix/loans/{loan}/file", put(receive).layer(DefaultBodyLimit::max(loans::CHUNK)))
        .route("/autoflix/loans/{loan}/finish", post(finish))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_admin))
        // Quem lê é o ffmpeg do PC: o próprio código da tarefa, aleatório e passageiro, dá o acesso.
        .route("/autoflix/loans/{loan}/original", get(original))
        .route("/autoflix/health", get(|| async { "ok" }))
        .with_state(app)
}

fn build(cfg: Config) -> Result<(Router, Arc<Queue>)> {
    let jellyfin = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(15)).build()?;
    let (base, allow_private) = (cfg.jellyfin.clone(), cfg.allow_private);
    let service = Jellyfin { http: jellyfin.clone(), base: base.clone(), key: cfg.jellyfin_key.clone(), library: cfg.jellyfin_library.clone(), scans: Default::default() };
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
    if std::env::args().nth(1).as_deref() == Some("health") {
        // O Docker roda isto dentro do contêiner, que não tem curl.
        let url = std::env::args().nth(2).context("informe o endereço")?;
        reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build()?.get(url).send().await?.error_for_status()?;
        return Ok(());
    }
    let library: PathBuf = var("LIBRARY_PATH").context("defina LIBRARY_PATH")?.into();
    let data: PathBuf = var("DATA_PATH").context("defina DATA_PATH")?.into();
    if std::env::args().nth(1).as_deref() == Some("converter") {
        let bin = var("FFMPEG_DIR").unwrap_or("/usr/lib/jellyfin-ffmpeg".into()).into();
        let preset = var("X264_PRESET").unwrap_or("faster".into());
        let app = converter::Converter::new(library, data.join("staging"), bin, preset).router();
        return serve(app, var("LISTEN").unwrap_or("0.0.0.0:8098".into())).await;
    }
    let service = |url: &str, key: &str| Some((var(url)?.trim_end_matches('/').to_string(), var(key)?));
    let cfg = Config {
        jellyfin: var("JELLYFIN_URL").context("defina JELLYFIN_URL")?.trim_end_matches('/').into(),
        jellyfin_key: var("JELLYFIN_API_KEY"),
        jellyfin_library: var("JELLYFIN_LIBRARY_PATH").unwrap_or("/media".into()).trim_end_matches('/').into(),
        library, data,
        converter: var("CONVERTER_URL").map(|u| u.trim_end_matches('/').into()),
        retry: Duration::from_secs(30),
        loan_ttl: Duration::from_secs(120),
        pc_wait: Duration::from_secs(30 * 60),
        tmdb: var("TMDB_URL").unwrap_or("https://api.themoviedb.org".into()).trim_end_matches('/').into(),
        subtitles: finder::Access {
            opensubtitles: var("OPENSUBTITLES_URL").unwrap_or("https://api.opensubtitles.com/api/v1".into()),
            opensubtitles_key: var("OPENSUBTITLES_KEY").map(|k| k.trim().into()),
            opensubtitles_login: var("OPENSUBTITLES_USER").zip(var("OPENSUBTITLES_PASSWORD")),
            subdl: var("SUBDL_URL").unwrap_or("https://api.subdl.com/api/v1".into()),
            subdl_files: var("SUBDL_FILES_URL").unwrap_or("https://dl.subdl.com".into()),
            subdl_key: var("SUBDL_KEY").map(|k| k.trim().into()),
        },
        anilist: var("ANILIST_URL").unwrap_or("https://graphql.anilist.co".into()),
        anime_list: var("ANIME_LIST_URL").unwrap_or("https://raw.githubusercontent.com/Fribb/anime-lists/master/anime-list-mini.json".into()),
        tmdb_token: var("TMDB_TOKEN").map(|t| t.trim().into()),
        qbittorrent: service("QBITTORRENT_URL", "QBITTORRENT_KEY"),
        prowlarr: service("PROWLARR_URL", "PROWLARR_KEY"),
        torrent_poll: Duration::from_secs(2),
        follow_every: Duration::from_secs(10 * 60),
        library_is_mount: var("LIBRARY_IS_MOUNT").as_deref() == Some("true"),
        min_free: var("MIN_FREE_GB").map_or(Ok(30), |v| v.parse::<u64>()).context("MIN_FREE_GB inválido")? << 30,
        max_staging: match var("MAX_STAGING_GB") {
            Some(v) => v.parse::<u64>().context("MAX_STAGING_GB inválido")? << 30,
            None => u64::MAX,
        },
        allow_private: var("ALLOW_PRIVATE_HOSTS").as_deref() == Some("true"),
    };
    if cfg.allow_private { tracing::warn!("ALLOW_PRIVATE_HOSTS ligado: use só em testes"); }
    let (app, queue) = build(cfg)?;
    if var("ALLOW_LIVE_CONVERSION").as_deref() != Some("true") { tokio::spawn(keep_live_conversion_off(queue.jellyfin.clone())); }
    tokio::spawn(queue.clone().run_conversions());
    tokio::spawn(queue.clone().watch_loans());
    tokio::spawn(queue.clone().resume_carries());
    tokio::spawn(queue.clone().run_torrents());
    tokio::spawn(queue.clone().run_lookups());
    tokio::spawn(queue.clone().run_follows());
    tokio::spawn(queue.run());
    serve(app, var("LISTEN").unwrap_or("0.0.0.0:8097".into())).await
}

#[cfg(test)]
mod tests;
