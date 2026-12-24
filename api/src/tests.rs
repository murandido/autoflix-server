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
    let made = Made::default();
    let refreshed = Arc::new(AtomicUsize::new(0));
    let r = refreshed.clone();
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
        .route("/filme.mkv", get(|| async { vec![7u8; 300_000] }))
        .route("/pagina.mkv", get(|| async { axum::response::Html("oi") }))
        .route("/lento.mkv", get(|| async {
            let s = futures_util::stream::unfold(0, |n| async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Some((Ok::<_, std::io::Error>(vec![0u8; 1000]), n + 1))
            });
            Body::from_stream(s)
        })).with_state(made.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        jellyfin: files.clone(), jellyfin_key: Some("k".into()), library: dir.path().join("lib"),
        data: dir.path().join("data"), min_free, allow_private,
        converter, retry: Duration::from_millis(50), jellyfin_library: "/media".into(),
    };
    let (app, queue) = build(cfg).unwrap();
    tokio::spawn(queue.clone().run_conversions());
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
    let cfg = Config { jellyfin: "http://x".into(), jellyfin_key: None, library: dir.path().join("lib"), data: dir.path().into(), min_free: 0, allow_private: true, converter: None, retry: Duration::ZERO, jellyfin_library: "/media".into() };
    let c = Jellyfin { http: reqwest::Client::new(), base: "http://x".into(), key: None, library: "/media".into() };
    let q = Queue::open(cfg.clone(), c.clone()).unwrap();
    let job = q.add(Url::parse("http://x/a.mkv").unwrap(), Media::Movie { title: "A".into(), year: None }, &[]).unwrap();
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
        .route("/probe", post(|State(f): State<Fake>| async move {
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
    assert_eq!(v, json!({"available": true, "original": 300_000, "versions": [{"kind": "720p", "size": 3_160_000}, {"kind": "1080p", "skipped": "o original já é leve"}]}));
    assert_eq!(e.partials(), 0);
    assert_eq!(ask(&e, "comum").await.unwrap().status(), 403);

    let e = env(true, 0).await;
    let v: Value = ask(&e, "admin").await.unwrap().json().await.unwrap();
    assert_eq!(v, json!({"available": false, "original": null, "versions": []}));
    let (s, _) = e.call("POST", "", "admin", Some(json!({"url": "http://x/a.mkv", "media": film("A"), "versions": ["720p"]}))).await;
    assert_eq!(s, 400, "sem conversor, recusa em vez de prometer");
}

#[tokio::test]
async fn live_conversion_is_taken_from_everyone_who_has_it() {
    let e = env(true, 0).await;
    assert_eq!(e.queue.jellyfin.forbid_live_conversion().await.unwrap(), 1);
    assert_eq!(*e.made.lock().unwrap(), [json!({"user": "a", "policy": {"EnableVideoPlaybackTranscoding": false, "Outra": 7}})]);
}
