//! Torrents pelo qBittorrent, que só sai para a internet pela VPN. Abrir um torrent apenas mostra os
//! vídeos dele; cada vídeo escolhido vira uma importação, com os mesmos limites das outras.
use crate::{ApiError, jobs::{Entry, Job, Queue, Status}, media};
use anyhow::{Context, Result, bail};
use axum::http::StatusCode;
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::{HashMap, HashSet}, path::{Component, Path, PathBuf}, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant}};
use tokio::sync::Notify;
use url::Url;

/// O que é nosso no qBittorrent; no resto ninguém mexe.
const CATEGORY: &str = "autoflix";
/// Quantos baixam de verdade ao mesmo tempo. Os que não acham ninguém não ocupam lugar.
const AT_ONCE: usize = 3;
/// Em voltas do vigia: quanto um recém-começado tem para achar alguém, quanto um torrent terminado
/// espera por outro vídeo dele e quanto dura um que foi aberto e esquecido.
const WARM_UP: u32 = 60;
const LINGER: u32 = 30;
const FORGOTTEN: u32 = 900;
pub const MAX_FILE: usize = 10 << 20;

/// O vídeo de um torrent que uma importação espera.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Torrent {
    pub id: String,
    pub file: usize,
    /// O caminho dele dentro do torrent.
    pub name: String,
    /// O vídeo já foi importado, mas o torrent ainda o guarda no disco.
    #[serde(default)]
    pub held: bool,
    #[serde(default)]
    pub seeds: u32,
    #[serde(default)]
    pub speed: u64,
}

#[derive(Deserialize)]
pub struct Pick { pub id: String, pub file: usize }

#[derive(Clone, Debug, Deserialize)]
struct Info {
    hash: String, name: String, state: String, has_metadata: bool,
    #[serde(default)] dlspeed: u64,
    #[serde(default)] num_seeds: u32,
    #[serde(default)] num_leechs: u32,
}
impl Info { fn stopped(&self) -> bool { self.state.starts_with("stopped") } }

#[derive(Clone, Debug, Deserialize)]
struct File { index: usize, name: String, size: u64, progress: f64, priority: u8 }

#[derive(Serialize)]
pub struct Opened { name: String, /** Já se sabe o que tem dentro. */ pub ready: bool, /** Quem está ligado a nós agora. */ peers: u32, pub videos: Vec<Video> }
#[derive(Serialize)]
pub struct Video { pub file: usize, pub name: String, pub size: u64 }

pub enum Source { Magnet(String), File(Vec<u8>) }

pub struct Torrents {
    http: reqwest::Client, base: String, key: String,
    /// Onde os arquivos aparecem deste lado.
    dir: PathBuf,
    /// Os `.torrent`, para recomeçar um que precisou sair do disco.
    saved: PathBuf,
    poll: Duration,
    /// A última vez que alguém olhou para cada um.
    touched: Mutex<HashMap<String, Instant>>,
    started: Mutex<HashMap<String, Instant>>,
    ready: AtomicBool,
    pub wake: Notify,
}

fn refuse(code: StatusCode, why: &str) -> ApiError { ApiError(code, why.into()) }
fn off() -> ApiError { refuse(StatusCode::BAD_REQUEST, "torrent está desligado neste servidor") }
fn down(e: anyhow::Error) -> ApiError {
    tracing::warn!("o qBittorrent falhou: {e:#}");
    refuse(StatusCode::BAD_GATEWAY, "o qBittorrent não respondeu; confira a VPN do servidor")
}

/// Vira parte de um caminho e de um endereço, então só pode ser um código.
fn is_id(id: &str) -> bool { id.len() == 40 && id.chars().all(|c| c.is_ascii_hexdigit()) }

/// O código que um magnet traz, em hexadecimal ou em base32.
fn id_of(magnet: &str) -> Option<String> {
    let url = Url::parse(magnet).ok()?;
    let hash = url.query_pairs().find_map(|(k, v)| (k == "xt").then(|| v.strip_prefix("urn:btih:").map(str::to_string)).flatten())?;
    if is_id(&hash) { return Some(hash.to_lowercase()); }
    if hash.len() != 32 { return None; }
    let (mut out, mut bits, mut n) = (String::new(), 0u32, 0);
    for c in hash.to_ascii_lowercase().bytes() {
        let v = match c { b'a'..=b'z' => c - b'a', b'2'..=b'7' => c - b'2' + 26, _ => return None };
        (bits, n) = (bits << 5 | u32::from(v), n + 5);
        while n >= 4 { n -= 4; out.push(char::from_digit(bits >> n & 15, 16)?); }
    }
    Some(out)
}

impl Torrents {
    pub fn new(url: String, key: String, data: &Path, poll: Duration) -> Result<Self> {
        let (dir, saved) = (data.join("staging/torrents"), data.join("torrents"));
        std::fs::create_dir_all(&dir)?;
        std::fs::create_dir_all(&saved)?;
        let http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(15)).build()?;
        Ok(Self { http, base: url, key, dir, saved, poll, touched: Default::default(), started: Default::default(), ready: AtomicBool::new(false), wake: Notify::new() })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http.request(method, format!("{}/api/v2/{path}", self.base)).bearer_auth(&self.key)
    }
    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        Ok(self.request(reqwest::Method::GET, path).query(query).send().await?.error_for_status()?.json().await?)
    }
    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Result<()> {
        self.request(reqwest::Method::POST, path).form(form).send().await?.error_for_status()?;
        Ok(())
    }

    async fn all(&self) -> Result<HashMap<String, Info>> {
        let all: Vec<Info> = self.get("torrents/info", &[("category", CATEGORY)]).await?;
        Ok(all.into_iter().map(|t| (t.hash.clone(), t)).collect())
    }
    async fn info(&self, id: &str) -> Result<Option<Info>> { Ok(self.all().await?.remove(id)) }
    async fn files(&self, id: &str) -> Result<Vec<File>> { self.get("torrents/files", &[("hash", id)]).await }

    /// Sem repartir depois de pronto, e sem as filas do qBittorrent: quem escolhe a vez é este serviço.
    async fn prepare(&self) -> Result<()> {
        if self.ready.load(Ordering::Relaxed) { return Ok(()); }
        let wanted = serde_json::json!({
            "max_ratio_enabled": true, "max_ratio": 0, "max_ratio_act": 0, "max_seeding_time_enabled": true, "max_seeding_time": 0,
            "queueing_enabled": false, "upnp": false, "temp_path_enabled": false, "incomplete_files_ext": false, "preallocate_all": false,
        });
        self.post("app/setPreferences", &[("json", &wanted.to_string())]).await?;
        self.ready.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Põe o torrent no qBittorrent sem baixar nada dele. `None` se não for um torrent válido.
    async fn add(&self, source: Source) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Added { added_torrent_ids: Vec<String> }
        self.prepare().await?;
        let form = || Form::new().text("category", CATEGORY).text("ratioLimit", "0").text("seedingTimeLimit", "0").text("shareLimitAction", "Stop");
        let attach = |form: Form, bytes: &[u8]| form.part("torrents", Part::bytes(bytes.to_vec()).file_name("a.torrent"));
        let body = match &source {
            // Um magnet parado nunca descobriria os próprios arquivos.
            Source::Magnet(m) => form().text("stopCondition", "MetadataReceived").text("urls", m.clone()),
            Source::File(b) => attach(form().text("stopped", "true"), b),
        };
        let res = self.request(reqwest::Method::POST, "torrents/add").multipart(body).send().await?;
        if res.status().is_success() {
            return Ok(res.json::<Added>().await?.added_torrent_ids.into_iter().find(|id| is_id(id)));
        }
        if !matches!(res.status(), StatusCode::CONFLICT | StatusCode::UNSUPPORTED_MEDIA_TYPE | StatusCode::BAD_REQUEST) { res.error_for_status()?; }
        // Recusado: ou não presta, ou já está lá.
        let id = match &source {
            Source::Magnet(m) => id_of(m),
            Source::File(b) => {
                let res = self.request(reqwest::Method::POST, "torrents/parseMetadata").multipart(attach(Form::new(), b)).send().await?;
                let read: serde_json::Value = if res.status().is_success() { res.json().await? } else { Default::default() };
                read[0]["hash"].as_str().filter(|h| is_id(h)).map(Into::into)
            }
        };
        let Some(id) = id else { return Ok(None) };
        Ok(self.info(&id).await?.map(|t| t.hash))
    }

    async fn delete(&self, id: &str) -> Result<()> { self.post("torrents/delete", &[("hashes", id), ("deleteFiles", "true")]).await }

    fn saved_as(&self, id: &str) -> PathBuf { self.saved.join(format!("{id}.torrent")) }

    async fn keep(&self, id: &str) -> Result<()> {
        if self.saved_as(id).exists() { return Ok(()); }
        let bytes = self.request(reqwest::Method::GET, "torrents/export").query(&[("hash", id)]).send().await?.error_for_status()?.bytes().await?;
        let tmp = self.saved.join(format!("{id}.tmp"));
        tokio::fs::write(&tmp, &bytes).await?;
        Ok(tokio::fs::rename(tmp, self.saved_as(id)).await?)
    }

    /// Volta com um torrent que saiu do qBittorrent. Falso se não há de onde.
    async fn restore(&self, id: &str) -> Result<bool> {
        let Ok(bytes) = tokio::fs::read(self.saved_as(id)).await else { return Ok(false) };
        Ok(self.add(Source::File(bytes)).await?.is_some())
    }

    fn touch(&self, id: &str) { self.touched.lock().unwrap().insert(id.into(), Instant::now()); }

    /// O arquivo pronto no disco. O nome veio de um desconhecido: não pode apontar para fora.
    fn on_disk(&self, name: &str) -> Option<PathBuf> {
        let name = Path::new(name);
        if !name.components().all(|c| matches!(c, Component::Normal(_))) { return None; }
        let root = self.dir.canonicalize().ok()?;
        let file = self.dir.join(name);
        let real = file.canonicalize().ok()?;
        (std::fs::symlink_metadata(&file).ok()?.is_file() && real.starts_with(root)).then_some(real)
    }
}

impl Queue {
    fn torrents(&self) -> Result<&Torrents, ApiError> { self.torrents.as_ref().ok_or_else(off) }

    pub async fn open_torrent(&self, source: Source) -> Result<String, ApiError> {
        let t = self.torrents()?;
        let bad = || refuse(StatusCode::BAD_REQUEST, "este link ou arquivo não é válido");
        if let Source::Magnet(m) = &source && id_of(m).is_none() { return Err(bad()); }
        let id = t.add(source).await.map_err(down)?.ok_or_else(bad)?;
        t.touch(&id);
        t.wake.notify_one();
        Ok(id)
    }

    /// Pega um `.torrent` ou segue até o magnet, por um endereço que alguém colou.
    pub async fn fetch_torrent(&self, url: Url) -> Result<Source, ApiError> {
        self.torrents()?;
        let failed = |e: reqwest::Error| refuse(StatusCode::BAD_REQUEST, &crate::jobs::describe(&e.without_url()));
        let res = self.http.get(url).send().await.and_then(|r| r.error_for_status()).map_err(failed)?;
        read_torrent(res).await
    }

    pub async fn opened(&self, id: &str) -> Result<Opened, ApiError> {
        let t = self.torrents()?;
        let gone = || refuse(StatusCode::NOT_FOUND, "este download não está mais aberto; abra de novo");
        let info = if is_id(id) { t.info(id).await.map_err(down)? } else { None }.ok_or_else(gone)?;
        t.touch(id);
        let files = if info.has_metadata { t.files(id).await.map_err(down)? } else { vec![] };
        let mut videos: Vec<Video> = files.into_iter().filter(|f| media::video_extension(&f.name).is_some()).map(|f| Video { file: f.index, name: f.name, size: f.size }).collect();
        videos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Opened { name: info.name, ready: info.has_metadata, peers: info.num_seeds + info.num_leechs, videos })
    }

    /// Desiste de um torrent aberto. O que já está sendo importado dele continua.
    pub async fn close_torrent(&self, id: &str) -> Result<(), ApiError> {
        let t = self.torrents()?;
        let used = self.jobs.lock().unwrap().values().any(|e| e.job.torrent.as_ref().is_some_and(|t| t.id == id) && !e.job.status.finished());
        if used || !is_id(id) || t.info(id).await.map_err(down)?.is_none() { return Ok(()); }
        self.let_go(t, id).await.map_err(down)
    }

    pub async fn add_from_torrent(&self, pick: Pick, new: crate::NewImport) -> Result<Job, ApiError> {
        let t = self.torrents()?;
        let wrong = || refuse(StatusCode::BAD_REQUEST, "este vídeo não está neste download; abra de novo");
        if !is_id(&pick.id) || t.info(&pick.id).await.map_err(down)?.is_none() { return Err(wrong()); }
        let file = t.files(&pick.id).await.map_err(down)?.into_iter().find(|f| f.index == pick.file).ok_or_else(wrong)?;
        let ext = media::video_extension(&file.name).ok_or_else(wrong)?;
        if self.room(file.size) > self.space()?.1 { return Err(refuse(StatusCode::BAD_REQUEST, "o arquivo não cabe no disco do servidor")); }
        let dest = new.media.library_path(&ext);
        if self.library_ready() && self.cfg.library.join(&dest).exists() {
            return Err(refuse(StatusCode::CONFLICT, &format!("já existe na biblioteca: {}", dest.display())));
        }
        t.keep(&pick.id).await.map_err(down)?;
        t.touch(&pick.id);
        let mut job = Job::new(new.media, &new.versions, new.prefer_pc)?;
        (job.ids, job.voice, job.total) = (new.ids, new.voice, Some(file.size));
        job.torrent = Some(Torrent { id: pick.id, file: file.index, name: file.name, held: false, seeds: 0, speed: 0 });
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.values().any(|e| !e.job.status.finished() && e.job.media.library_path("") == job.media.library_path("")) {
            return Err(refuse(StatusCode::CONFLICT, "este título já está a caminho"));
        }
        self.insert(&mut jobs, vec![job.clone()])?;
        t.wake.notify_one();
        Ok(job)
    }

    pub async fn run_torrents(self: Arc<Self>) {
        let Some(t) = &self.torrents else { return };
        let mut quiet = false;
        loop {
            match self.look_after(t).await {
                Ok(()) => quiet = false,
                Err(e) => {
                    t.ready.store(false, Ordering::Relaxed);
                    if !std::mem::replace(&mut quiet, true) { tracing::warn!("o qBittorrent falhou: {e:#}"); }
                    for job in self.from_torrents() { self.note(&job, Some("o qBittorrent não responde; confira a VPN do servidor")); }
                }
            }
            // Sem nada a caminho, basta lembrar de vez em quando dos torrents esquecidos.
            let wait = if self.from_torrents().is_empty() { t.poll * 15 } else { t.poll };
            tokio::select! { _ = t.wake.notified() => {}, _ = tokio::time::sleep(wait) => {} }
        }
    }

    /// As importações que ainda esperam por um torrent, na ordem em que foram pedidas.
    fn from_torrents(&self) -> Vec<Job> {
        let mut all: Vec<Job> = self.jobs.lock().unwrap().values().map(|e| &e.job).filter(|j| j.torrent.is_some() && !j.status.finished()).cloned().collect();
        all.sort_by_key(|j| j.created_at);
        all
    }

    fn note(&self, job: &Job, why: Option<&str>) {
        if job.status != Status::Processing && job.error.as_deref() != why { self.update(&job.id, false, |j| j.error = why.map(Into::into)); }
    }

    fn fail(&self, id: &str, why: &str) {
        tracing::warn!(id, "importação de torrent falhou: {why}");
        self.update(id, true, |j| { j.status = Status::Failed; j.error = Some(why.into()); });
        self.drop_staged_subtitles(id);
        self.follows.wake.notify_one();
    }

    /// Uma volta: vê o que chegou, chama os próximos e deixa o qBittorrent baixando só o que falta.
    async fn look_after(self: &Arc<Self>, t: &Torrents) -> Result<()> {
        t.prepare().await?;
        let mut all = t.all().await?;
        let mut files: HashMap<String, Vec<File>> = HashMap::new();
        for job in self.from_torrents() {
            self.note(&job, None);
            let from = job.torrent.as_ref().context("sem torrent")?;
            if files.contains_key(&from.id) { continue; }
            if !all.contains_key(&from.id) {
                if !t.restore(&from.id).await? { self.fail(&job.id, "o download sumiu do servidor; importe de novo"); continue; }
                all = t.all().await?;
            }
            files.insert(from.id.clone(), t.files(&from.id).await?);
        }

        for job in self.from_torrents().into_iter().filter(|j| j.status == Status::Downloading) {
            let Some(from) = &job.torrent else { continue };
            let (Some(info), Some(file)) = (all.get(&from.id), files.get(&from.id).and_then(|f| f.iter().find(|f| f.index == from.file))) else { continue };
            if matches!(info.state.as_str(), "error" | "missingFiles") { self.fail(&job.id, "o qBittorrent parou com um erro neste download"); continue; }
            // Vizinhos de um arquivo pedido também chegam a 100%, sem existir no disco.
            if file.priority > 0 && file.progress >= 1.0 {
                let went = self.update(&job.id, true, |j| {
                    (j.status, j.downloaded, j.error) = (Status::Processing, file.size, None);
                    if let Some(t) = &mut j.torrent { t.held = true; }
                });
                if went { let (queue, job) = (self.clone(), job.clone()); tokio::spawn(async move { queue.take_from_torrent(job).await }); }
                continue;
            }
            self.update(&job.id, false, |j| {
                (j.downloaded, j.error) = ((file.size as f64 * file.progress) as u64, None);
                if let Some(t) = &mut j.torrent { (t.seeds, t.speed) = (info.num_seeds, info.dlspeed); }
            });
        }

        let gone = self.call_the_next(t, &all).await?;

        // Só agora o qBittorrent fica sabendo: baixa os escolhidos, e nada além deles.
        let coming = self.from_torrents();
        for (id, files) in &files {
            let Some(info) = all.get(id).filter(|_| gone.as_ref() != Some(id)) else { continue };
            let wanted: HashSet<usize> = coming.iter().filter(|j| j.status == Status::Downloading).filter_map(|j| j.torrent.as_ref()).filter(|t| t.id == *id).map(|t| t.file).collect();
            for (priority, change) in [("0", files.iter().filter(|f| f.priority > 0 && !wanted.contains(&f.index)).collect::<Vec<_>>()), ("1", files.iter().filter(|f| f.priority == 0 && wanted.contains(&f.index)).collect())] {
                let list = change.iter().map(|f| f.index.to_string()).collect::<Vec<_>>().join("|");
                if !list.is_empty() { t.post("torrents/filePrio", &[("hash", id), ("id", &list), ("priority", priority)]).await?; }
            }
            if wanted.is_empty() != info.stopped() {
                t.post(if wanted.is_empty() { "torrents/stop" } else { "torrents/start" }, &[("hashes", id)]).await?;
            }
        }
        self.drop_finished(t, &all).await
    }

    /// Devolve o torrent que precisou sair do disco, se algum precisou.
    async fn call_the_next(&self, t: &Torrents, all: &HashMap<String, Info>) -> Result<Option<String>> {
        let coming = self.from_torrents();
        let low = self.space()?.0 < self.cfg.min_free;
        if low {
            for job in coming.iter().filter(|j| matches!(j.status, Status::Queued | Status::Downloading)) { self.update(&job.id, true, |j| j.status = Status::WaitingSpace); }
            return Ok(None);
        }
        let mut running = {
            let started = t.started.lock().unwrap();
            let moving = |j: &&Job| j.torrent.as_ref().and_then(|t| all.get(&t.id)).is_some_and(|i| i.dlspeed > 0) || started.get(&j.id).is_some_and(|s| s.elapsed() < t.poll * WARM_UP);
            coming.iter().filter(|j| j.status == Status::Downloading).filter(moving).count()
        };
        for job in coming.iter().filter(|j| matches!(j.status, Status::Queued | Status::WaitingSpace)) {
            let Some(from) = &job.torrent else { continue };
            if running >= AT_ONCE { break; }
            let size = job.total.unwrap_or(0);
            let free = self.space()?.0;
            let fits = {
                let jobs = self.jobs.lock().unwrap();
                let to_come: u64 = jobs.values().filter(|e| e.job.status == Status::Downloading).map(|e| e.job.total.unwrap_or(0).saturating_sub(e.job.downloaded)).sum();
                self.room(size).saturating_add(to_come) <= free && self.fits(self.reserved(&jobs, &job.id), size)
            };
            if fits {
                t.started.lock().unwrap().insert(job.id.clone(), Instant::now());
                self.update(&job.id, true, |j| (j.status, j.error) = (Status::Downloading, None));
                running += 1;
                continue;
            }
            if job.status != Status::WaitingSpace { self.update(&job.id, true, |j| j.status = Status::WaitingSpace); }
            // O que segura o disco pode ser o próprio torrent, com vídeos que já foram importados. Ele
            // sai e volta só com o que falta.
            let same = |e: &&Entry| e.job.torrent.as_ref().is_some_and(|t| t.id == from.id);
            let (held, active) = {
                let jobs = self.jobs.lock().unwrap();
                let of = || jobs.values().filter(same);
                (of().any(|e| e.job.torrent.as_ref().is_some_and(|t| t.held)), of().any(|e| matches!(e.job.status, Status::Downloading | Status::Processing)))
            };
            if held && !active {
                t.delete(&from.id).await?;
                self.released(&from.id);
                t.wake.notify_one();
                return Ok(Some(from.id.clone()));
            }
            // Os de trás não passam na frente: um grande esperaria para sempre.
            break;
        }
        Ok(None)
    }

    fn released(&self, id: &str) {
        let mut jobs = self.jobs.lock().unwrap();
        for e in jobs.values_mut() { if let Some(t) = e.job.torrent.as_mut().filter(|t| t.id == id) { t.held = false; } }
        if let Err(e) = self.save(&jobs) { tracing::error!("não salvei a fila: {e:#}"); }
    }

    async fn let_go(&self, t: &Torrents, id: &str) -> Result<()> {
        t.delete(id).await?;
        self.released(id);
        t.touched.lock().unwrap().remove(id);
        let _ = tokio::fs::remove_file(t.saved_as(id)).await;
        Ok(())
    }

    /// Tira do disco os torrents de que ninguém mais precisa.
    async fn drop_finished(&self, t: &Torrents, all: &HashMap<String, Info>) -> Result<()> {
        let (mut needed, mut used) = (HashSet::new(), HashSet::new());
        for e in self.jobs.lock().unwrap().values() {
            let Some(from) = &e.job.torrent else { continue };
            used.insert(from.id.clone());
            if !e.job.status.finished() { needed.insert(from.id.clone()); }
        }
        for id in all.keys().filter(|id| !needed.contains(*id)) {
            let quiet = t.touched.lock().unwrap().entry(id.clone()).or_insert_with(Instant::now).elapsed();
            if quiet > t.poll * if used.contains(id) { LINGER } else { FORGOTTEN } { self.let_go(t, id).await?; }
        }
        let known: HashSet<String> = self.jobs.lock().unwrap().iter().filter(|(_, e)| !e.job.status.finished()).map(|(id, _)| id.clone()).collect();
        t.started.lock().unwrap().retain(|id, _| known.contains(id));
        Ok(())
    }

    /// Guarda um vídeo que o torrent terminou, pelo mesmo caminho dos outros.
    async fn take_from_torrent(&self, job: Job) {
        let part = self.cfg.data.join("staging").join(format!("{}.part", job.id));
        let result = async {
            let (t, from) = (self.torrents.as_ref().context("torrent desligado")?, job.torrent.as_ref().context("sem torrent")?);
            let ext = media::video_extension(&from.name).context("não é um vídeo")?;
            let dest = job.media.library_path(&ext);
            self.library_mounted().await;
            // O servidor caiu entre guardar o vídeo e anotar que guardou.
            if std::fs::metadata(self.cfg.library.join(&dest)).is_ok_and(|m| Some(m.len()) == job.total) { return self.settle(&job, &dest).await; }
            let file = t.on_disk(&from.name).context("o vídeo não está onde o qBittorrent disse")?;
            let _ = tokio::fs::remove_file(&part).await;
            // Outro nome para o mesmo arquivo: não ocupa o disco duas vezes.
            if tokio::fs::hard_link(&file, &part).await.is_err() { tokio::fs::copy(&file, &part).await?; }
            if let Some(base) = self.cfg.converter.as_deref() {
                match self.probe(base, &part).await {
                    Ok(None) => bail!("o arquivo não é um vídeo legível"),
                    Ok(Some(p)) => if let Some(why) = job.voice.and_then(|v| crate::follow::wrong_voice(v, &p.audio_languages)) { bail!(why); },
                    Err(_) => {}
                }
            }
            self.finish(&job, &part, &dest).await
        }.await;
        let _ = tokio::fs::remove_file(&part).await;
        if let Err(e) = result { self.fail(&job.id, &format!("{e:#}")); }
        self.wake_conversions.notify_one();
        if let Some(t) = &self.torrents { t.wake.notify_one(); }
    }
}

/// Lê um `.torrent` sem confiar no tamanho anunciado.
async fn read_torrent(mut res: reqwest::Response) -> Result<Source, ApiError> {
    let bad = || refuse(StatusCode::BAD_REQUEST, "o link não entrega um arquivo .torrent");
    let mut all = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|_| bad())? {
        all.extend_from_slice(&chunk);
        if all.len() > MAX_FILE { return Err(bad()); }
    }
    // Todo .torrent é um dicionário "bencode".
    if all.first() != Some(&b'd') { return Err(bad()); }
    Ok(Source::File(all))
}

// A busca, pelo Prowlarr.

pub struct Prowlarr {
    http: reqwest::Client, base: Url, key: String,
    /// De onde vem cada resultado. O endereço leva a chave do Prowlarr, então não sai daqui.
    found: Mutex<HashMap<String, (Instant, String)>>,
}

#[derive(Deserialize)]
pub struct Wanted { pub queries: Vec<String>, #[serde(default)] pub series: bool }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hit {
    title: String, #[serde(default)] size: u64, #[serde(default)] indexer: String, #[serde(default)] protocol: String,
    seeders: Option<u32>, leechers: Option<u32>, download_url: Option<String>, magnet_url: Option<String>, publish_date: Option<String>,
}
#[derive(Deserialize)]
struct Site { id: u32, name: String, #[serde(default)] enable: bool, #[serde(default)] protocol: String }
#[derive(Serialize)]
pub struct Findings { pub found: Vec<Release>, /** Os sites que não responderam. */ pub silent: Vec<String>, /** Quantos sites há para procurar. */ pub sites: usize }
#[derive(Serialize)]
pub struct Release { pub id: String, pub title: String, pub size: u64, site: String, pub seeds: u32, peers: u32, date: Option<String> }

const KEPT_FOR: Duration = Duration::from_secs(2 * 3600);
/// Um site travado não pode segurar os outros.
const SITE_LIMIT: Duration = Duration::from_secs(40);
const MAX_QUERIES: usize = 8;
const MAX_FOUND: usize = 200;

impl Prowlarr {
    pub fn new(url: &str, key: String) -> Result<Self> {
        // Um resultado pode levar a um magnet, que não é um endereço que dê para seguir.
        let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(SITE_LIMIT).build()?;
        Ok(Self { http, base: Url::parse(url).context("PROWLARR_URL inválido")?, key, found: Default::default() })
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        Ok(self.http.get(self.base.join(path)?).header("X-Api-Key", &self.key).query(query).send().await?.error_for_status()?.json().await?)
    }

    async fn search(&self, site: u32, text: &str, series: bool) -> Result<Vec<Hit>> {
        let site = site.to_string();
        self.get("api/v1/search", &[("query", text), ("indexerIds", &site), ("type", "search"), ("categories", if series { "5000" } else { "2000" }), ("limit", "100")]).await
    }
}

/// Sem acento, sem pontuação e em minúsculas, para comparar nomes.
pub fn plain(text: &str) -> String {
    text.to_lowercase().chars().filter(|c| !matches!(c, '\'' | '’')).map(|c| match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' => 'a', 'é' | 'è' | 'ê' | 'ë' => 'e', 'í' | 'ì' | 'î' | 'ï' => 'i', 'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'ø' => 'o',
        'ú' | 'ù' | 'û' | 'ü' => 'u', 'ç' => 'c', 'ñ' => 'n', c if c.is_alphanumeric() => c, _ => ' ',
    }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Há sites que respondem com o que têm de parecido, ou com as novidades.
fn answers(title: &str, query: &str) -> bool {
    let (title, query) = (plain(title), plain(query));
    let words: HashSet<&str> = title.split(' ').collect();
    // Só o nome conta: o ano e o número do episódio podem estar escritos de outro jeito.
    let name = query.split(' ').filter(|w| !w.chars().any(|c| c.is_ascii_digit()));
    let mut some = false;
    let all = name.inspect(|_| some = true).all(|w| words.contains(w));
    if some { all } else { query.split(' ').all(|w| words.contains(w)) }
}

/// Se o nome começa pelo título, fora a etiqueta do grupo: "Dark" também está em "Yandere Dark Elf".
fn opens_with(title: &str, query: &str) -> bool {
    let mut title = title.trim_start();
    while let Some((_, rest)) = title.strip_prefix('[').and_then(|t| t.split_once(']')) { title = rest.trim_start(); }
    let (title, query) = (plain(title), plain(query));
    let name: Vec<&str> = query.split(' ').filter(|w| !w.chars().any(|c| c.is_ascii_digit())).collect();
    title.split(' ').take(name.len()).eq(name)
}

impl Queue {
    pub async fn find_releases(&self, wanted: Wanted) -> Result<Findings, ApiError> {
        self.torrents()?;
        let p = self.prowlarr.as_ref().ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "a busca está desligada neste servidor"))?;
        let queries: Vec<&str> = wanted.queries.iter().map(|q| q.trim()).filter(|q| !q.is_empty() && q.chars().count() <= 200).take(MAX_QUERIES).collect();
        let sites: Vec<Site> = p.get("api/v1/indexer", &[]).await.map_err(|e| {
            tracing::warn!("o Prowlarr falhou: {e:#}");
            refuse(StatusCode::BAD_GATEWAY, "a busca não respondeu; tente daqui a pouco")
        })?;
        let sites: Vec<Site> = sites.into_iter().filter(|s| s.enable && s.protocol == "torrent").collect();
        let each = sites.iter().flat_map(|s| queries.iter().map(move |q| (s, *q))).map(|(s, q)| async move { (s, q, p.search(s.id, q, wanted.series).await) });
        let mut hits: Vec<Hit> = vec![];
        let mut silent: Vec<String> = vec![];
        for (site, q, answer) in futures_util::future::join_all(each).await {
            match answer {
                Ok(all) => hits.extend(all.into_iter().filter(|h| answers(&h.title, q))),
                Err(e) => {
                    tracing::warn!("{} não respondeu à busca: {e:#}", site.name);
                    if !silent.contains(&site.name) { silent.push(site.name.clone()); }
                }
            }
        }
        hits.retain(|h| h.protocol == "torrent" || h.protocol.is_empty());
        hits.sort_by_key(|h| (!queries.iter().any(|q| opens_with(&h.title, q)), std::cmp::Reverse(h.seeders.unwrap_or(0))));
        let mut seen = HashSet::new();
        hits.retain(|h| seen.insert((plain(&h.title), h.size)));
        let mut links = p.found.lock().unwrap();
        links.retain(|_, (at, _)| at.elapsed() < KEPT_FOR);
        let found = hits.into_iter().take(MAX_FOUND).filter_map(|h| {
            let id = uuid::Uuid::new_v4().to_string();
            // Alguns sites põem o magnet no lugar do endereço, e outros o contrário.
            let link = [h.magnet_url, h.download_url].into_iter().flatten().find(|l| !l.is_empty())?;
            links.insert(id.clone(), (Instant::now(), link));
            Some(Release { id, title: h.title, size: h.size, site: h.indexer, seeds: h.seeders.unwrap_or(0), peers: h.leechers.unwrap_or(0), date: h.publish_date })
        }).collect();
        Ok(Findings { found, silent, sites: sites.len() })
    }

    /// O magnet ou o `.torrent` de um resultado da busca.
    pub async fn release_source(&self, id: &str) -> Result<Source, ApiError> {
        let gone = || refuse(StatusCode::NOT_FOUND, "esta busca já é antiga; procure de novo");
        let p = self.prowlarr.as_ref().ok_or_else(gone)?;
        let link = p.found.lock().unwrap().get(id).map(|(_, l)| l.clone()).ok_or_else(gone)?;
        if is_magnet(&link) { return Ok(Source::Magnet(link)); }
        let failed = |e: reqwest::Error| {
            tracing::warn!("o Prowlarr não entregou o torrent: {:?}", e.without_url());
            refuse(StatusCode::BAD_GATEWAY, "o site não entregou este arquivo; tente outro")
        };
        let url = Url::parse(&link).map_err(|_| gone())?;
        // Fora do Prowlarr, o endereço é de um desconhecido e passa pelo mesmo filtro dos links.
        if url.origin() != p.base.origin() {
            crate::net::check_url(&url, self.cfg.allow_private).map_err(|e| refuse(StatusCode::BAD_REQUEST, &e))?;
            return self.fetch_torrent(url).await;
        }
        let res = p.http.get(url).header("X-Api-Key", &p.key).send().await.map_err(failed)?;
        if res.status().is_redirection() {
            let to = res.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or_default();
            if is_magnet(to) { return Ok(Source::Magnet(to.into())); }
            let to = Url::parse(to).map_err(|_| refuse(StatusCode::BAD_GATEWAY, "o site não entregou este arquivo; tente outro"))?;
            crate::net::check_url(&to, self.cfg.allow_private).map_err(|e| refuse(StatusCode::BAD_REQUEST, &e))?;
            return self.fetch_torrent(to).await;
        }
        // O Prowlarr deixa de lado por uns minutos um site que falhou.
        if res.status() == StatusCode::TOO_MANY_REQUESTS { return Err(refuse(StatusCode::BAD_GATEWAY, "este site falhou há pouco e está em pausa; tente de novo em alguns minutos")); }
        read_torrent(res.error_for_status().map_err(failed)?).await
    }
}

pub fn is_magnet(text: &str) -> bool { text.trim_start().get(..7).is_some_and(|m| m.eq_ignore_ascii_case("magnet:")) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_magnet_says_which_torrent_it_is() {
        let hex = "08ada5a7a6183aae1e09d831df6748d566095a10";
        assert_eq!(id_of(&format!("magnet:?dn=Sintel&xt=urn:btih:{}", hex.to_uppercase())).as_deref(), Some(hex));
        assert_eq!(id_of("magnet:?xt=urn:btih:BCW2LJ5GDA5K4HQJ3AY56Z2I2VTASWQQ").as_deref(), Some(hex));
        for bad in ["magnet:?xt=nada", "magnet:?dn=x", "http://a/b", "magnet:?xt=urn:btih:../../x"] { assert_eq!(id_of(bad), None, "{bad}"); }
    }

    #[test]
    fn what_a_site_sends_must_be_what_was_asked() {
        assert!(answers("Duna.Parte.Dois.2024.1080p.DUBLADO", "Duna: Parte Dois 2024"));
        assert!(answers("Missao Impossivel 1996", "Missão: Impossível 1996") && answers("Marvels Loki S01E02", "Marvel's Loki S01E02"));
        assert!(opens_with("[WEB] Dark.S01.1080p", "Dark S01") && opens_with("Duna Parte Dois 2024", "Duna: Parte Dois 2024"));
        assert!(!opens_with("[WF] Yandere Dark Elf (S01)", "Dark S01"));
        assert!(!answers("Dunas do Barato", "Duna 2021") && !answers("Outra Coisa 2024", "Duna 2024"));
        // Um título que é só número não aceita qualquer coisa.
        assert!(answers("1917.2019.1080p", "1917 2019") && !answers("Outra Coisa 2019", "1917 2019"));
    }

    #[test]
    fn a_name_from_a_torrent_cannot_leave_its_folder() {
        let data = tempfile::tempdir().unwrap();
        let t = Torrents::new("http://x".into(), "k".into(), data.path(), Duration::ZERO).unwrap();
        std::fs::write(data.path().join("jobs.json"), "segredo").unwrap();
        std::fs::write(t.dir.join("a.mkv"), "a").unwrap();
        std::os::unix::fs::symlink(data.path().join("jobs.json"), t.dir.join("link.mkv")).unwrap();
        std::os::unix::fs::symlink(data.path(), t.dir.join("pasta")).unwrap();
        assert!(t.on_disk("a.mkv").is_some());
        for bad in ["../../jobs.json", "/etc/passwd", "link.mkv", "pasta/jobs.json", "falta.mkv"] { assert!(t.on_disk(bad).is_none(), "{bad}"); }
    }
}
