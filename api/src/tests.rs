use super::*;
use axum::{body::Body, http::HeaderMap, routing::post};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Env { api: String, files: String, dir: tempfile::TempDir, refreshed: Arc<AtomicUsize>, http: reqwest::Client, made: Made, queue: Arc<Queue> }
/// O que foi criado ou mudado no Jellyfin simulado.
type Made = Arc<std::sync::Mutex<Vec<Value>>>;

async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

async fn env(allow_private: bool, min_free: u64) -> Env { env_with(allow_private, min_free, None).await }

async fn env_with(allow_private: bool, min_free: u64, converter: Option<String>) -> Env {
    env_for_pc(allow_private, min_free, converter, Duration::from_secs(60), Duration::from_secs(60)).await
}

async fn env_for_pc(allow_private: bool, min_free: u64, converter: Option<String>, loan_ttl: Duration, pc_wait: Duration) -> Env {
    env_capped(allow_private, min_free, converter, loan_ttl, pc_wait, u64::MAX).await
}

async fn env_capped(allow_private: bool, min_free: u64, converter: Option<String>, loan_ttl: Duration, pc_wait: Duration, max_staging: u64) -> Env {
    env_with_torrents(allow_private, min_free, converter, loan_ttl, pc_wait, max_staging, None).await
}

async fn env_with_torrents(allow_private: bool, min_free: u64, converter: Option<String>, loan_ttl: Duration, pc_wait: Duration, max_staging: u64, swarm: Option<Swarm>) -> Env {
    let made = Made::default();
    let refreshed = Arc::new(AtomicUsize::new(0));
    let r = refreshed.clone();
    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("lib");
    let files = serve(Router::new()
        .route("/Users/Me", get(|h: HeaderMap| async move {
            match h[AUTHORIZATION].to_str().unwrap() {
                "admin" => Json(json!({"Policy": {"IsAdministrator": true}})).into_response(),
                "comum" => Json(json!({"Policy": {"IsAdministrator": false}})).into_response(),
                _ => StatusCode::UNAUTHORIZED.into_response(),
            }
        }))
        .route("/Library/Refresh", post(move || async move { r.fetch_add(1, Ordering::SeqCst); StatusCode::NO_CONTENT }))
        .route("/Library/VirtualFolders", get(|State(made): State<Made>| async move {
            let mut all = vec![json!({"Name": "Séries", "Locations": ["/media/series"], "LibraryOptions": {"PreferredMetadataLanguage": "pt", "EnableTrickplayImageExtraction": true}})];
            all.extend(made.lock().unwrap().iter().map(|m| json!({"Locations": [m["LibraryOptions"]["PathInfos"][0]["Path"]]})));
            Json(all)
        }).post(|State(made): State<Made>, Json(b): Json<Value>| async move { made.lock().unwrap().push(b); StatusCode::NO_CONTENT }))
        .route("/Users", get(|| async { Json(json!([
            {"Id": "a", "Policy": {"EnableVideoPlaybackTranscoding": true, "Outra": 7}}, {"Id": "b", "Policy": {"EnableVideoPlaybackTranscoding": false}}])) }))
        .route("/Users/{id}/Policy", post(|State(made): State<Made>, Path(id): Path<String>, Json(b): Json<Value>| async move {
            made.lock().unwrap().push(json!({"user": id, "policy": b})); StatusCode::NO_CONTENT }))
        .route("/Items", get(move |Query(q): Query<std::collections::HashMap<String, String>>| async move {
            let all = if q.get("includeItemTypes").is_some_and(|t| t == "Movie,Episode") { on_disk(&lib) }
                else if q.get("includeItemTypes").is_some_and(|t| t == "Movie,Series") { owned() } else { shelf(&q) };
            Json(json!({"Items": all})) }))
        .route("/Items/{id}", get(|Path(id): Path<String>| async move { Json(json!({"Id": id, "Name": "Corrigido", "ImageTags": {"Primary": "x"}})) })
            .post(|State(made): State<Made>, Path(id): Path<String>, Json(b): Json<Value>| async move { made.lock().unwrap().push(json!({"details": id, "is": b})); StatusCode::NO_CONTENT }))
        .route("/Items/{id}/Images/{kind}", get(|| async { ([("content-type", "image/png")], "capa") })
            .post(|State(made): State<Made>, Path((id, _)): Path<(String, String)>, b: String| async move { made.lock().unwrap().push(json!({"image": id, "is": b})); StatusCode::NO_CONTENT }))
        // O usuário "a" estava no meio de tudo que se chama "Velho (1999)".
        .route("/UserItems/{id}/UserData", get(|Path(id): Path<String>, Query(q): Query<std::collections::HashMap<String, String>>| async move {
            Json(json!({"PlaybackPositionTicks": if id == code("/media/movies/Velho (1999)/Velho (1999).mkv") && q["userId"] == "a" { 5 } else { 0 }, "Key": "k"})) })
            .post(|State(made): State<Made>, Path(id): Path<String>, Query(q): Query<std::collections::HashMap<String, String>>, Json(b): Json<Value>| async move {
                made.lock().unwrap().push(json!({"marks": id, "user": q["userId"], "is": b})); StatusCode::NO_CONTENT }))
        .route("/ScheduledTasks", get(|| async { Json(json!([{"Key": "RefreshLibrary", "State": "Idle"}])) }))
        .route("/Sessions", get(|State(made): State<Made>| async move { Json(made.lock().unwrap().iter().filter(|m| m["NowPlayingItem"].is_object()).cloned().collect::<Vec<_>>()) }))
        .route("/3/search/multi", get(|State(made): State<Made>, h: HeaderMap, Query(q): Query<std::collections::HashMap<String, String>>| async move {
            if h[AUTHORIZATION] != "Bearer chave.de.teste" { return StatusCode::UNAUTHORIZED.into_response(); }
            made.lock().unwrap().push(json!({"asked": q["query"], "in": q["language"]}));
            Json(json!({"results": match q["query"].as_str() {
                "Duna" => json!([
                    {"media_type": "movie", "id": 841, "title": "Duna", "original_title": "Dune", "release_date": "1984-12-14", "poster_path": null, "overview": ""},
                    {"media_type": "person", "id": 3, "name": "Duna"},
                    {"media_type": "movie", "id": 438631, "title": "Duna", "original_title": "Dune", "release_date": "2021-09-15", "poster_path": "/p.jpg", "overview": "Areia."},
                    {"media_type": "movie", "id": 5, "title": "Duna sem data", "release_date": ""},
                ]),
                "Sombra" => json!([{"media_type": "tv", "id": 8, "name": "Sombra"}]),
                "Dark" => json!([{"media_type": "tv", "id": 2883, "name": "Sombras da Noite", "original_name": "Dark Shadows", "first_air_date": "1966-06-27"}, {"media_type": "tv", "id": 70523, "name": "Dark", "original_name": "Dark", "first_air_date": "2017-12-01"}]),
                _ => json!([]),
            }})).into_response() }))
        .route("/3/tv/70523", get(|| async { Json(json!({"id": 70523, "name": "Dark", "first_air_date": "2017-12-01", "external_ids": {"tvdb_id": 334824},
            "seasons": [{"season_number": 0, "name": "Especiais", "episode_count": 1}, {"season_number": 1, "name": "Temporada 1", "episode_count": 10}]})) }))
        .route("/3/tv/70523/season/1", get(|| async { Json(json!({"episodes": (1..=5).map(|n| json!({"episode_number": n, "name": format!("Parte {n}"), "runtime": 50,
            "air_date": if n == 5 { "2999-01-01" } else { "2020-01-01" }})).collect::<Vec<_>>()})) }))
        // Frieren: o TMDB junta numa temporada as duas que foram lançadas.
        .route("/3/tv/209867", get(|| async { Json(json!({"id": 209867, "name": "Frieren", "original_name": "葬送のフリーレン", "first_air_date": "2023-09-29",
            "external_ids": {"tvdb_id": 424536}, "genres": [{"id": 16}], "origin_country": ["JP"], "last_episode_to_air": {"season_number": 1, "episode_number": 38},
            "seasons": [{"season_number": 0, "name": "Especiais", "episode_count": 26}, {"season_number": 1, "name": "Temporada 1", "episode_count": 38}]})) }))
        .route("/3/tv/209867/season/0", get(|Query(q): Query<std::collections::HashMap<String, String>>| async move { Json(json!({"episodes": [
            {"episode_number": 1, "name": if q["language"] == "en-US" { "Opening magic" } else { "Episódio 1" }, "air_date": "2023-10-10"}, {"episode_number": 2, "name": "Magia de quê?", "air_date": "2023-10-12"},
            {"episode_number": 3, "name": "Sem data", "air_date": null}]})) }))
        .route("/3/tv/95479", get(|| async { Json(json!({"id": 95479, "name": "Jujutsu Kaisen", "genres": [{"id": 16}], "origin_country": ["JP"],
            "seasons": [{"season_number": 1, "name": "Temporada 1", "episode_count": 59}]})) }))
        .route("/3/tv/37854", get(|| async { Json(json!({"id": 37854, "name": "One Piece", "genres": [{"id": 16}], "origin_country": ["JP"], "last_episode_to_air": {"season_number": 3, "episode_number": 91},
            "seasons": [{"season_number": 1, "name": "East Blue", "episode_count": 61}, {"season_number": 2, "name": "Whiskey Peak", "episode_count": 16}, {"season_number": 3, "name": "Drum", "episode_count": 14}]})) }))
        .route("/lista.json", get(|| async { Json(json!([
            {"anilist_id": 154587, "type": "TV", "themoviedb_id": {"tv": 209867}, "season": {"tvdb": 1, "tmdb": 1}},
            {"anilist_id": 182255, "type": "TV", "themoviedb_id": {"tv": 209867}, "season": {"tvdb": 2, "tmdb": 1}, "episode_offset": {"tmdb": 28}},
            {"anilist_id": 209939, "type": "TV", "themoviedb_id": {"tv": 209867}, "season": {"tvdb": 3, "tmdb": 1}, "episode_offset": {"tmdb": 38}},
            {"anilist_id": 170068, "type": "ONA", "themoviedb_id": {"tv": 209867}, "season": {"tvdb": 0, "tmdb": 0}},
            // A lista ainda fala de uma temporada 2 que o TMDB juntou à primeira.
            {"anilist_id": 113415, "type": "TV", "themoviedb_id": {"tv": 95479}, "season": {"tvdb": 1, "tmdb": 1}},
            {"anilist_id": 145064, "type": "TV", "themoviedb_id": {"tv": 95479}, "season": {"tvdb": 2, "tmdb": 2}},
            {"anilist_id": 172463, "type": "TV", "themoviedb_id": {"tv": 95479}, "season": {"tvdb": 3, "tmdb": 1}, "episode_offset": {"tmdb": 47}},
            {"anilist_id": 999999, "type": "TV", "themoviedb_id": {"tv": 95479}, "season": {"tvdb": 4, "tmdb": 4}},
            {"anilist_id": 21, "type": "TV", "themoviedb_id": {"tv": 37854}}, {"anilist_id": "estranho", "themoviedb_id": 7}, {"mal_id": 1}])) }))
        .route("/graphql", post(|State(made): State<Made>, Json(b): Json<Value>| async move {
            made.lock().unwrap().push(json!({"anilist": b["variables"]}));
            if b["variables"]["s"] == "cansado" { return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "30")]).into_response(); }
            let media = if b["variables"]["s"].is_string() { json!([{"id": 182255}, {"id": 154587}, {"id": 170068}, {"id": 999}]) }
                else { json!([{"id": 154587, "title": {"romaji": "Sousou no Frieren", "english": "Frieren"}}, {"id": 182255, "title": {"romaji": "Sousou no Frieren 2nd Season", "english": null}},
                    {"id": 170068, "episodes": 12, "startDate": {"year": 2023, "month": 10, "day": 11}}, {"id": 113415, "episodes": 24}, {"id": 145064, "episodes": 23}, {"id": 172463, "episodes": 12}, {"id": 999999, "episodes": 12}]) };
            Json(json!({"data": {"Page": {"media": media}}})).into_response() }))
        .route("/filme.mkv", get(|| async { vec![7u8; 300_000] }))
        .route("/pagina.mkv", get(|| async { axum::response::Html("oi") }))
        .route("/lento.mkv", get(|| async {
            let s = futures_util::stream::unfold(0, |n| async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Some((Ok::<_, std::io::Error>(vec![0u8; 1000]), n + 1))
            });
            Body::from_stream(s)
        })).with_state(made.clone())).await;
    let cfg = Config {
        jellyfin: files.clone(), jellyfin_key: Some("k".into()), library: dir.path().join("lib"),
        data: dir.path().join("data"), min_free, max_staging, allow_private,
        converter, retry: Duration::from_millis(50), jellyfin_library: "/media".into(),
        loan_ttl, pc_wait, library_is_mount: false, tmdb: files.clone(), anilist: format!("{files}/graphql"), anime_list: format!("{files}/lista.json"), tmdb_token: Some("chave.de.teste".into()),
        qbittorrent: None, prowlarr: None, torrent_poll: Duration::from_millis(20), follow_every: Duration::from_millis(100), subtitles: finder::Access::default(),
    };
    let cfg = Config { subtitles: SITES.try_with(Clone::clone).unwrap_or_default(), ..cfg };
    let cfg = match swarm {
        Some(swarm) => {
            swarm.lock().unwrap().dir = cfg.data.join("staging/torrents");
            let at = serve(fake_torrents(swarm)).await;
            Config { qbittorrent: Some((at.clone(), "k".into())), prowlarr: Some((at, "SEGREDO".into())), ..cfg }
        }
        None => cfg,
    };
    let (app, queue) = build(cfg).unwrap();
    tokio::spawn(queue.clone().run_conversions());
    tokio::spawn(queue.clone().watch_loans());
    tokio::spawn(queue.clone().run_torrents());
    tokio::spawn(queue.clone().run_lookups());
    tokio::spawn(queue.clone().run_follows());
    tokio::spawn(queue.clone().run());
    Env { api: serve(app).await, files, dir, refreshed, http: reqwest::Client::new(), made, queue }
}

impl Env {
    async fn call(&self, method: &str, path: &str, auth: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = self.http.request(method.parse().unwrap(), format!("{}/autoflix/imports{path}", self.api)).header("Authorization", auth);
        if let Some(b) = body { r = r.json(&b); }
        let r = r.send().await.unwrap();
        (r.status(), r.json().await.unwrap_or(Value::Null))
    }
    async fn import(&self, file: &str, title: &str) -> String {
        let (s, v) = self.call("POST", "", "admin", Some(json!({"url": format!("{}/{file}", self.files), "media": {"type": "movie", "title": title, "year": 2026}}))).await;
        assert_eq!(s, 201, "{v}");
        v["id"].as_str().unwrap().into()
    }
    async fn wait(&self, id: &str, status: &str) -> Value {
        for _ in 0..250 {
            let (_, v) = self.call("GET", &format!("/{id}"), "admin", None).await;
            if v["status"] == status { return v; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("não chegou a {status}: {:?}", self.call("GET", &format!("/{id}"), "admin", None).await);
    }
    fn partials(&self) -> usize { std::fs::read_dir(self.dir.path().join("data/staging")).unwrap().count() }
}

#[tokio::test]
async fn imports_into_the_library_and_never_overwrites() {
    let e = env(true, 0).await;
    let id = e.import("filme.mkv", "Teste").await;
    let v = e.wait(&id, "done").await;
    assert_eq!((v["downloaded"].as_u64(), v["total"].as_u64()), (Some(300_000), Some(300_000)));
    let file = e.dir.path().join("lib/movies/Teste (2026)/Teste (2026).mkv");
    assert_eq!(std::fs::read(&file).unwrap(), vec![7u8; 300_000]);
    assert_eq!(e.refreshed.load(Ordering::SeqCst), 1);
    let again = e.import("filme.mkv", "Teste").await;
    assert!(e.wait(&again, "failed").await["error"].as_str().unwrap().contains("já existe"));
    assert_eq!(e.call("DELETE", &format!("/{id}"), "admin", None).await.0, 204);
    assert!(file.exists(), "tirar da lista não pode apagar o filme");
    assert_eq!(e.partials(), 0);
}

#[tokio::test]
async fn cancelling_frees_the_queue_and_the_disk() {
    let e = env(true, 0).await;
    let slow = e.import("lento.mkv", "Lento").await;
    let next = e.import("filme.mkv", "Depois").await;
    e.wait(&slow, "downloading").await;
    assert_eq!(e.call("DELETE", &format!("/{slow}"), "admin", None).await.0, 204);
    e.wait(&next, "done").await;
    e.wait(&slow, "cancelled").await;
    assert_eq!(e.partials(), 0);
}

#[tokio::test]
async fn only_administrators_get_in() {
    let e = env(true, 0).await;
    assert_eq!(e.call("GET", "", "comum", None).await.0, 403);
    assert_eq!(e.call("GET", "", "errado", None).await.0, 401);
    let r = e.http.get(format!("{}/autoflix/imports", e.api)).send().await.unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn refuses_bad_links() {
    let e = env(false, 0).await;
    for url in ["magnet:?xt=urn:btih:abc", "http://127.0.0.1/a.mkv", "http://169.254.169.254/a.mkv", "file:///etc/passwd", "nada"] {
        let (s, _) = e.call("POST", "", "admin", Some(json!({"url": url, "media": {"type": "movie", "title": "x"}}))).await;
        assert_eq!(s, 400, "{url}");
    }
    let e = env(true, 0).await;
    let id = e.import("pagina.mkv", "Pagina").await;
    e.wait(&id, "failed").await;
    let id = e.import("sumiu.mkv", "Sumiu").await;
    assert_eq!(e.wait(&id, "failed").await["error"], "o arquivo não existe mais nesse link");
}

#[tokio::test]
async fn network_refusals_are_explained_plainly() {
    let e = env(false, 0).await;
    let (_, v) = e.call("POST", "", "admin", Some(json!({"url": "http://localhost:9/a.mkv", "media": {"type": "movie", "title": "x"}}))).await;
    let v = e.wait(v["id"].as_str().unwrap(), "failed").await;
    assert_eq!(v["error"], "o servidor do link não existe ou não tem endereço público");
}

#[tokio::test]
async fn a_file_larger_than_the_disk_fails_cleanly() {
    let e = env(true, u64::MAX / 2).await;
    let id = e.import("filme.mkv", "Grande").await;
    assert!(e.wait(&id, "failed").await["error"].as_str().unwrap().contains("não cabe"));
}

#[tokio::test]
async fn unfinished_imports_restart_after_a_reboot() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config { jellyfin: "http://x".into(), jellyfin_key: None, tmdb: String::new(), tmdb_token: None, anilist: String::new(), anime_list: String::new(), library: dir.path().join("lib"), data: dir.path().into(), min_free: 0, max_staging: u64::MAX, allow_private: true, converter: None, retry: Duration::ZERO, jellyfin_library: "/media".into(), loan_ttl: Duration::ZERO, pc_wait: Duration::ZERO, library_is_mount: false, qbittorrent: None, prowlarr: None, subtitles: Default::default(), follow_every: Duration::ZERO, torrent_poll: Duration::ZERO };
    let c = Jellyfin { http: reqwest::Client::new(), base: "http://x".into(), key: None, library: "/media".into(), scans: Default::default() };
    let q = Queue::open(cfg.clone(), c.clone()).unwrap();
    let job = q.add(Url::parse("http://x/a.mkv").unwrap(), Media::Movie { title: "A".into(), year: None, audio: None }, None, &[], false).unwrap();
    std::fs::write(dir.path().join("staging/velho.part"), "x").unwrap();
    drop(q);
    let q = Queue::open(cfg, c).unwrap();
    assert_eq!(q.get(&job.id).unwrap().status, jobs::Status::Queued);
    assert!(!dir.path().join("staging/velho.part").exists());
}

/// Conversor simulado: `mode` diz o que ele faz com cada pedido, e `seen` guarda os pedidos.
#[derive(Clone)]
struct Fake { mode: &'static str, seen: Arc<std::sync::Mutex<Vec<String>>> }

async fn fake_converter(mode: &'static str) -> (String, Fake) {
    use converter::{ConvertRequest, Event};
    let fake = Fake { mode, seen: Default::default() };
    let app = Router::new()
        .route("/probe", post(|State(f): State<Fake>, Json(r): Json<converter::ProbeRequest>| async move {
            // O que um PC mandou: só serve se o conteúdo for o esperado.
            if r.input.file_name().unwrap().to_string_lossy().starts_with("pc-") {
                let good = std::fs::read(&r.input).unwrap() == b"feito no pc";
                return Json(versions::Probe { duration: 8.0, video_duration: Some(8.0), width: 1280, height: 720, audio_tracks: 1, pixel_format: "yuv420p".into(),
                    codec: if good { "h264" } else { "hevc" }.into(), ..Default::default() }).into_response();
            }
            if f.mode == "ilegivel" { return StatusCode::UNPROCESSABLE_ENTITY.into_response(); }
            Json(versions::Probe { duration: 8.0, width: 1920, height: 1080, bitrate: Some(20_000_000), audio_tracks: 1, image_subtitles: 1, ..Default::default() }).into_response()
        }))
        .route("/convert", post(|State(f): State<Fake>, Json(r): Json<ConvertRequest>| async move {
            f.seen.lock().unwrap().push(format!("{} {}", r.input.file_stem().unwrap().display(), r.kind.label()));
            let line = |e: Event| Ok::<_, std::io::Error>([serde_json::to_vec(&e).unwrap(), b"\n".to_vec()].concat());
            std::fs::write(&r.output, b"leve").unwrap();
            let start = futures_util::stream::iter([line(Event::Progress(0.5))]);
            match f.mode {
                "lento" => Body::from_stream(start.chain(futures_util::stream::pending())),
                "cai" => Body::from_stream(start),
                "falha" => Body::from_stream(start.chain(futures_util::stream::iter([line(Event::Failed("defeito".into()))]))),
                _ => Body::from_stream(start.chain(futures_util::stream::iter([line(Event::Done)]))),
            }
        }))
        .with_state(fake.clone());
    (serve(app).await, fake)
}

impl Env {
    async fn import_with(&self, media: Value) -> String {
        let (s, v) = self.call("POST", "", "admin", Some(json!({"url": format!("{}/filme.mkv", self.files), "media": media, "versions": ["1080p", "720p"]}))).await;
        assert_eq!(s, 201, "{v}");
        v["id"].as_str().unwrap().into()
    }
    async fn wait_versions(&self, id: &str, status: &str) -> Value {
        for _ in 0..250 {
            let (_, v) = self.call("GET", &format!("/{id}"), "admin", None).await;
            if v["versions"].as_array().unwrap().iter().all(|v| v["status"] == status) { return v; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("versões não chegaram a {status}: {:?}", self.call("GET", &format!("/{id}"), "admin", None).await);
    }
    fn lib(&self, path: &str) -> PathBuf { self.dir.path().join("lib").join(path) }
}
fn film(title: &str) -> Value { json!({"type": "movie", "title": title, "year": 2026}) }

#[tokio::test]
async fn every_original_arrives_before_any_conversion() {
    let (url, fake) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let a = e.import_with(film("A")).await;
    let slow = e.import("lento.mkv", "Lento").await;
    let v = e.wait(&a, "done").await;
    e.wait(&slow, "downloading").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(fake.seen.lock().unwrap().is_empty(), "converteu com original na fila");
    assert!(e.lib("movies/A (2026)/A (2026).mkv").exists(), "o original já dá para assistir: {v}");
    let (_, v) = e.call("GET", &format!("/{a}"), "admin", None).await;
    assert_eq!(v["versions"][0]["estimate"], 3_160_000, "o espaço aparece antes de converter");

    e.call("DELETE", &format!("/{slow}"), "admin", None).await;
    let v = e.wait_versions(&a, "done").await;
    assert_eq!(*fake.seen.lock().unwrap(), ["A (2026) 720p", "A (2026) 1080p leve"]);
    assert_eq!((&v["versions"][0]["size"], &v["versions"][0]["note"]), (&json!(4), &json!("legendas em imagem ficam só no original")));
    for f in ["A (2026) - 720p.mp4", "A (2026) - 1080p leve.mp4"] { assert!(e.lib("movies/A (2026)").join(f).exists(), "{f}"); }
    assert_eq!(e.partials(), 0);
    assert!(e.made.lock().unwrap().is_empty(), "filme não precisa de biblioteca nova");
}

#[tokio::test]
async fn episode_versions_go_to_their_own_library_once() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    for n in [1, 2] {
        let id = e.import_with(json!({"type": "episode", "title": "Dark", "year": 2017, "season": 1, "episode": n})).await;
        let v = e.wait_versions(&id, "done").await;
        assert_eq!(v["error"], Value::Null);
    }
    assert!(e.lib("series-720p/Dark (2017)/Season 01/Dark S01E02.mp4").exists());
    let made = e.made.lock().unwrap();
    assert_eq!(made.len(), 2, "{made:?}");
    let o = &made[0]["LibraryOptions"];
    assert_eq!((&o["PathInfos"][0]["Path"], &o["PreferredMetadataLanguage"], &o["EnableTrickplayImageExtraction"]), (&json!("/media/series-720p"), &json!("pt"), &json!(false)));
}

#[tokio::test]
async fn deleting_stops_the_conversion_but_keeps_the_original() {
    let (url, _) = fake_converter("lento").await;
    let e = env_with(true, 0, Some(url)).await;
    let id = e.import_with(film("A")).await;
    e.wait(&id, "done").await;
    for _ in 0..100 {
        if e.call("GET", &format!("/{id}"), "admin", None).await.1["versions"][0]["progress"] == 0.5 { break; }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(e.call("DELETE", &format!("/{id}"), "admin", None).await.0, 204);
    e.wait_versions(&id, "cancelled").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(e.partials(), 0);
    assert!(e.lib("movies/A (2026)/A (2026).mkv").exists());
    assert_eq!(e.call("DELETE", &format!("/{id}"), "admin", None).await.0, 204);
    assert_eq!(e.call("GET", &format!("/{id}"), "admin", None).await.0, 404);
}

#[tokio::test]
async fn conversion_problems_never_loop_or_touch_the_original() {
    for (mode, note, tries) in [("falha", "defeito", 2), ("cai", "o conversor caiu várias vezes neste arquivo", 6), ("ilegivel", "não foi possível ler o vídeo original", 0)] {
        let (url, fake) = fake_converter(mode).await;
        let e = env_with(true, 0, Some(url)).await;
        let id = e.import_with(film("A")).await;
        let v = e.wait_versions(&id, "failed").await;
        assert_eq!((&v["status"], &v["versions"][0]["note"]), (&json!("done"), &json!(note)));
        assert_eq!(fake.seen.lock().unwrap().len(), tries, "{mode}");
        assert_eq!(std::fs::read_dir(e.lib("movies/A (2026)")).unwrap().count(), 1);
        assert_eq!(e.partials(), 0);
    }
}

#[tokio::test]
async fn estimates_before_importing() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let ask = |e: &Env, auth: &'static str| e.http.post(format!("{}/autoflix/estimate", e.api)).header("Authorization", auth).json(&json!({"url": format!("{}/filme.mkv", e.files)})).send();
    let v: Value = ask(&e, "admin").await.unwrap().json().await.unwrap();
    // 300 kB em 8 s é leve: só o 720p faz sentido.
    assert_eq!(v, json!({"available": true, "pc": true, "duration": 8.0, "original": 300_000, "versions": [{"kind": "720p", "size": 3_160_000}, {"kind": "1080p", "skipped": "o original já é leve"}]}));
    assert_eq!(e.partials(), 0);
    assert_eq!(ask(&e, "comum").await.unwrap().status(), 403);

    let e = env(true, 0).await;
    let v: Value = ask(&e, "admin").await.unwrap().json().await.unwrap();
    assert_eq!(v, json!({"available": false, "pc": false, "duration": null, "original": null, "versions": []}));
    let (s, _) = e.call("POST", "", "admin", Some(json!({"url": "http://x/a.mkv", "media": film("A"), "versions": ["720p"]}))).await;
    assert_eq!(s, 400, "sem conversor, recusa em vez de prometer");
}

#[tokio::test]
async fn live_conversion_is_taken_from_everyone_who_has_it() {
    let e = env(true, 0).await;
    assert_eq!(e.queue.jellyfin.forbid_live_conversion().await.unwrap(), 1);
    assert_eq!(*e.made.lock().unwrap(), [json!({"user": "a", "policy": {"EnableVideoPlaybackTranscoding": false, "Outra": 7}})]);
}

const LONG: Duration = Duration::from_secs(60);

impl Env {
    async fn for_pc(&self, title: &str) -> String {
        let (s, v) = self.call("POST", "", "admin", Some(json!({"url": format!("{}/filme.mkv", self.files), "media": film(title), "versions": ["720p"], "prefer_pc": true}))).await;
        assert_eq!(s, 201, "{v}");
        v["id"].as_str().unwrap().into()
    }
    /// Fala com `/autoflix/loans` como o app num PC.
    async fn pc(&self, method: &str, path: &str, body: impl Into<reqwest::Body>) -> (u16, Value) {
        let r = self.http.request(method.parse().unwrap(), format!("{}/autoflix/loans{path}", self.api))
            .header("Authorization", "admin").header("Content-Type", "application/json").body(body).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    async fn claim(&self) -> Value {
        for _ in 0..250 {
            let (s, v) = self.pc("POST", "", r#"{"pc":"meu"}"#).await;
            if s == 200 { return v; }
            assert_eq!(s, 204);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("nenhuma tarefa para o PC");
    }
    async fn version(&self, id: &str) -> Value { self.call("GET", &format!("/{id}"), "admin", None).await.1["versions"][0].clone() }
}

#[tokio::test]
async fn a_pc_converts_and_sends_the_file_back_in_pieces() {
    let (url, fake) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let id = e.for_pc("A").await;
    let t = e.claim().await;
    assert_eq!((&t["job"], &t["kind"], &t["title"], &t["width"], &t["source"]["duration"]), (&json!(id), &json!("720p"), &json!("A (2026)"), &json!(1280), &json!(8.0)));
    let loan = format!("/{}", t["loan"].as_str().unwrap());
    let raw = format!("{}/autoflix/loans{loan}", e.api);

    // O ffmpeg lê sem login, aos saltos, e só este arquivo.
    let r = e.http.get(format!("{raw}/original")).header("Range", "bytes=10-19").send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.bytes().await.unwrap().as_ref()), (206, &[7u8; 10][..]));
    assert_eq!(e.http.get(format!("{}/autoflix/loans/outro/original", e.api)).send().await.unwrap().status(), 404);
    assert_eq!(e.http.put(format!("{raw}/file?offset=0")).body("x").send().await.unwrap().status(), 401, "enviar exige login");

    assert_eq!(e.pc("POST", &format!("{loan}/progress"), r#"{"progress":0.25}"#).await.0, 204);
    let v = e.version(&id).await;
    assert_eq!((&v["status"], &v["on_pc"], &v["progress"]), (&json!("converting"), &json!(true), &json!(0.25)));

    let piece = |offset: usize, text: &'static str| e.pc("PUT", Box::leak(format!("{loan}/file?offset={offset}").into_boxed_str()), text);
    assert_eq!(piece(0, "feito").await, (200, json!({"received": 5})));
    // A resposta se perdeu e o PC repete: o servidor diz de onde continuar.
    assert_eq!(piece(0, "feito").await, (409, json!({"received": 5})));
    assert_eq!(e.pc("GET", &loan, "").await, (200, json!({"received": 5})));
    assert_eq!(e.pc("POST", &format!("{loan}/finish"), r#"{"size":11}"#).await.0, 409, "faltam pedaços");
    assert_eq!(piece(5, " no pc").await.0, 200);
    assert_eq!(e.pc("POST", &format!("{loan}/finish"), r#"{"size":11}"#).await.0, 204);

    let v = e.version(&id).await;
    assert_eq!((&v["status"], &v["size"]), (&json!("done"), &json!(11)));
    assert_eq!(std::fs::read(e.lib("movies/A (2026)/A (2026) - 720p.mp4")).unwrap(), b"feito no pc");
    assert_eq!(e.partials(), 0);
    assert_eq!(e.http.get(format!("{raw}/original")).send().await.unwrap().status(), 404, "o acesso acaba com a tarefa");
    assert!(fake.seen.lock().unwrap().is_empty(), "o servidor não converteu nada");
}

#[tokio::test]
async fn the_server_takes_over_when_no_pc_shows_up() {
    let (url, fake) = fake_converter("ok").await;
    let e = env_for_pc(true, 0, Some(url), Duration::from_millis(80), Duration::from_millis(600)).await;
    let id = e.for_pc("A").await;
    e.wait(&id, "done").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(fake.seen.lock().unwrap().is_empty(), "ainda esperava o PC");
    e.wait_versions(&id, "done").await;
    assert_eq!(fake.seen.lock().unwrap().len(), 1);
    assert_eq!(e.version(&id).await["on_pc"], false);
}

#[tokio::test]
async fn a_pc_that_vanishes_three_times_loses_its_turn() {
    let (url, fake) = fake_converter("ok").await;
    let e = env_for_pc(true, 0, Some(url), Duration::from_millis(80), LONG).await;
    let id = e.for_pc("A").await;
    for _ in 0..3 {
        let t = e.claim().await;
        let loan = format!("/{}", t["loan"].as_str().unwrap());
        assert_eq!(e.pc("PUT", &format!("{loan}/file?offset=0"), "meio").await.0, 200);
        for _ in 0..100 { if e.version(&id).await["on_pc"] == false { break; } tokio::time::sleep(Duration::from_millis(10)).await; }
        assert_eq!(e.pc("POST", &format!("{loan}/progress"), r#"{"progress":0.5}"#).await.0, 404, "a tarefa venceu");
        // Na última volta, o servidor já pode estar escrevendo o dele.
        let left = std::fs::read_dir(e.dir.path().join("data/staging")).unwrap().flatten().filter(|f| f.file_name().to_string_lossy().starts_with("pc-")).count();
        assert_eq!(left, 0);
    }
    e.wait_versions(&id, "done").await;
    assert_eq!(fake.seen.lock().unwrap().len(), 1, "o servidor assumiu");
}

#[tokio::test]
async fn closing_the_app_keeps_the_place_and_a_bad_file_never_gets_in() {
    let (url, fake) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let id = e.for_pc("A").await;
    // Fechar o app não conta como falha, por mais que se repita.
    for _ in 0..5 {
        let t = e.claim().await;
        assert_eq!(e.pc("DELETE", &format!("/{}", t["loan"].as_str().unwrap()), "").await.0, 204);
    }
    assert!(fake.seen.lock().unwrap().is_empty());
    let loan = format!("/{}", e.claim().await["loan"].as_str().unwrap());
    assert_eq!(e.pc("PUT", &format!("{loan}/file?offset=0"), "outra coisa").await.0, 200);
    assert_eq!(e.pc("POST", &format!("{loan}/finish"), r#"{"size":11}"#).await.0, 422);
    // O servidor faz no lugar.
    let v = e.wait_versions(&id, "done").await;
    assert_eq!(v["versions"][0]["size"], 4);
    assert_eq!(e.partials(), 0);
}

#[tokio::test]
async fn cancelling_reaches_the_pc() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let id = e.for_pc("A").await;
    let loan = format!("/{}", e.claim().await["loan"].as_str().unwrap());
    e.pc("PUT", &format!("{loan}/file?offset=0"), "meio").await;
    assert_eq!(e.call("DELETE", &format!("/{id}"), "admin", None).await.0, 204);
    assert_eq!(e.pc("POST", &format!("{loan}/progress"), r#"{"progress":0.5}"#).await.0, 404);
    assert_eq!(e.version(&id).await["status"], "cancelled");
    assert_eq!(e.partials(), 0);
}

#[tokio::test]
async fn a_pc_cannot_send_more_than_the_version_could_take() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    e.for_pc("A").await;
    let t = e.claim().await;
    let (loan, max) = (format!("/{}/file", t["loan"].as_str().unwrap()), t["max_size"].as_u64().unwrap() as usize);
    let chunk = t["chunk"].as_u64().unwrap() as usize;
    assert_eq!(e.pc("PUT", &format!("{loan}?offset=0"), vec![0u8; chunk]).await.0, 200, "um pedaço cheio passa");
    assert_eq!(e.pc("PUT", &format!("{loan}?offset={chunk}"), vec![0u8; max - chunk + 1]).await.0, 413);
}

#[tokio::test]
async fn restarting_the_server_is_not_the_pcs_fault() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let id = e.for_pc("A").await;
    e.claim().await;
    assert_eq!(e.version(&id).await["pc_tries"], 1);
    let q = Queue::open(e.queue.cfg.clone(), e.queue.jellyfin.clone()).unwrap();
    let v = &q.get(&id).unwrap().versions[0];
    assert_eq!((v.pc_tries, v.on_pc, v.for_pc()), (0, false, true));
}

/// Como o Jellyfin, faz do caminho o código do item.
fn code(path: &str) -> String { path.bytes().map(|b| format!("{b:02x}")).collect() }

/// Os vídeos que existem de verdade, cada um como um título.
fn on_disk(lib: &std::path::Path) -> Vec<Value> {
    let (mut found, mut dirs) = (vec![], vec![lib.to_path_buf()]);
    while let Some(d) = dirs.pop() {
        for p in std::fs::read_dir(d).into_iter().flatten().flatten().map(|f| f.path()) {
            if p.is_dir() { dirs.push(p); continue; }
            if media::video_extension(&p.to_string_lossy()).is_none() { continue; }
            let path = format!("/media/{}", p.strip_prefix(lib).unwrap().display());
            found.push(json!({"Id": code(&path), "MediaSources": [{"Id": code(&path), "Path": path}]}));
        }
    }
    found
}

/// A biblioteca do Jellyfin simulado: "f1" é um filme e "5e" uma série de dois episódios.
fn shelf(q: &std::collections::HashMap<String, String>) -> Vec<Value> {
    let source = |path: &str, size: u64| json!({"Path": path, "Size": size, "RunTimeTicks": 80_000_000, "Bitrate": 20_000_000,
        "MediaStreams": [{"Type": "Video", "Width": 1920, "Height": 1080, "VideoRange": "SDR"}, {"Type": "Audio"}]});
    let film = |path: &str| json!({"Type": "Movie", "Name": "Velho", "ProviderIds": {"Tmdb": "77"}, "ProductionYear": 1999, "MediaSources": [source("/media/movies/Velho (1999)/Velho (1999) - 720p.mp4", 9), source(path, 5)]});
    let episode = |n: u64| json!({"Type": "Episode", "SeriesName": "Dark", "SeriesId": "5e", "ParentIndexNumber": 1, "IndexNumber": n, "MediaSources": [source(&format!("/media/series/Dark/S01E0{n}.mkv"), 5)]});
    let series = |id: &str, path: &str| json!({"Type": "Series", "ProviderIds": {"Tmdb": "70523"}, "Id": id, "Path": path});
    match (q.get("ids").map(String::as_str), q.get("parentId").map(String::as_str)) {
        (Some("f1"), _) => vec![film("/media/movies/Velho (1999)/Velho (1999).mkv")],
        (Some("f2"), _) => vec![film("/media/movies/Velho (1999)/velho.1080p.mkv")],
        (Some("f3"), _) => vec![film("/media/movies/fora.mkv")],
        (Some("f4"), _) => vec![film("/media/../data/jobs.json")],
        (Some("f5"), _) => vec![film("/etc/passwd")],
        // Dublado e legendado em arquivos separados.
        (Some("f6"), _) => vec![json!({"Type": "Movie", "Name": "Velho", "ProductionYear": 1999, "MediaSources": [
            source("/media/movies/Velho (1999)/Velho (1999) - Dublado.mkv", 5), source("/media/movies/Velho (1999)/Velho (1999) - Legendado.mkv", 6)]})],
        (Some("5e"), _) => vec![series("5e", "/media/series/Dark")],
        (Some("5c"), _) => vec![series("5c", "/media/series-720p/Dark")],
        // O segundo episódio, na série das cópias.
        (Some("e2"), _) => vec![json!({"Type": "Episode", "Id": "e2", "SeriesId": "5c", "ParentIndexNumber": 1, "IndexNumber": 2})],
        (Some("52"), _) => vec![json!({"Type": "Season", "Id": "52", "SeriesId": "5e", "IndexNumber": 2})],
        (None, Some("5e")) => vec![episode(1), episode(2)],
        (None, None) => vec![series("5c", "/media/series-720p/Dark"), series("5e", "/media/series/Dark")],
        _ => vec![],
    }
}

impl Env {
    async fn copies(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self.http.post(format!("{}/autoflix/library/{path}", self.api)).header("Authorization", "admin").json(&body).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    fn stock(&self, path: &str) {
        let p = self.lib(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"original").unwrap();
    }
}

#[tokio::test]
async fn copies_of_a_film_already_in_the_library() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    e.stock("movies/Velho (1999)/Velho (1999).mkv");
    let (_, v) = e.copies("estimate", json!({"item": "f1"})).await;
    assert_eq!((&v["titles"], &v["pc"], &v["versions"][0]["size"], &v["versions"][0]["duration"]), (&json!(1), &json!(true), &json!(3_160_000), &json!(8.0)));

    let ask = json!({"item": "f1", "versions": ["720p"]});
    assert_eq!(e.copies("copies", ask.clone()).await, (200, json!({"added": 1})));
    let id = e.call("GET", "", "admin", None).await.1[0]["id"].as_str().unwrap().to_string();
    let v = e.wait_versions(&id, "done").await;
    assert_eq!((&v["url"], &v["status"], &v["downloaded"]), (&Value::Null, &json!("done"), &json!(8)));
    assert!(e.lib("movies/Velho (1999)/Velho (1999) - 720p.mp4").exists());
    // Pedir de novo não refaz, e a estimativa explica.
    assert_eq!(e.copies("copies", ask).await, (200, json!({"added": 0})));
    assert_eq!(e.copies("estimate", json!({"item": "f1"})).await.1["versions"][0], json!({"kind": "720p", "skipped": "já existe na biblioteca"}));
    assert_eq!(e.call("DELETE", &format!("/{id}"), "admin", None).await.0, 204);
    assert!(e.lib("movies/Velho (1999)/Velho (1999).mkv").exists(), "tirar da lista não apaga nada");
}

#[tokio::test]
async fn copies_of_a_whole_series_go_in_order_and_once() {
    let (url, fake) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    e.stock("series/Dark/S01E01.mkv");
    e.stock("series/Dark/S01E02.mkv");
    let slow = e.import("lento.mkv", "Lento").await;
    e.wait(&slow, "downloading").await;
    let ask = json!({"item": "5e", "versions": ["720p"]});
    assert_eq!(e.copies("estimate", json!({"item": "5e"})).await.1["versions"][0]["count"], 2);
    // O app junta a série com a das cópias, e o cartão pode apontar para qualquer uma.
    for (item, titles) in [("5c", 2), ("e2", 1), ("52", 0)] { assert_eq!(e.copies("estimate", json!({"item": item})).await.1["titles"], titles, "{item}"); }
    assert_eq!(e.copies("copies", ask.clone()).await.1, json!({"added": 2}));
    assert_eq!(e.copies("copies", ask).await.1, json!({"added": 0}), "já estão na fila");
    e.call("DELETE", &format!("/{slow}"), "admin", None).await;
    for _ in 0..250 { if e.lib("series-720p/Dark/S01E02.mp4").exists() { break; } tokio::time::sleep(Duration::from_millis(20)).await; }
    assert_eq!(*fake.seen.lock().unwrap(), ["S01E01 720p", "S01E02 720p"]);
}

#[tokio::test]
async fn copies_never_leave_the_library_or_split_a_film_in_two() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    e.stock("movies/Velho (1999)/velho.1080p.mkv");
    e.stock("movies/fora.mkv");
    let (_, v) = e.copies("estimate", json!({"item": "f2"})).await;
    assert!(v["versions"][0]["skipped"].as_str().unwrap().contains("nome da pasta"), "{v}");
    for (item, titles) in [("f3", 1), ("f4", 0), ("f5", 0)] {
        assert_eq!(e.copies("estimate", json!({"item": item})).await.1["titles"], titles, "só o que está dentro da biblioteca: {item}");
    }
    for item in ["f2", "f3", "f4", "f5", "aa"] { assert_eq!(e.copies("copies", json!({"item": item, "versions": ["720p"]})).await.1, json!({"added": 0})); }
    assert_eq!(e.copies("copies", json!({"item": "x&y", "versions": []})).await.0, 500);
}

#[tokio::test]
async fn nothing_is_written_where_the_library_should_be_mounted() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config { jellyfin: "http://x".into(), jellyfin_key: None, tmdb: String::new(), tmdb_token: None, anilist: String::new(), anime_list: String::new(), library: dir.path().join("lib"), data: dir.path().into(), min_free: 0, max_staging: u64::MAX, allow_private: true, converter: None,
        retry: Duration::from_millis(5), jellyfin_library: "/media".into(), loan_ttl: Duration::ZERO, pc_wait: Duration::ZERO, library_is_mount: true, qbittorrent: None, prowlarr: None, subtitles: Default::default(), follow_every: Duration::ZERO, torrent_poll: Duration::ZERO };
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    let part = dir.path().join("a.part");
    std::fs::write(&part, "filme").unwrap();
    let jellyfin = Jellyfin { http: reqwest::Client::new(), base: "http://x".into(), key: None, library: "/media".into(), scans: Default::default() };
    let q = Queue::open(cfg, jellyfin.clone()).unwrap();
    let put = q.place("a", &part, std::path::Path::new("movies/A/A.mkv"));
    assert!(tokio::time::timeout(Duration::from_millis(100), put).await.is_err(), "espera a montagem voltar");
    assert!(part.exists() && std::fs::read_dir(dir.path().join("lib")).unwrap().count() == 0);
    // /proc está sempre montado.
    let q = Queue::open(Config { library: "/proc".into(), ..q.cfg.clone() }, jellyfin).unwrap();
    assert!(q.library_ready());
    assert_eq!(q.room(5), 10, "o recebido e o cache de envio");
}

#[tokio::test]
async fn what_does_not_fit_under_the_cap_waits_its_turn() {
    // A versão em 720p reserva 3,16 MB, e o filme tem 0,3 MB.
    let (url, _) = fake_converter("ok").await;
    let e = env_capped(true, 0, Some(url), LONG, LONG, 3_300_000).await;
    let (a, b) = (e.for_pc("A").await, e.for_pc("B").await);
    e.wait(&b, "done").await;
    assert_eq!(e.claim().await["job"], json!(a));
    let (s, _) = e.pc("POST", "", r#"{"pc":"outro"}"#).await;
    assert_eq!((s, &e.version(&b).await["status"]), (204, &json!("waiting_space")), "duas conversões passariam do teto");
    let c = e.import("filme.mkv", "C").await;
    e.wait(&c, "waiting_space").await;
    assert!(!e.lib("movies/C (2026)").exists());

    e.call("DELETE", &format!("/{a}"), "admin", None).await;
    e.wait(&c, "done").await;
    assert_eq!(e.claim().await["job"], json!(b));
}

#[tokio::test]
async fn a_file_above_the_cap_still_comes_in_alone() {
    let e = env_capped(true, 0, None, LONG, LONG, 1000).await;
    let id = e.import("filme.mkv", "Enorme").await;
    e.wait(&id, "done").await;
}

const PIECE: usize = loans::CHUNK;

impl Env {
    async fn send(&self, name: &str, size: usize, media: Value) -> (u16, Value) {
        let r = self.http.post(format!("{}/autoflix/uploads", self.api)).header("Authorization", "admin")
            .json(&json!({"name": name, "size": size, "media": media, "versions": ["720p"]})).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    async fn piece(&self, id: &str, offset: usize, bytes: Vec<u8>) -> (u16, Value) {
        let r = self.http.put(format!("{}/autoflix/uploads/{id}?offset={offset}", self.api)).header("Authorization", "admin").body(bytes).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    async fn arrived(&self, id: &str) -> (u16, Value) {
        let r = self.http.get(format!("{}/autoflix/uploads/{id}", self.api)).header("Authorization", "admin").send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn a_file_from_the_computer_arrives_in_pieces() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    assert_eq!(e.send("nota.txt", 5, film("A")).await.0, 400);
    assert_eq!(e.send("a.mkv", 0, film("A")).await.0, 400);
    let (s, v) = e.send("Meu.Filme.MKV", 9, film("A")).await;
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!((s, &v["status"]), (201, &json!("uploading")));
    assert_eq!(e.piece(&id, 0, b"meio".to_vec()).await, (200, json!({"received": 4})));
    assert_eq!(e.piece(&id, 0, b"meio".to_vec()).await, (409, json!({"received": 4})), "o app se acerta pelo que já chegou");
    assert_eq!(e.piece(&id, 4, b"grande demais".to_vec()).await.0, 413);
    assert_eq!(e.arrived(&id).await.1["received"], 4);
    assert_eq!(e.piece(&id, 4, b" filme".to_vec()[..5].to_vec()).await.0, 200);
    e.wait_versions(&id, "done").await;
    assert_eq!(std::fs::read(e.lib("movies/A (2026)/A (2026).mkv")).unwrap(), b"meio film");
    assert!(e.lib("movies/A (2026)/A (2026) - 720p.mp4").exists());
    assert_eq!(e.partials(), 0);
    assert_eq!(e.arrived(&id).await.0, 404);
    assert_eq!(e.send("outro.mkv", 9, film("A")).await.0, 409, "não troca o que já está lá");
}

#[tokio::test]
async fn uploads_need_an_administrator_and_a_real_video() {
    let (url, _) = fake_converter("ilegivel").await;
    let e = env_with(true, 0, Some(url)).await;
    let r = e.http.put(format!("{}/autoflix/uploads/x?offset=0", e.api)).header("Authorization", "comum").body("x").send().await.unwrap();
    assert_eq!(r.status(), 403);
    let id = e.send("a.mkv", 3, film("A")).await.1["id"].as_str().unwrap().to_string();
    e.piece(&id, 0, b"lix".to_vec()).await;
    assert!(e.wait(&id, "failed").await["error"].as_str().unwrap().contains("legível"));
    assert!(!e.lib("movies/A (2026)").exists());
    assert_eq!(e.partials(), 0);
}

#[tokio::test]
async fn cancelling_an_upload_frees_its_place_for_the_next() {
    let e = env_capped(true, 0, None, LONG, LONG, 10).await;
    let new = |t: &'static str| json!({"type": "movie", "title": t, "year": 2026});
    let start = async |t| {
        let r = e.http.post(format!("{}/autoflix/uploads", e.api)).header("Authorization", "admin").json(&json!({"name": "a.mkv", "size": 8, "media": new(t)})).send().await.unwrap();
        r.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_string()
    };
    let (a, b) = (start("A").await, start("B").await);
    assert_eq!(e.piece(&a, 0, b"1234".to_vec()).await.0, 200);
    assert_eq!(e.piece(&b, 0, b"1234".to_vec()).await.0, 507, "os dois juntos passam do teto");
    e.call("DELETE", &format!("/{a}"), "admin", None).await;
    assert_eq!(e.partials(), 0);
    assert_eq!(e.piece(&a, 4, b"5678".to_vec()).await.0, 404);
    assert_eq!(e.piece(&b, 0, b"12345678".to_vec()).await.0, 200);
    e.wait(&b, "done").await;
}

#[tokio::test]
async fn an_upload_survives_a_server_restart() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config { jellyfin: "http://127.0.0.1:1".into(), jellyfin_key: None, tmdb: String::new(), tmdb_token: None, anilist: String::new(), anime_list: String::new(), library: dir.path().join("lib"), data: dir.path().into(), min_free: 0, max_staging: u64::MAX,
        allow_private: true, converter: None, retry: Duration::from_millis(5), jellyfin_library: "/media".into(), loan_ttl: LONG, pc_wait: LONG, library_is_mount: false, qbittorrent: None, prowlarr: None, subtitles: Default::default(), follow_every: Duration::ZERO, torrent_poll: Duration::ZERO };
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    let open = || Queue::open(cfg.clone(), Jellyfin { http: reqwest::Client::new(), base: "http://127.0.0.1:1".into(), key: None, library: "/media".into(), scans: Default::default() }).unwrap();
    let new = |title: &str, size: usize| uploads::NewUpload { ids: None, name: "a.mkv".into(), size: size as u64, media: serde_json::from_value(film(title)).unwrap(), versions: vec![], prefer_pc: false };

    let q = open();
    let half = q.add_upload(new("Metade", PIECE + 5)).map_err(|e| e.1).unwrap().id;
    q.upload(&half, 0, &vec![1; PIECE]).await.map_err(|e| e.1).unwrap().unwrap();
    // Um pedaço que ficou pela metade quando a luz caiu.
    std::fs::OpenOptions::new().append(true).open(q.upload_part(&half)).unwrap().set_len(PIECE as u64 + 3).unwrap();
    std::fs::write(dir.path().join("staging/velho.upload"), "x").unwrap();
    drop(q);
    let q = open();
    assert_eq!(q.get(&half).unwrap().downloaded, PIECE as u64);
    assert_eq!(q.uploaded(&half).await.map_err(|e| e.1).unwrap(), PIECE as u64);
    assert!(!dir.path().join("staging/velho.upload").exists());

    // Chegou inteiro, e o servidor caiu antes de guardar.
    let whole = q.add_upload(new("Inteiro", 4)).map_err(|e| e.1).unwrap().id;
    std::fs::write(q.upload_part(&whole), "tudo").unwrap();
    q.update(&whole, true, |j| j.downloaded = 4);
    // Já estava guardado, e o servidor caiu antes de anotar.
    let kept = q.add_upload(new("Guardado", 4)).map_err(|e| e.1).unwrap().id;
    q.update(&kept, true, |j| j.status = jobs::Status::Processing);
    std::fs::create_dir_all(dir.path().join("lib/movies/Guardado (2026)")).unwrap();
    std::fs::write(dir.path().join("lib/movies/Guardado (2026)/Guardado (2026).mkv"), "tudo").unwrap();
    drop(q);
    let q = open();
    tokio::spawn(q.clone().run());
    for id in [&whole, &kept] {
        for _ in 0..200 { if q.get(id).unwrap().status == jobs::Status::Done { break; } tokio::time::sleep(Duration::from_millis(10)).await; }
        assert_eq!(q.get(id).unwrap().status, jobs::Status::Done, "{:?}", q.get(id).unwrap().error);
    }
    assert_eq!(std::fs::read(dir.path().join("lib/movies/Inteiro (2026)/Inteiro (2026).mkv")).unwrap(), b"tudo");
}

const SRT: &str = "1\n00:00:01,000 --> 00:00:02,000\nOlá\n";

impl Env {
    async fn subtitle(&self, method: &str, path: &str, query: &[(&str, &str)], body: impl Into<reqwest::Body>) -> (u16, Value) {
        let r = self.http.request(method.parse().unwrap(), format!("{}/autoflix/{path}", self.api)).query(query).header("Authorization", "admin").body(body).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn a_subtitle_goes_beside_the_film_and_its_copies() {
    let e = env(true, 0).await;
    e.stock("movies/Velho (1999)/Velho (1999).mkv");
    e.stock("movies/Velho (1999)/Velho (1999) - 720p.mp4");
    let file = "movies/Velho (1999)/Velho (1999).mkv";
    let at = |extra: &[(&'static str, &'static str)]| [&[("item", "f1"), ("file", file)], extra].concat();
    let new = at(&[("language", "pt-BR"), ("format", "srt")]);
    assert_eq!(e.subtitle("PUT", "library/subtitles", &new, "nada disso").await.0, 400);
    assert_eq!(e.subtitle("PUT", "library/subtitles", &new, SRT).await.0, 204);
    for v in ["", " - 720p"] { assert_eq!(std::fs::read_to_string(e.lib(&format!("movies/Velho (1999)/Velho (1999){v}.pt-BR.srt"))).unwrap(), SRT); }
    let list = e.subtitle("GET", "library/subtitles", &[("item", "f1")], "").await.1;
    assert_eq!(list[0]["files"], json!([{"path": file, "audio": null, "edition": null, "subtitles": [{"name": "pt-BR.srt", "language": "pt-BR", "forced": false, "sdh": false}]}]));
    // Só arquivos do próprio item, e só legendas.
    for other in ["movies/Velho (1999)/Velho (1999) - 720p.mp4", "../data/jobs.json"] {
        assert_eq!(e.subtitle("PUT", "library/subtitles", &[("item", "f1"), ("file", other), ("language", "pt-BR"), ("format", "srt")], SRT).await.0, 404);
    }
    assert_eq!(e.subtitle("DELETE", "library/subtitles", &at(&[("name", "../../x")]), "").await.0, 404);
    assert_eq!(e.subtitle("DELETE", "library/subtitles", &at(&[("name", "pt-BR.srt")]), "").await.0, 204);
    assert_eq!(std::fs::read_dir(e.lib("movies/Velho (1999)")).unwrap().count(), 2);
}

#[tokio::test]
async fn each_edition_and_episode_keeps_its_own_subtitles() {
    let e = env(true, 0).await;
    for f in ["movies/Velho (1999)/Velho (1999) - Dublado.mkv", "movies/Velho (1999)/Velho (1999) - Legendado.mkv", "series/Dark/S01E01.mkv", "series/Dark/S01E02.mkv", "series-720p/Dark/S01E02.mp4"] { e.stock(f); }
    let list = e.subtitle("GET", "library/subtitles", &[("item", "f6")], "").await.1;
    assert_eq!(list[0]["files"].as_array().unwrap().iter().map(|f| f["edition"].as_str().unwrap()).collect::<Vec<_>>(), ["Legendado", "Dublado"]);
    let list = e.subtitle("GET", "library/subtitles", &[("item", "5e")], "").await.1;
    assert_eq!((list.as_array().unwrap().len(), &list[1]["episode"], &list[1]["files"][0]["edition"]), (2, &json!(2), &Value::Null));
    let ep = [("item", "5e"), ("file", "series/Dark/S01E02.mkv"), ("language", "en"), ("forced", "true"), ("format", "srt")];
    assert_eq!(e.subtitle("PUT", "library/subtitles", &ep, SRT).await.0, 204);
    assert!(e.lib("series/Dark/S01E02.en.forced.srt").exists() && e.lib("series-720p/Dark/S01E02.en.forced.srt").exists());
}

#[tokio::test]
async fn a_subtitle_sent_with_the_video_arrives_with_it() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let id = e.send("a.mkv", 4, film("A")).await.1["id"].as_str().unwrap().to_string();
    let tags = [("language", "pt-BR"), ("format", "srt")];
    let latin = encoding_rs::WINDOWS_1252.encode(SRT).0.into_owned();
    assert_eq!(e.subtitle("PUT", &format!("imports/{id}/subtitles"), &tags, latin).await.0, 204);
    e.piece(&id, 0, b"tudo".to_vec()).await;
    e.wait_versions(&id, "done").await;
    for v in ["", " - 720p"] { assert_eq!(std::fs::read_to_string(e.lib(&format!("movies/A (2026)/A (2026){v}.pt-BR.srt"))).unwrap(), SRT, "a cópia também leva"); }
    assert_eq!(e.partials(), 0);
    assert_eq!(e.subtitle("PUT", &format!("imports/{id}/subtitles"), &tags, SRT).await.0, 409);

    let id = e.send("b.mkv", 4, film("B")).await.1["id"].as_str().unwrap().to_string();
    e.subtitle("PUT", &format!("imports/{id}/subtitles"), &tags, SRT).await;
    e.call("DELETE", &format!("/{id}"), "admin", None).await;
    assert_eq!(e.partials(), 0, "cancelar leva a legenda junto");
}

#[tokio::test]
async fn dubbed_and_subtitled_files_are_versions_of_one_title() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let tagged = |audio: &str| { let mut m = film("A"); m["audio"] = json!(audio); m };
    let mut ids = vec![];
    // Um não atrapalha o outro nem a caminho; o mesmo duas vezes, sim.
    for (audio, body) in [("dubbed", "dub!"), ("subtitled", "leg!")] {
        let (code, job) = e.send("a.mkv", 4, tagged(audio)).await;
        assert_eq!((code, &job["media"]["audio"]), (201, &json!(audio)));
        assert_eq!(e.send("a.mkv", 4, tagged(audio)).await.0, 409);
        ids.push((job["id"].as_str().unwrap().to_string(), body));
    }
    let tags = [("language", "pt-BR"), ("format", "srt")];
    assert_eq!(e.subtitle("PUT", &format!("imports/{}/subtitles", ids[1].0), &tags, SRT).await.0, 204);
    for (id, body) in &ids { e.piece(id, 0, body.as_bytes().to_vec()).await; }
    for (id, _) in &ids { e.wait_versions(id, "done").await; }
    let mut names: Vec<_> = std::fs::read_dir(e.lib("movies/A (2026)")).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["A (2026) - Dublado 720p.mp4", "A (2026) - Dublado.mkv", "A (2026) - Legendado 720p.mp4",
        "A (2026) - Legendado 720p.pt-BR.srt", "A (2026) - Legendado.mkv", "A (2026) - Legendado.pt-BR.srt"]);
    assert_eq!(e.send("a.mkv", 4, tagged("dubbed")).await.0, 409, "já está na biblioteca");
    assert_eq!(e.send("a.mkv", 4, tagged("outra")).await.0, 422);
}

#[tokio::test]
async fn each_tagged_file_gets_its_own_copies() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    for f in ["Dublado", "Legendado"] { e.stock(&format!("movies/Velho (1999)/Velho (1999) - {f}.mkv")); }
    assert_eq!(e.copies("copies", json!({"item": "f6", "versions": ["720p"]})).await, (200, json!({"added": 2})));
    for f in ["Dublado", "Legendado"] {
        let copy = e.lib(&format!("movies/Velho (1999)/Velho (1999) - {f} 720p.mp4"));
        for _ in 0..250 { if copy.exists() { break; } tokio::time::sleep(Duration::from_millis(20)).await; }
        assert!(copy.exists(), "{f}");
    }
    // A legenda de um não vai para a cópia do outro.
    let at = [("item", "f6"), ("file", "movies/Velho (1999)/Velho (1999) - Dublado.mkv"), ("language", "pt-BR"), ("format", "srt")];
    assert_eq!(e.subtitle("PUT", "library/subtitles", &at, SRT).await.0, 204);
    assert!(e.lib("movies/Velho (1999)/Velho (1999) - Dublado 720p.pt-BR.srt").exists());
    assert!(!e.lib("movies/Velho (1999)/Velho (1999) - Legendado 720p.pt-BR.srt").exists());
}

impl Env {
    async fn retag(&self, item: &str, files: &[&str], audio: Option<&str>) -> (u16, Value) {
        let r = self.http.put(format!("{}/autoflix/library/audio", self.api)).header("Authorization", "admin")
            .json(&json!({"item": item, "files": files, "audio": audio})).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    fn names(&self, dir: &str) -> Vec<String> {
        let mut all: Vec<_> = std::fs::read_dir(self.lib(dir)).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
        all.sort();
        all
    }
}

#[tokio::test]
async fn a_tag_put_later_renames_the_video_its_copies_and_subtitles() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let (dir, file) = ("movies/Velho (1999)", "movies/Velho (1999)/Velho (1999).mkv");
    e.stock(file);
    e.copies("copies", json!({"item": "f1", "versions": ["720p"]})).await;
    let id = e.call("GET", "", "admin", None).await.1[0]["id"].as_str().unwrap().to_string();
    e.wait_versions(&id, "done").await;
    e.subtitle("PUT", "library/subtitles", &[("item", "f1"), ("file", file), ("language", "pt-BR"), ("format", "srt")], SRT).await;
    let shelf = e.subtitle("GET", "library/subtitles", &[("item", "f1")], "").await.1;
    assert_eq!((&shelf[0]["title"], &shelf[0]["year"]), (&json!("Velho"), &json!(1999)));

    let (refreshed, old) = (e.refreshed.load(Ordering::SeqCst), code("/media/movies/Velho (1999)/Velho (1999).mkv"));
    // Quem está assistindo não perde o arquivo.
    e.made.lock().unwrap().push(json!({"NowPlayingItem": {"Id": old}}));
    assert_eq!(e.retag("f1", &[file], Some("dubbed")).await.0, 409);
    e.made.lock().unwrap().clear();
    assert_eq!(e.retag("f1", &[file], Some("dubbed")).await.1["changed"], 1);
    // O progresso, o nome e a capa vão para o item novo.
    let new = code("/media/movies/Velho (1999)/Velho (1999) - Dublado.mkv");
    let made = std::mem::take(&mut *e.made.lock().unwrap());
    assert!(made.contains(&json!({"marks": new, "user": "a", "is": {"PlaybackPositionTicks": 5}})), "{made:?}");
    assert!(made.contains(&json!({"details": new, "is": {"Id": new, "Name": "Corrigido", "ImageTags": {"Primary": "x"}}})), "{made:?}");
    assert!(made.contains(&json!({"image": new, "is": "Y2FwYQ=="})), "{made:?}");
    assert!(!made.iter().any(|m| m["user"] == "b"), "{made:?}");
    assert_eq!(std::fs::read_dir(e.dir.path().join("data/carry")).unwrap().count(), 0);
    assert_eq!(e.names(dir), ["Velho (1999) - Dublado 720p.mp4", "Velho (1999) - Dublado 720p.pt-BR.srt", "Velho (1999) - Dublado.mkv", "Velho (1999) - Dublado.pt-BR.srt"]);
    // A lista de importações acompanha.
    let job = e.call("GET", &format!("/{id}"), "admin", None).await.1;
    assert_eq!((&job["path"], &job["media"]["audio"]), (&json!("movies/Velho (1999)/Velho (1999) - Dublado.mkv"), &json!("dubbed")));
    assert!(e.refreshed.load(Ordering::SeqCst) > refreshed, "o Jellyfin fica sabendo");
    assert_eq!(e.retag("f1", &[file], Some("dual")).await.0, 404, "o nome antigo não existe mais");
}

#[tokio::test]
async fn a_tag_never_writes_over_another_file() {
    let e = env(true, 0).await;
    let (dir, dub, leg) = ("movies/Velho (1999)", "movies/Velho (1999)/Velho (1999) - Dublado.mkv", "movies/Velho (1999)/Velho (1999) - Legendado.mkv");
    for f in [dub, leg] { e.stock(f); }
    assert_eq!(e.retag("f6", &[dub], Some("subtitled")).await.0, 409);
    // Os que o Jellyfin ainda não viu também contam: outro vídeo, e uma legenda perdida.
    for f in ["Velho (1999) - Dual áudio.mp4", "Velho (1999) - Dual áudio.en.srt"] {
        let stray = format!("{dir}/{f}");
        e.stock(&stray);
        if f.ends_with("srt") { e.stock(&format!("{dir}/Velho (1999) - Dublado.en.srt")); }
        let before = e.names(dir);
        assert_eq!(e.retag("f6", &[dub], Some("dual")).await.0, 409, "{f}");
        assert_eq!(e.names(dir), before);
        std::fs::remove_file(e.lib(&stray)).unwrap();
    }
    assert_eq!(e.retag("f6", &["../data/jobs.json"], None).await.0, 404);
    assert_eq!(e.retag("f6", &[dub], Some("dubbed")).await.1["changed"], 0);
    assert_eq!(e.retag("f6", &[dub], None).await.0, 200);
    assert_eq!(e.names(dir), ["Velho (1999) - Legendado.mkv", "Velho (1999).en.srt", "Velho (1999).mkv"]);
}

#[tokio::test]
async fn a_whole_series_gets_its_tag_at_once() {
    let e = env(true, 0).await;
    let files = ["series/Dark/S01E01.mkv", "series/Dark/S01E02.mkv"];
    for f in files { e.stock(f); }
    e.stock("series-720p/Dark/S01E02.mp4");
    assert_eq!(e.retag("5e", &files, Some("subtitled")).await.1, json!({"changed": 2, "item": "5e"}));
    assert_eq!(e.names("series/Dark"), ["S01E01 - Legendado.mkv", "S01E02 - Legendado.mkv"]);
    assert_eq!(e.names("series-720p/Dark"), ["S01E02 - Legendado.mp4"]);
}

#[tokio::test]
async fn a_video_still_being_converted_keeps_its_name() {
    let (url, _) = fake_converter("ok").await;
    let e = env_with(true, 0, Some(url)).await;
    let file = "movies/Velho (1999)/Velho (1999).mkv";
    e.stock(file);
    e.copies("copies", json!({"item": "f1", "versions": ["720p"], "prefer_pc": true})).await;
    assert_eq!(e.retag("f1", &[file], Some("dubbed")).await.0, 409);
    assert!(e.lib(file).exists());
}

#[tokio::test]
async fn tells_when_backups_stop() {
    let e = env(true, 0).await;
    let ask = async |who: &str| {
        let r = e.http.get(format!("{}/autoflix/backup", e.api)).header("Authorization", who).send().await.unwrap();
        (r.status().as_u16(), r.json::<Value>().await.unwrap())
    };
    assert_eq!(ask("comum").await.0, 403);
    assert_eq!(ask("admin").await, (200, Value::Null));
    let mark = std::fs::File::create(e.dir.path().join("data/last-backup")).unwrap();
    assert_eq!(ask("admin").await.1, json!({"days": 0, "late": false}));
    mark.set_modified(std::time::SystemTime::now() - Duration::from_secs(4 * 86400 + 60)).unwrap();
    assert_eq!(ask("admin").await.1, json!({"days": 4, "late": true}));
}

#[tokio::test]
async fn says_what_has_not_reached_the_drive() {
    let e = env(true, 0).await;
    let id = e.import("filme.mkv", "Filme").await;
    e.wait(&id, "done").await;
    let file = "movies/Filme (2026)/Filme (2026).mkv";
    let mut cfg = e.queue.cfg.clone();
    cfg.library_is_mount = true;
    let queue = Queue::open(cfg, Jellyfin { http: reqwest::Client::new(), base: e.files.clone(), key: None, library: "/media".into(), scans: Default::default() }).unwrap();
    let job = async || queue.with_drive(queue.list()).await.pop().unwrap();
    assert_eq!(json!(job().await)["drive"], Value::Null);

    let report = |transferring: Value| std::fs::write(e.dir.path().join("enviando.json"), json!({"queue": {"queue": [{"name": file, "tries": 1}]}, "stats": {"transferring": transferring}}).to_string()).unwrap();
    report(json!([]));
    assert_eq!(json!(job().await)["drive"], json!({"progress": null, "stuck": false}));
    report(json!([{"name": file, "bytes": 1, "size": 4}]));
    assert_eq!(json!(job().await)["drive"], json!({"progress": 0.25, "stuck": false}));
    assert_eq!(json!(queue.waiting_for_drive().await), json!({"waiting": 1, "stuck": []}));

    let ago = |s| std::time::SystemTime::now() - Duration::from_secs(s);
    let touch = |p: std::path::PathBuf, t| std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    touch(e.dir.path().join("lib").join(file), ago(3 * 3600));
    assert_eq!(json!(queue.waiting_for_drive().await), json!({"waiting": 1, "stuck": ["Filme (2026)"]}));
    // Nada disso vai para o disco, e um relato velho não vale.
    assert!(!std::fs::read_to_string(e.dir.path().join("data/jobs.json")).unwrap().contains("drive"));
    touch(e.dir.path().join("enviando.json"), ago(120));
    assert_eq!(json!(queue.waiting_for_drive().await)["waiting"], 0);
    std::fs::write(e.dir.path().join("enviando.json"), r#"{"queue": {"queue": null}, "stats": {}}"#).unwrap();
    assert_eq!(json!(job().await)["drive"], Value::Null);
}

/// O que o Jellyfin simulado sabe de quem é cada título. A cópia de "Dark" não conta.
fn owned() -> Vec<Value> {
    vec![json!({"Type": "Movie", "Id": "f1", "Path": "/media/movies/Duna (1984)/Duna (1984).mkv", "ProviderIds": {"Tmdb": "841"}}),
        json!({"Type": "Series", "Id": "5c", "Path": "/media/series-720p/Dark", "ProviderIds": {"Tmdb": "70523"}}),
        json!({"Type": "Series", "Id": "5e", "Path": "/media/series/Dark", "ProviderIds": {"Tmdb": "70523"}}),
        // O mesmo número, mas de filme: não é a série.
        json!({"Type": "Movie", "Id": "xx", "Path": "/media/movies/X/X.mkv", "ProviderIds": {"Tmdb": "70523"}})]
}

impl Env {
    async fn ask(&self, path: &str) -> (u16, Value) {
        let r = self.http.get(format!("{}/autoflix/{path}", self.api)).header("Authorization", "admin").send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
}

#[tokio::test]
async fn finds_titles_and_what_is_already_there() {
    let e = env(true, 0).await;
    let years = |v: &Value| v.as_array().unwrap().iter().map(|f| f["year"].clone()).collect::<Vec<_>>();
    let (s, all) = e.ask("search?q=Duna&language=pt-BR").await;
    assert_eq!((s, years(&all)), (200, vec![json!(1984), json!(2021), Value::Null]), "{all}");
    assert_eq!((&all[0]["item"], &all[0]["poster"], &all[1]["item"]), (&json!("f1"), &Value::Null, &Value::Null));
    assert_eq!((&all[1]["ids"], &all[1]["poster"]), (&json!({"tmdb": 438631}), &json!("https://image.tmdb.org/t/p/w342/p.jpg")));
    // O ano vem à frente, no campo dele ou junto do nome.
    assert_eq!(years(&e.ask("search?q=Duna&year=2021").await.1)[0], 2021);
    assert_eq!(years(&e.ask("search?q=Duna%202021").await.1)[0], 2021);
    // Um idioma estranho não chega ao TMDB, e a mesma pergunta não é repetida.
    e.ask("search?q=Duna&language=x%26y%3D1").await;
    let asked: Vec<Value> = e.made.lock().unwrap().iter().filter(|m| m["asked"].is_string()).cloned().collect();
    assert_eq!(asked, [json!({"asked": "Duna", "in": "pt-BR"}), json!({"asked": "Duna 2021", "in": "pt-BR"})]);
    assert_eq!(e.ask("search?q=%20").await, (200, json!([])));
    assert_eq!(e.ask("search?q=Dark").await.1[0]["title"], "Dark", "o título exato vem antes do mais popular");

    let (s, dark) = e.ask("titles/series/70523").await;
    assert_eq!((s, &dark["item"], &dark["ids"]), (200, &json!("5e"), &json!({"tmdb": 70523, "tvdb": 334824})), "{dark}");
    assert_eq!((&dark["seasons"][0]["have"], &dark["seasons"][1]["have"], &dark["seasons"][1]["episodes"]), (&json!([]), &json!([1, 2]), &json!(10)));
    assert_eq!(e.ask("titles/movie/9").await.0, 404);
    let r = e.http.get(format!("{}/autoflix/search?q=Duna", e.api)).header("Authorization", "comum").send().await.unwrap();
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn a_server_without_the_key_says_so() {
    let e = env(true, 0).await;
    for (token, code) in [(None, 503), (Some("outra.chave".to_string()), 502)] {
        let (app, _) = build(Config { tmdb_token: token, data: e.dir.path().join("outra"), ..e.queue.cfg.clone() }).unwrap();
        let r = e.http.get(format!("{}/autoflix/search?q=Duna", serve(app).await)).header("Authorization", "admin").send().await.unwrap();
        assert_eq!(r.status().as_u16(), code);
        assert!(r.json::<Value>().await.unwrap()["error"].as_str().unwrap().contains("chave"));
    }
}

#[tokio::test]
async fn a_new_title_says_who_it_is_and_an_old_one_is_left_alone() {
    let e = env(true, 0).await;
    let send = async |media: Value, ids: Value| {
        let (s, v) = e.call("POST", "", "admin", Some(json!({"url": format!("{}/filme.mkv", e.files), "media": media, "ids": ids}))).await;
        assert_eq!(s, 201, "{v}");
        e.wait(v["id"].as_str().unwrap(), "done").await
    };
    let episode = |title: &str, n: u8| json!({"type": "episode", "title": title, "year": 2017, "season": 1, "episode": n});
    let read = |p: &str| std::fs::read_to_string(e.lib(p));
    send(film("Duna"), json!({"tmdb": 438631})).await;
    let note = read("movies/Duna (2026)/movie.nfo").unwrap();
    assert!(note.contains(r#"<movie>"#) && note.contains(r#"<uniqueid type="tmdb" default="true">438631</uniqueid>"#), "{note}");
    send(episode("Dark", 1), json!({"tmdb": 70523, "tvdb": 334824})).await;
    let note = read("series/Dark (2017)/tvshow.nfo").unwrap();
    assert!(note.contains(r#"<tvshow>"#) && note.contains(r#"<uniqueid type="tvdb">334824</uniqueid>"#), "{note}");
    // Outro episódio, mesmo com outro ID, não troca quem a série é.
    send(episode("Dark", 2), json!({"tmdb": 1})).await;
    assert_eq!(read("series/Dark (2017)/tvshow.nfo").unwrap(), note);
    e.stock("series/Velha (2017)/Season 01/Velha S01E01.mkv");
    send(episode("Velha", 2), json!({"tmdb": 2})).await;
    assert!(read("series/Velha (2017)/tvshow.nfo").is_err());
    // A série das cópias recebe o mesmo.
    e.stock("series-720p/Dark (2017)/Season 01/Dark S01E01.mp4");
    e.queue.identify("series-720p/Dark (2017)/Season 01/Dark S01E01.mp4".as_ref(), tmdb::Who::SameAs("series/Dark (2017)/Season 01/Dark S01E01.mkv".into())).await;
    assert_eq!(read("series-720p/Dark (2017)/tvshow.nfo").unwrap(), note);
    send(film("Sem busca"), Value::Null).await;
    assert!(read("movies/Sem busca (2026)/movie.nfo").is_err());
}

/// Como o Jellyfin de verdade: um pedido no meio de uma varredura a cancela e se perde.
#[tokio::test]
async fn a_scan_is_never_asked_during_another() {
    #[derive(Default)]
    struct Fake { until: Option<std::time::Instant>, scans: usize, cancelled: usize }
    let fake = Arc::new(std::sync::Mutex::new(Fake::default()));
    let on = |f: &Fake| f.until.is_some_and(|t| t > std::time::Instant::now());
    let (a, b) = (fake.clone(), fake.clone());
    let base = serve(Router::new()
        .route("/Library/Refresh", post(move || async move {
            let mut f = a.lock().unwrap();
            if on(&f) { f.cancelled += 1; f.until = None; } else { f.scans += 1; f.until = Some(std::time::Instant::now() + Duration::from_millis(300)); }
            StatusCode::NO_CONTENT
        }))
        .route("/ScheduledTasks", get(move || async move { Json(json!([{"Key": "RefreshLibrary", "State": if on(&b.lock().unwrap()) { "Running" } else { "Idle" }}])) }))).await;
    let jellyfin = Jellyfin { http: reqwest::Client::new(), base, key: Some("k".into()), library: "/media".into(), scans: Default::default() };
    for _ in 0..4 { jellyfin.refresh().await.unwrap(); }
    let seen = || { let f = fake.lock().unwrap(); (f.scans, f.cancelled) };
    assert_eq!(seen(), (1, 0), "os outros esperam");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(seen(), (2, 0), "os três que esperavam viram um só");
    tokio::time::sleep(Duration::from_millis(400)).await;
    jellyfin.refresh().await.unwrap();
    assert_eq!(seen(), (3, 0), "sem varredura em andamento, é na hora");
}

#[tokio::test]
async fn anime_seasons_land_on_the_numbers_tmdb_uses() {
    let e = env(true, 0).await;
    let (s, f) = e.ask("titles/series/209867").await;
    assert_eq!((s, &f["anime"], &f["numbering"]), (200, &json!(true), &Value::Null), "{f}");
    // A terceira ainda não estreou, e o especial não é uma temporada.
    assert_eq!(f["parts"], json!([
        {"anilist": 154587, "name": "Frieren", "episodes": 28, "season": 1, "first": 1, "aired": 1, "aired_before": 0},
        {"anilist": 182255, "name": "Sousou no Frieren 2nd Season", "episodes": 10, "season": 1, "first": 29, "aired": 2, "aired_before": 0}]));
    assert!(e.queue.cfg.data.join("anime-list.json").exists());
    assert_eq!(f["specials"][0]["name"], "Opening magic", "sem tradução, em inglês");
    // O especial é achado pela data, e o TMDB diz o nome de cada um.
    assert_eq!((&f["extras"], &f["specials"][1]), (&json!([{"anilist": 170068, "first": 1, "episodes": 1}]), &json!({"number": 2, "name": "Magia de quê?", "date": "2023-10-12"})));

    // A escolha e a correção ficam para a próxima vez, e sobrevivem a um reinício.
    let put = |body: Value| e.http.put(format!("{}/autoflix/titles/series/209867/numbering", e.api)).header("Authorization", "admin").json(&body).send();
    assert_eq!(put(json!({"numbering": "aired"})).await.unwrap().status(), 204);
    assert_eq!(put(json!({"start": {"anilist": 182255, "season": 1, "first": 0}})).await.unwrap().status(), 400);
    assert_eq!(put(json!({"start": {"anilist": 182255, "season": 1, "first": 30}})).await.unwrap().status(), 204);
    let (app, _) = build(e.queue.cfg.clone()).unwrap();
    for api in [e.api.clone(), serve(app).await] {
        let f: Value = e.http.get(format!("{api}/autoflix/titles/series/209867")).header("Authorization", "admin").send().await.unwrap().json().await.unwrap();
        assert_eq!((&f["numbering"], &f["parts"][0]["episodes"], &f["parts"][1]["first"]), (&json!("aired"), &json!(29), &json!(30)));
    }

    // A segunda se encaixa entre a primeira e a terceira; a quarta não cabe em lugar nenhum.
    let (_, j) = e.ask("titles/series/95479").await;
    let starts: Vec<_> = j["parts"].as_array().unwrap().iter().map(|p| (p["aired"].clone(), p["first"].clone(), p["episodes"].clone())).collect();
    assert_eq!(starts, [(1, 1, 24), (2, 25, 23), (3, 48, 12)].map(|(a, f, n)| (json!(a), json!(f), json!(n))));

    // One Piece continua a contagem, e não tem temporadas lançadas em separado.
    let (_, o) = e.ask("titles/series/37854").await;
    assert_eq!(o["seasons"].as_array().unwrap().iter().map(|s| s["first"].clone()).collect::<Vec<_>>(), [1, 62, 78]);
    assert_eq!(o["parts"], json!([]));
    let (_, d) = e.ask("titles/series/70523").await;
    assert_eq!((&d["anime"], &d["parts"], &d["seasons"][1]["first"]), (&json!(false), &json!([]), &json!(1)));
    assert_eq!(d["specials"], json!([]), "o TMDB não respondeu, e o resto vale");
}

#[tokio::test]
async fn japanese_names_are_found_through_anilist() {
    let e = env(true, 0).await;
    let asked = || e.made.lock().unwrap().iter().filter(|m| m["anilist"].is_object()).count();
    e.ask("search?q=Duna").await;
    assert_eq!(asked(), 0, "só quando o TMDB não acha");
    for _ in 0..2 {
        let (s, all) = e.ask("search?q=sousou%20no%20frieren%202nd%20season").await;
        assert_eq!((s, all.as_array().unwrap().len()), (200, 1), "as duas temporadas são a mesma série: {all}");
        assert_eq!((&all[0]["title"], &all[0]["ids"]), (&json!("Frieren"), &json!({"tmdb": 209867, "tvdb": 424536, "anilist": 182255})));
    }
    assert_eq!(asked(), 1);
    let (_, ova) = e.ask("search?q=Sombra%20OVA&language=pt-BR").await;
    assert_eq!(ova[0]["title"], "Frieren", "o AniList de teste responde a tudo");
    assert_eq!(e.ask("search?q=cansado").await, (200, json!([])));
    assert_eq!(e.ask("search?q=outro%20nome").await, (200, json!([])), "respeita a pausa pedida");
    assert_eq!(asked(), 3);
    assert_eq!(e.ask("search?q=Sombra%20OVA").await.1[0]["title"], "Frieren", "já perguntado");
    assert_eq!(e.ask("search?q=Sombra%20Especial").await.1[0]["title"], "Sombra", "sem o AniList, vale a série");
}

/// Um qBittorrent com um só torrent: uma temporada de quatro episódios e um texto.
#[derive(Default)]
struct Pretend { dir: PathBuf, here: bool, running: bool, dead: bool, /** Prioridade e progresso de cada arquivo. */ files: [(u8, f64); 5], added: usize, /** O tamanho que cada vídeo diz ter. */ size: Option<u64>, most_on_disk: usize, asked: Vec<String> }
type Swarm = Arc<std::sync::Mutex<Pretend>>;
const PACK: &str = "08ada5a7a6183aae1e09d831df6748d566095a10";
const EPISODE: usize = 1000;

fn in_pack(i: usize) -> String { if i == 4 { "Dark S01/leia.txt".into() } else { format!("Dark S01/Dark.S01E0{}.mkv", i + 1) } }

fn fake_torrents(swarm: Swarm) -> Router {
    type S = State<Swarm>;
    let form = |b: &str| -> std::collections::HashMap<String, String> { url::form_urlencoded::parse(b.as_bytes()).into_owned().collect() };
    Router::new()
        .route("/api/v2/app/setPreferences", post(|State(s): S, b: String| async move { s.lock().unwrap().asked.push(b); }))
        .route("/api/v2/torrents/add", post(|State(s): S, h: HeaderMap, b: Bytes| async move {
            assert_eq!(h[AUTHORIZATION], "Bearer k");
            let (mut s, b) = (s.lock().unwrap(), String::from_utf8_lossy(&b).into_owned());
            assert!(b.contains("stopped") || b.contains("MetadataReceived"), "nada pode começar sozinho");
            if s.here || b.contains("dlixo") { return StatusCode::CONFLICT.into_response(); }
            (s.here, s.running, s.files, s.added) = (true, false, [(1, 0.0); 5], s.added + 1);
            Json(json!({"added_torrent_ids": [PACK]})).into_response() }))
        .route("/api/v2/torrents/parseMetadata", post(|b: Bytes| async move { Json(if String::from_utf8_lossy(&b).contains("dlixo") { json!([]) } else { json!([{"hash": PACK}]) }) }))
        .route("/api/v2/torrents/info", get(|State(s): S| async move { let s = s.lock().unwrap(); Json(if s.here { json!([
            {"hash": PACK, "name": "Dark S01", "has_metadata": true, "state": if s.running { "downloading" } else { "stoppedDL" }, "dlspeed": 0, "num_seeds": 3, "num_leechs": 1}]) } else { json!([]) }) }))
        .route("/api/v2/torrents/files", get(|State(s): S| async move {
            let mut s = s.lock().unwrap();
            if s.running && !s.dead {
                let dir = s.dir.clone();
                for i in 0..5 { if s.files[i].0 > 0 {
                    s.files[i].1 = (s.files[i].1 + 0.5).min(1.0);
                    std::fs::create_dir_all(dir.join("Dark S01")).unwrap();
                    std::fs::write(dir.join(in_pack(i)), vec![i as u8; EPISODE]).unwrap();
                } }
                s.most_on_disk = s.most_on_disk.max(std::fs::read_dir(dir.join("Dark S01")).map_or(0, |d| d.count()));
            }
            Json((0..5).map(|i| json!({"index": i, "name": in_pack(i), "size": s.size.unwrap_or(EPISODE as u64), "progress": s.files[i].1, "priority": s.files[i].0})).collect::<Vec<_>>()) }))
        .route("/api/v2/torrents/filePrio", post(move |State(s): S, b: String| async move {
            let f = form(&b);
            for i in f["id"].split('|') { s.lock().unwrap().files[i.parse::<usize>().unwrap()].0 = f["priority"].parse().unwrap(); } }))
        .route("/api/v2/torrents/start", post(|State(s): S| async move { let mut s = s.lock().unwrap(); assert!(s.files[4].0 == 0, "só o que foi escolhido"); s.running = true; }))
        .route("/api/v2/torrents/stop", post(|State(s): S| async move { s.lock().unwrap().running = false; }))
        .route("/api/v2/torrents/delete", post(|State(s): S| async move { let mut s = s.lock().unwrap(); (s.here, s.running) = (false, false); let _ = std::fs::remove_dir_all(s.dir.join("Dark S01")); }))
        .route("/api/v2/torrents/export", get(|| async { "dpacote" }))
        .route("/api/v1/indexer", get(|| async { Json(json!([{"id": 1, "name": "Site", "enable": true, "protocol": "torrent"}, {"id": 2, "name": "Quebrado", "enable": true, "protocol": "torrent"},
            {"id": 3, "name": "Desligado", "enable": false, "protocol": "torrent"}, {"id": 4, "name": "Usenet", "enable": true, "protocol": "usenet"}])) }))
        .route("/api/v1/search", get(|State(s): S, h: HeaderMap, Query(q): Query<std::collections::HashMap<String, String>>| async move {
            assert_eq!(h["x-api-key"], "SEGREDO");
            if q["indexerIds"] != "1" { assert_eq!(q["indexerIds"], "2"); return StatusCode::INTERNAL_SERVER_ERROR.into_response(); }
            s.lock().unwrap().asked.push(q["query"].clone());
            let at = format!("http://{}/1/download?apikey=SEGREDO&link=", h["host"].to_str().unwrap());
            Json(json!([
                {"title": "Dark.S01.DUAL.1080p", "size": 9, "indexer": "Site", "protocol": "torrent", "seeders": 5, "leechers": 1, "downloadUrl": format!("{at}arquivo"), "publishDate": "2026-01-01T00:00:00Z"},
                {"title": "Dark S01E01 720p", "size": 3, "indexer": "Site", "protocol": "torrent", "seeders": 90, "downloadUrl": format!("{at}magnet")},
                {"title": "Outra Coisa S01E01", "size": 3, "indexer": "Site", "protocol": "torrent", "seeders": 900, "downloadUrl": format!("{at}arquivo")},
                {"title": "Dark S01 na usenet", "size": 3, "indexer": "Site", "protocol": "usenet", "downloadUrl": format!("{at}arquivo")}])).into_response() }))
        .route("/1/download", get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
            if q["link"] == "magnet" { (StatusCode::MOVED_PERMANENTLY, [("location", format!("magnet:?xt=urn:btih:{PACK}"))]).into_response() } else { "dpacote".into_response() } }))
        .with_state(swarm)
}

#[tokio::test]
async fn a_followed_series_brings_what_is_missing() {
    let (e, swarm) = env_swarm(u64::MAX, false).await;
    swarm.lock().unwrap().size = Some(1_500_000_000);
    let all = json!({"voice": "portuguese", "start": "all"});
    assert_eq!(e.torrent("PUT", "follows/70523", json!({"voice": "portuguese", "start": "all", "quality": 480})).await.0, 400);
    assert_eq!(e.torrent("POST", "follows/70523/search", Value::Null).await.0, 404);
    for item in ["5e", "e2"] { assert_eq!(e.torrent("GET", &format!("library/series?item={item}"), Value::Null).await, (200, json!({"series": 70523}))); }
    for item in ["f1", "..", "99"] { assert_eq!(e.torrent("GET", &format!("library/series?item={item}"), Value::Null).await.0, 404, "{item}"); }
    assert_eq!(e.torrent("PUT", "follows/70523", all.clone()).await.0, 204);
    // A biblioteca tem o 1 e o 2; o 5 ainda não foi ao ar.
    let lib = |n: u16| e.dir.path().join(format!("lib/series/Dark/Season 01/Dark S01E0{n} - Dual áudio.mkv"));
    until("os que faltam chegarem", || lib(3).exists() && lib(4).exists()).await;
    let mut v = Value::Null;
    for _ in 0..100 {
        v = e.torrent("GET", "follows", Value::Null).await.1;
        if v[0]["have"] == 4 { break; }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!((v[0]["have"].as_u64(), v[0]["title"].as_str(), v[0]["quality"].as_u64()), (Some(4), Some("Dark"), Some(1080)), "{v}");
    assert_eq!(v[0]["episodes"], json!([{"season": 1, "episode": 5, "name": "Parte 5", "date": "2999-01-01", "state": "upcoming", "why": null, "job": null, "next": null}]));
    assert!(!lib(1).exists() && !lib(2).exists() && e.queue.list().len() == 2);
    // Apagar da biblioteca não traz de volta.
    std::fs::remove_file(lib(3)).unwrap();
    e.torrent("POST", "follows/70523/search", Value::Null).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(e.queue.list().len(), 2);
    assert_eq!(e.torrent("DELETE", "follows/70523", Value::Null).await.0, 204);
    assert_eq!(e.torrent("GET", "follows", Value::Null).await.1, json!([]));
}

#[tokio::test]
async fn a_download_nobody_has_gives_way_and_a_cancelled_one_stays_away() {
    let (e, swarm) = env_swarm(u64::MAX, true).await;
    swarm.lock().unwrap().size = Some(1_500_000_000);
    e.torrent("PUT", "follows/70523", json!({"voice": "original", "start": "season"})).await;
    let state = async |n: usize| e.torrent("GET", "follows", Value::Null).await.1[0]["episodes"][n].clone();
    until("começar", || e.queue.list().len() == 2).await;
    assert_eq!(state(0).await["state"], "on_the_way");
    let third = e.queue.list().into_iter().find(|j| j.media.label().ends_with("E03")).unwrap();
    assert_eq!(e.call("DELETE", &format!("/{}", third.id), "admin", None).await.0, 204);
    assert_eq!(state(0).await["state"], "skipped");
    // O outro não anda: sai da lista e, sem outra opção, espera.
    until("desistir do parado", || e.queue.list().iter().all(|j| j.id == third.id)).await;
    for _ in 0..100 { if state(1).await["why"] == "unusable" { break; } tokio::time::sleep(Duration::from_millis(20)).await; }
    assert_eq!((&state(0).await["state"], &state(1).await["state"], &state(1).await["why"]), (&json!("skipped"), &json!("searching"), &json!("unusable")));
    // Pedir de novo vale mais que o cancelamento.
    e.torrent("POST", "follows/70523/search", Value::Null).await;
    until("voltar a procurar", || e.queue.list().iter().any(|j| j.id != third.id && j.media.label().ends_with("E03"))).await;
}

#[tokio::test]
async fn following_only_what_comes_next_downloads_nothing_old() {
    let (e, swarm) = env_swarm(u64::MAX, false).await;
    e.torrent("PUT", "follows/70523", json!({"voice": "original", "start": "next"})).await;
    for _ in 0..100 { if e.torrent("GET", "follows", Value::Null).await.1[0]["checked"].is_u64() { break; } tokio::time::sleep(Duration::from_millis(20)).await; }
    let v = e.torrent("GET", "follows", Value::Null).await.1;
    assert_eq!((v[0]["episodes"].as_array().map(Vec::len), &v[0]["episodes"][0]["episode"]), (Some(1), &json!(5)), "{v}");
    assert!(swarm.lock().unwrap().asked.iter().all(|a| !a.starts_with("Dark")));
    // Sem o Jellyfin, tudo pareceria faltar: não pode baixar nada.
    let mut cfg = e.queue.cfg.clone();
    let dir = tempfile::tempdir().unwrap();
    cfg.data = dir.path().into();
    let q = Queue::open(cfg, Jellyfin { base: "http://127.0.0.1:9".into(), ..e.queue.jellyfin.clone() }).unwrap();
    q.follow(70523, serde_json::from_value(json!({"voice": "original", "start": "all"})).unwrap()).await.unwrap_or_else(|e| panic!("{}", e.1));
    tokio::spawn(q.clone().run_follows());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(q.list().is_empty() && swarm.lock().unwrap().asked.iter().all(|a| !a.starts_with("Dark")));
}

async fn env_swarm(max_staging: u64, dead: bool) -> (Env, Swarm) {
    let swarm: Swarm = Arc::new(std::sync::Mutex::new(Pretend { dead, ..Default::default() }));
    let e = env_with_torrents(true, 0, None, Duration::from_secs(60), Duration::from_secs(60), max_staging, Some(swarm.clone())).await;
    (e, swarm)
}

impl Env {
    async fn torrent(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let r = self.http.request(method.parse().unwrap(), format!("{}/autoflix/{path}", self.api)).header("Authorization", "admin").json(&body).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
    async fn pick(&self, file: usize, episode: u16) -> (u16, Value) {
        self.torrent("POST", "imports", json!({"torrent": {"id": PACK, "file": file}, "media": {"type": "episode", "title": "Dark", "year": 2017, "season": 1, "episode": episode}})).await
    }
    fn episode(&self, n: u16) -> PathBuf { self.dir.path().join(format!("lib/series/Dark (2017)/Season 01/Dark S01E0{n}.mkv")) }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..250 { if done() { return; } tokio::time::sleep(Duration::from_millis(20)).await; }
    panic!("nunca aconteceu: {what}");
}

#[tokio::test]
async fn only_the_chosen_videos_of_a_torrent_are_downloaded() {
    let (e, swarm) = env_swarm(u64::MAX, false).await;
    assert_eq!(e.torrent("GET", "torrents", Value::Null).await.1, json!({"enabled": true, "search": true}));
    let (code, v) = e.torrent("POST", "torrents", json!({"url": format!("magnet:?xt=urn:btih:{PACK}")})).await;
    assert_eq!((code, v["id"].as_str()), (200, Some(PACK)));
    // Abrir de novo leva ao mesmo.
    assert_eq!(e.torrent("POST", "torrents", json!({"url": format!("magnet:?xt=urn:btih:{PACK}")})).await.1["id"], PACK);
    let (_, v) = e.torrent("GET", &format!("torrents/{PACK}"), Value::Null).await;
    assert_eq!((v["ready"].as_bool(), v["videos"].as_array().unwrap().len(), v["videos"][1]["file"].as_u64()), (Some(true), 4, Some(1)));
    assert_eq!(e.pick(4, 1).await.0, 400, "o texto não é um vídeo");
    let (code, a) = e.pick(0, 1).await;
    assert_eq!(code, 201, "{a}");
    assert_eq!(e.pick(0, 1).await.0, 409, "já está a caminho");
    let b = e.pick(2, 3).await.1;
    for j in [&a, &b] { e.wait(j["id"].as_str().unwrap(), "done").await; }
    assert_eq!((std::fs::read(e.episode(1)).unwrap(), std::fs::read(e.episode(3)).unwrap()), (vec![0u8; EPISODE], vec![2u8; EPISODE]));
    assert!(!e.episode(2).exists());
    assert_eq!(e.pick(0, 1).await.0, 409, "já está na biblioteca");
    until("o torrent sair do disco", || !swarm.lock().unwrap().here).await;
    until("a cópia do .torrent sair também", || std::fs::read_dir(e.dir.path().join("data/torrents")).unwrap().count() == 0).await;
    assert!(e.episode(1).exists(), "tirar o torrent não pode levar o que foi importado");
    let s = swarm.lock().unwrap();
    assert!(s.most_on_disk <= 2 && s.asked.iter().any(|a| a.contains("max_ratio")));
}

#[tokio::test]
async fn a_season_larger_than_the_disk_comes_in_parts() {
    let (e, swarm) = env_swarm(2 * EPISODE as u64, false).await;
    e.torrent("POST", "torrents", json!({"url": format!("magnet:?xt=urn:btih:{PACK}")})).await;
    let mut ids = vec![];
    for i in 0..4 { ids.push(e.pick(i, i as u16 + 1).await.1["id"].as_str().unwrap().to_string()); }
    for id in &ids { e.wait(id, "done").await; }
    let s = swarm.lock().unwrap();
    assert!(s.most_on_disk <= 2, "{} no disco", s.most_on_disk);
    assert!(s.added >= 2, "o torrent sai e volta para abrir espaço");
}

#[tokio::test]
async fn a_dead_torrent_holds_nobody_back() {
    let (e, swarm) = env_swarm(u64::MAX, true).await;
    e.torrent("POST", "torrents", json!({"url": format!("magnet:?xt=urn:btih:{PACK}")})).await;
    let id = e.pick(0, 1).await.1["id"].as_str().unwrap().to_string();
    let v = e.wait(&id, "downloading").await;
    assert_eq!(v["torrent"]["file"], 0);
    let film = e.import("filme.mkv", "Teste").await;
    e.wait(&film, "done").await;
    assert_eq!(e.torrent("DELETE", &format!("torrents/{PACK}"), Value::Null).await.0, 204);
    assert!(swarm.lock().unwrap().here, "fechar a tela não cancela o que foi pedido");
    until("começar", || swarm.lock().unwrap().running).await;
    assert_eq!(e.call("DELETE", &format!("/{id}"), "admin", None).await.0, 204);
    until("cancelar parar e apagar o torrent", || !swarm.lock().unwrap().here).await;
    assert!(!e.episode(1).exists());
}

#[tokio::test]
async fn a_search_hides_the_key_and_drops_what_was_not_asked() {
    let (e, swarm) = env_swarm(u64::MAX, false).await;
    let (code, v) = e.torrent("POST", "releases", json!({"queries": ["Dark S01E01", "Dark S01", " "], "series": true})).await;
    assert_eq!((&v["silent"], &v["sites"]), (&json!(["Quebrado"]), &json!(2)), "um site fora do ar não esconde os outros");
    let v = v["found"].clone();
    let titles: Vec<&str> = v.as_array().unwrap().iter().map(|r| r["title"].as_str().unwrap()).collect();
    assert_eq!((code, titles), (200, vec!["Dark S01E01 720p", "Dark.S01.DUAL.1080p"]));
    assert!(!v.to_string().contains("SEGREDO") && !v.to_string().contains("http"));
    assert_eq!(swarm.lock().unwrap().asked.iter().filter(|a| a.starts_with("Dark")).count(), 2);
    for r in v.as_array().unwrap() {
        assert_eq!(e.torrent("POST", "torrents", json!({"release": r["id"]})).await, (200, json!({"id": PACK})));
    }
    assert_eq!(e.torrent("POST", "torrents", json!({"release": "velho"})).await.0, 404);
    // Fechar sem importar nada não deixa rastro.
    assert_eq!(e.torrent("DELETE", &format!("torrents/{PACK}"), Value::Null).await.0, 204);
    assert!(!swarm.lock().unwrap().here);
    assert_eq!(e.torrent("GET", &format!("torrents/{PACK}"), Value::Null).await.0, 404);
}

#[tokio::test]
async fn bad_torrents_and_servers_without_them_say_so() {
    let (e, _) = env_swarm(u64::MAX, false).await;
    for url in ["magnet:?xt=nada".to_string(), format!("{}/filme.mkv", e.files)] { assert_eq!(e.torrent("POST", "torrents", json!({"url": url})).await.0, 400, "{url}"); }
    let send = |body: &'static str| e.http.post(format!("{}/autoflix/torrents/file", e.api)).header("Authorization", "admin").body(body).send();
    assert_eq!(send("dlixo").await.unwrap().status(), 400);
    assert_eq!(send("dpacote").await.unwrap().status(), 200);
    assert_eq!(e.torrent("GET", "torrents/..%2F..%2Fx", Value::Null).await.0, 404);
    let off = env(true, 0).await;
    assert_eq!(off.torrent("GET", "torrents", Value::Null).await.1, json!({"enabled": false, "search": false}));
    assert_eq!(off.torrent("POST", "torrents", json!({"url": format!("magnet:?xt=urn:btih:{PACK}")})).await, (400, json!({"error": "torrent está desligado neste servidor"})));
}

#[tokio::test]
async fn a_torrent_without_room_says_it_is_waiting() {
    let swarm = Swarm::default();
    let e = env_with_torrents(true, 0, None, Duration::from_secs(60), Duration::from_secs(60), u64::MAX, Some(swarm.clone())).await;
    let mut full = e.queue.cfg.clone();
    // O disco cabe o filme, mas não com a folga pedida: vale para o que já está livre, não para a capacidade.
    let (free, capacity) = e.queue.space().unwrap();
    full.min_free = free + (capacity - free) / 2;
    let dir = tempfile::tempdir().unwrap();
    full.data = dir.path().into();
    let q = Queue::open(full, e.queue.jellyfin.clone()).unwrap();
    let id = q.open_torrent(torrents::Source::File(b"dpacote".to_vec())).await.unwrap_or_else(|e| panic!("{}", e.1));
    let new = serde_json::from_value(json!({"media": {"type": "movie", "title": "X"}})).unwrap();
    let job = q.add_from_torrent(serde_json::from_value(json!({"id": id, "file": 0})).unwrap(), new).await.unwrap_or_else(|e| panic!("{}", e.1));
    tokio::spawn(q.clone().run_torrents());
    until("esperar espaço", || q.get(&job.id).unwrap().status == jobs::Status::WaitingSpace).await;
    assert!(!swarm.lock().unwrap().running);
}

tokio::task_local! { /** Os sites de legenda do teste em curso. */ static SITES: finder::Access; }

/// O que os sites de legenda têm e o que lhes foi pedido.
#[derive(Default)]
struct Sites { data: Vec<Value>, zip: Vec<u8>, subdl: Vec<Value>, texts: std::collections::HashMap<u64, String>, asked: Vec<String>, quota: usize, expired: bool }
type Shared = Arc<std::sync::Mutex<Sites>>;

async fn subtitle_sites(sites: Shared) -> finder::Access {
    type Q = Query<std::collections::BTreeMap<String, String>>;
    let app = Router::new()
        .route("/os/subtitles", get(|State(s): State<Shared>, h: HeaderMap, req: Request| async move {
            assert_eq!(h["api-key"], "chave-os");
            let mut s = s.lock().unwrap();
            s.asked.push(req.uri().query().unwrap().into());
            Json(json!({"data": s.data.iter().map(|a| json!({"attributes": a})).collect::<Vec<_>>()}))
        }))
        .route("/os/login", post(|State(s): State<Shared>, Json(b): Json<Value>| async move {
            assert_eq!(b, json!({"username": "eu", "password": "senha"}));
            s.lock().unwrap().asked.push("login".into());
            // Um endereço de fora não pode receber o token.
            Json(json!({"token": "t", "base_url": "outro.com"}))
        }))
        .route("/os/download", post(|State(s): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move {
            assert_eq!(h[AUTHORIZATION], "Bearer t");
            let mut s = s.lock().unwrap();
            if std::mem::take(&mut s.expired) { return StatusCode::UNAUTHORIZED.into_response(); }
            if s.quota == 0 { return (StatusCode::NOT_ACCEPTABLE, Json(json!({"remaining": -1}))).into_response(); }
            s.quota -= 1;
            s.asked.push(format!("baixou {}", b["file_id"]));
            Json(json!({"link": format!("http://{}/file/{}", h["host"].to_str().unwrap(), b["file_id"]), "remaining": s.quota})).into_response()
        }))
        .route("/file/{id}", get(|State(s): State<Shared>, Path(id): Path<u64>| async move { s.lock().unwrap().texts[&id].clone() }))
        .route("/subdl/subtitles", get(|State(s): State<Shared>, Query(q): Q| async move {
            assert_eq!((&*q["api_key"], &*q["languages"]), ("chave-subdl", "BR_PT"));
            let mut s = s.lock().unwrap();
            s.asked.push(format!("subdl {:?} {:?}", q.get("tmdb_id").or(q.get("film_name")), q.get("episode_number")));
            Json(json!({"status": true, "subtitles": s.subdl}))
        }))
        .route("/subtitle/{name}", get(|State(s): State<Shared>, Path(name): Path<String>, h: HeaderMap| async move {
            assert_eq!(h["x-api-key"], "chave-subdl");
            assert_ne!(name, "8-8.zip", "o nome já dizia que era de outro episódio");
            // Um zip sem nada dentro.
            if name == "vazio.zip" { [b"PK\x05\x06".to_vec(), vec![0; 18]].concat() } else { s.lock().unwrap().zip.clone() }
        }))
        .with_state(sites);
    let at = serve(app).await;
    finder::Access { opensubtitles: format!("{at}/os"), opensubtitles_key: Some("chave-os".into()), opensubtitles_login: Some(("eu".into(), "senha".into())),
        subdl: format!("{at}/subdl"), subdl_files: at, subdl_key: Some("chave-subdl".into()) }
}

fn offered(id: u64, release: &str, extra: Value) -> Value {
    let mut a = json!({"release": release, "download_count": 10, "files": [{"file_id": id, "file_name": "x"}], "feature_details": {}});
    a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    a
}

impl Env {
    async fn import_known(&self, media: Value, tmdb: u32) -> String {
        let (s, v) = self.call("POST", "", "admin", Some(json!({"url": format!("{}/filme.mkv", self.files), "media": media, "ids": {"tmdb": tmdb}}))).await;
        assert_eq!(s, 201, "{v}");
        v["id"].as_str().unwrap().into()
    }
    async fn wait_lookup(&self, id: &str) -> Value {
        for _ in 0..250 {
            let (_, v) = self.call("GET", &format!("/{id}"), "admin", None).await;
            if v["status"] == "done" && v["lookup"] != "waiting" { return v["lookup"].clone(); }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("a busca não terminou");
    }
}

/// Oito segundos de vídeo, como o conversor simulado mede.
fn line(ends: &str) -> String { format!("1\n00:00:01,000 --> 00:00:0{ends},000\nOlá\n") }

#[tokio::test]
async fn an_import_without_portuguese_finds_its_subtitle() {
    let sites = Shared::default();
    let access = subtitle_sites(sites.clone()).await;
    let (url, _) = fake_converter("ok").await;
    let e = SITES.scope(access, env_with(true, 0, Some(url))).await;
    {
        let mut s = sites.lock().unwrap();
        s.quota = 9;
        s.expired = true;
        s.data = vec![offered(1, "Por IA", json!({"ai_translated": true, "moviehash_match": true})), offered(2, "Outro", json!({"download_count": 999})),
            offered(3, "Certa", json!({"moviehash_match": true})), offered(4, "Trechos", json!({"foreign_parts_only": true}))];
        s.texts = [(2, line("7")), (3, line("6"))].into();
    }
    let id = e.import_known(film("A"), 42).await;
    assert_eq!(e.wait_lookup(&id).await, "added");
    assert_eq!(std::fs::read_to_string(e.lib("movies/A (2026)/A (2026).pt-BR.srt")).unwrap(), line("6"), "a do arquivo exato vem antes da mais baixada");
    let asked = std::mem::take(&mut sites.lock().unwrap().asked);
    let keys: Vec<_> = asked[0].split('&').map(|p| p.split('=').next().unwrap()).collect();
    assert!(keys.is_sorted() && keys.contains(&"moviehash") && asked[0].contains("tmdb_id=42") && !keys.contains(&"query"), "{asked:?}");
    assert_eq!(asked[1..], ["login", "login", "baixou 3"], "a sessão vencida entra de novo");

    // Dublado não precisa; o que já veio com legenda também não.
    let id = e.import_known(json!({"type": "movie", "title": "B", "year": 2026, "audio": "dubbed"}), 43).await;
    assert_eq!(e.wait_lookup(&id).await, Value::Null);
    assert!(sites.lock().unwrap().asked.is_empty());
}

#[tokio::test]
async fn when_one_site_runs_out_the_other_helps() {
    let sites = Shared::default();
    let access = subtitle_sites(sites.clone()).await;
    let e = SITES.scope(access, env(true, 0)).await;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
    zip.start_file("Dark.S01E02.srt", zip::write::SimpleFileOptions::default()).unwrap();
    std::io::Write::write_all(&mut zip, SRT.as_bytes()).unwrap();
    {
        let mut s = sites.lock().unwrap();
        s.zip = zip.finish().unwrap().into_inner();
        s.data = vec![offered(1, "Dark", json!({"feature_details": {"season_number": 1, "episode_number": 2}}))];
        s.subdl = vec![json!({"url": "/subtitle/9-9.zip", "release_name": "Outro episódio", "season": 1, "episode": 7}),
            json!({"url": "/subtitle/8-8.zip", "release_name": "Dark S01", "name": "Dark S01E06.zip", "season": 1, "full_season": true}), json!({"url": "/subtitle/vazio.zip", "release_name": "Dark S01", "season": 1, "full_season": true}), json!({"url": "/subtitle/1-2.zip", "release_name": "Dark S01", "season": 1, "episode": 0})];
    }
    let episode = |n: u16| json!({"type": "episode", "title": "Dark", "year": 2017, "season": 1, "episode": n});
    let id = e.import_known(episode(2), 70523).await;
    assert_eq!(e.wait_lookup(&id).await, "added");
    let video = e.lib(e.queue.get(&id).unwrap().path.unwrap().to_str().unwrap());
    assert_eq!(std::fs::read_to_string(video.with_extension("pt-BR.srt")).unwrap(), SRT);
    assert!(sites.lock().unwrap().asked.iter().any(|a| a.contains("parent_tmdb_id=70523") && a.contains("episode_number=2")));

    // O pacote não tem o episódio 3, e o limite continua valendo: fica para depois.
    sites.lock().unwrap().subdl.clear();
    sites.lock().unwrap().data = vec![offered(1, "Dark", json!({}))];
    let id = e.import_known(episode(3), 70523).await;
    assert_eq!(e.wait_lookup(&id).await, "limited");
}

#[tokio::test]
async fn a_title_nobody_identified_only_takes_an_exact_match() {
    let sites = Shared::default();
    let access = subtitle_sites(sites.clone()).await;
    let e = SITES.scope(access, env(true, 0)).await;
    {
        let mut s = sites.lock().unwrap();
        s.quota = 9;
        s.data = vec![offered(2, "Homônimo", json!({}))];
    }
    let (_, v) = e.call("POST", "", "admin", Some(json!({"url": format!("{}/filme.mkv", e.files), "media": film("C")}))).await;
    assert_eq!(e.wait_lookup(v["id"].as_str().unwrap()).await, "missing");
    assert!(!e.lib("movies/C (2026)/C (2026).pt-BR.srt").exists());
    assert!(sites.lock().unwrap().asked.iter().all(|a| !a.starts_with("baixou")));
}

#[tokio::test]
async fn another_subtitle_can_be_chosen_by_hand() {
    let sites = Shared::default();
    let access = subtitle_sites(sites.clone()).await;
    let e = SITES.scope(access, env(true, 0)).await;
    let file = "movies/Velho (1999)/Velho (1999).mkv";
    for f in [file, "movies/Velho (1999)/Velho (1999) - 720p.mp4", "series/Dark/S01E01.mkv", "series/Dark/S01E02.mkv"] { e.stock(f); }
    {
        let mut s = sites.lock().unwrap();
        s.quota = 1;
        s.data = vec![offered(5, "Velho.BluRay", json!({"hearing_impaired": true}))];
        s.subdl = vec![json!({"url": "/subtitle/1-2.zip?api_key=chave-subdl", "release_name": "Velho WEB"}), json!({"url": "https://outro.com/x.zip", "release_name": "Estranha"})];
        s.texts = [(5, SRT.into())].into();
    }
    let at = [("item", "f1"), ("file", file)];
    let (code, list) = e.subtitle("GET", "library/subtitles/found", &at, "").await;
    assert_eq!(code, 200, "{list}");
    assert_eq!(list, json!([{"id": "subdl:/subtitle/1-2.zip", "source": "SubDL", "release": "Velho WEB", "downloads": null, "exact": false, "sdh": false},
        {"id": "os:5", "source": "OpenSubtitles", "release": "Velho.BluRay", "downloads": 10, "exact": false, "sdh": true}]));
    assert!(sites.lock().unwrap().asked.iter().any(|a| a.contains("tmdb_id=77")));
    let take = |id: &'static str| { let r = e.http.post(format!("{}/autoflix/library/subtitles/found", e.api)).query(&at).header("Authorization", "admin").json(&json!({"id": id})); async move { let r = r.send().await.unwrap(); (r.status().as_u16(), r.json::<Value>().await.unwrap_or(Value::Null)) } };
    assert_eq!(take("os:5").await.0, 204);
    for v in ["", " - 720p"] { assert_eq!(std::fs::read_to_string(e.lib(&format!("movies/Velho (1999)/Velho (1999){v}.pt-BR.srt"))).unwrap(), SRT); }
    let (code, why) = take("os:5").await;
    assert!(code == 429 && why["error"].as_str().unwrap().contains("limite diário"), "{why}");
    assert_eq!(take("subdl://outro.com/x").await.0, 502);

    // Num episódio vale o número da série.
    e.subtitle("GET", "library/subtitles/found", &[("item", "5e"), ("file", "series/Dark/S01E02.mkv")], "").await;
    assert!(sites.lock().unwrap().asked.iter().any(|a| a.contains("parent_tmdb_id=70523") && a.contains("episode_number=2")));
    assert_eq!(e.subtitle("GET", "library/subtitles/found", &[("item", "f1"), ("file", "../data/jobs.json")], "").await.0, 404);
}

#[tokio::test]
async fn without_keys_nothing_is_looked_for() {
    let e = env(true, 0).await;
    let id = e.import("filme.mkv", "Teste").await;
    assert_eq!(e.wait(&id, "done").await["lookup"], Value::Null);
    e.stock("movies/Velho (1999)/Velho (1999).mkv");
    assert_eq!(e.subtitle("GET", "library/subtitles/found", &[("item", "f1"), ("file", "movies/Velho (1999)/Velho (1999).mkv")], "").await.0, 503);
}
