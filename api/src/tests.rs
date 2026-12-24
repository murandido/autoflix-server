use super::*;
use axum::{body::Body, http::HeaderMap, routing::post};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Env { api: String, files: String, dir: tempfile::TempDir, refreshed: Arc<AtomicUsize>, http: reqwest::Client }

async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

async fn env(allow_private: bool, min_free: u64) -> Env {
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
        .route("/filme.mkv", get(|| async { vec![7u8; 300_000] }))
        .route("/pagina.mkv", get(|| async { axum::response::Html("oi") }))
        .route("/lento.mkv", get(|| async {
            let s = futures_util::stream::unfold(0, |n| async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Some((Ok::<_, std::io::Error>(vec![0u8; 1000]), n + 1))
            });
            Body::from_stream(s)
        }))).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        jellyfin: files.clone(), jellyfin_key: Some("k".into()), library: dir.path().join("lib"),
        data: dir.path().join("data"), min_free, allow_private,
    };
    let (app, queue) = build(cfg).unwrap();
    tokio::spawn(queue.run());
    Env { api: serve(app).await, files, dir, refreshed, http: reqwest::Client::new() }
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
    let cfg = Config { jellyfin: "http://x".into(), jellyfin_key: None, library: dir.path().join("lib"), data: dir.path().into(), min_free: 0, allow_private: true };
    let c = reqwest::Client::new();
    let q = Queue::open(cfg.clone(), c.clone()).unwrap();
    let job = q.add(Url::parse("http://x/a.mkv").unwrap(), Media::Movie { title: "A".into(), year: None }).unwrap();
    std::fs::write(dir.path().join("staging/velho.part"), "x").unwrap();
    drop(q);
    let q = Queue::open(cfg, c).unwrap();
    assert_eq!(q.get(&job.id).unwrap().status, jobs::Status::Queued);
    assert!(!dir.path().join("staging/velho.part").exists());
}
