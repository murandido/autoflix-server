//! Fila de importação: um download por vez, com o estado salvo em disco.
use crate::{anime::Anime, finder::{Finder, Lookup}, follow::Follows, tmdb::{Ids, Tmdb, Who}, torrents::{Prowlarr, Torrent, Torrents}, Config, convert_queue::{Version, VersionStatus}, jellyfin::Jellyfin, loans::Loan, uploads::Incoming, media::{self, Media}, versions::{Kind, Probe}};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use tokio::{io::AsyncWriteExt, sync::Notify};
use tokio_util::sync::CancellationToken;
use url::Url;

const SPACE_CHECK_EVERY: u64 = 64 << 20;
const PEEK: usize = 4 << 20;
const FUSE: u64 = 0x6573_5546;
/// Só nos testes, por estar sempre montado.
const PROC: u64 = if cfg!(test) { 0x9fa0 } else { FUSE };

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status { Queued, WaitingSpace, Downloading, Uploading, Processing, Done, Failed, Cancelled }

impl Status {
    pub fn finished(self) -> bool {
        matches!(self, Status::Done | Status::Failed | Status::Cancelled)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    /// De onde baixar; `None` para o que já estava na biblioteca.
    #[serde(default)]
    pub url: Option<Url>,
    /// A extensão do arquivo, quando ele vem de um computador e não de um link.
    #[serde(default)]
    pub upload: Option<String>,
    /// O vídeo de um torrent, quando ele vem de um.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<Torrent>,
    pub media: Media,
    /// Quem é o título, quando foi escolhido na busca.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<Ids>,
    /// O nome do arquivo no computador de onde veio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// A busca automática de legenda, para o que chegou sem português.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookup: Option<Lookup>,
    /// O áudio que o vídeo precisa ter, quando ninguém conferiu a escolha.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<crate::release::Voice>,
    pub status: Status,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub error: Option<String>,
    pub path: Option<PathBuf>,
    pub created_at: u64,
    /// As versões menores pedidas, na ordem em que serão feitas.
    #[serde(default)]
    pub versions: Vec<Version>,
    /// Deixa as versões para um PC com o app aberto; o servidor assume se nenhum aparecer.
    #[serde(default)]
    pub prefer_pc: bool,
    /// O original, medido depois de chegar.
    #[serde(default)]
    pub source: Option<Probe>,
    /// O que falta para chegar ao Drive; só na resposta, nunca em disco.
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub drive: Option<crate::drive::Sending>,
}

impl Job {
    /// Ocupa a máquina ou vai ocupar já. Esperar espaço não conta: as conversões podem seguir. Um
    /// torrent também não, porque pode levar dias para achar quem tenha o arquivo.
    pub fn busy(&self) -> bool {
        self.status == Status::Processing || (self.torrent.is_none() && matches!(self.status, Status::Queued | Status::Downloading))
    }
    pub fn new(media: Media, versions: &[Kind], prefer_pc: bool) -> Result<Self> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
        Ok(Self {
            id: uuid::Uuid::new_v4().to_string(), url: None, upload: None, torrent: None, media, ids: None, release: None, lookup: None, voice: None, status: Status::Queued,
            downloaded: 0, total: None, error: None, path: None, created_at: now,
            versions: Kind::ALL.into_iter().filter(|k| versions.contains(k)).map(Version::new).collect(),
            prefer_pc, source: None, drive: None,
        })
    }
}

pub struct Entry {
    pub job: Job,
    pub cancel: CancellationToken,
    /// Desde quando as versões esperam por um PC.
    pub waiting_since: Instant,
    /// O envio de um computador que já tem lugar no disco.
    pub incoming: Option<Incoming>,
}
impl Entry {
    fn new(job: Job) -> Self { Self { job, cancel: CancellationToken::new(), waiting_since: Instant::now(), incoming: None } }
}

pub enum Removal { Cancelled, Removed, Busy, NotFound }

/// O disco não comporta o arquivo agora; a importação espera em vez de falhar.
#[derive(Debug)]
pub struct NoSpace;
impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("sem espaço livre suficiente") }
}
impl std::error::Error for NoSpace {}

pub struct Queue {
    pub cfg: Config,
    pub jobs: Mutex<HashMap<String, Entry>>,
    wake: Notify,
    pub wake_conversions: Notify,
    pub wake_lookups: Notify,
    pub finder: Finder,
    pub follows: Follows,
    /// Quantas vezes pediram para avisar o Jellyfin; só o último pedido avisa.
    pub told: std::sync::atomic::AtomicU64,
    pub http: reqwest::Client,
    pub torrents: Option<Torrents>,
    pub prowlarr: Option<Prowlarr>,
    pub converter: reqwest::Client,
    pub jellyfin: Jellyfin,
    pub tmdb: Tmdb,
    pub anime: Arc<Anime>,
    /// Medir um link baixa um pedaço dele; poucos de cada vez.
    peeks: tokio::sync::Semaphore,
    pub loans: Mutex<HashMap<String, Loan>>,
    /// O último sinal de qualquer PC.
    pub pc_seen: Mutex<Option<Instant>>,
}

impl Queue {
    pub fn open(cfg: Config, jellyfin: Jellyfin) -> Result<Arc<Self>> {
        // A pasta de downloads só guarda parciais, que recomeçam do zero.
        let staging = cfg.data.join("staging");
        std::fs::create_dir_all(&staging)?;
        for f in std::fs::read_dir(&staging)? {
            let p = f?.path();
            if p.extension().is_some_and(|e| e == "part") { std::fs::remove_file(p)?; }
        }
        let saved: Vec<Job> = match std::fs::read(cfg.data.join("jobs.json")) {
            Ok(b) => serde_json::from_slice(&b).context("jobs.json ilegível")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        let jobs = saved.into_iter().map(|mut job| {
            let sending = job.upload.is_some() && matches!(job.status, Status::Uploading | Status::Processing);
            // Já tinha chegado inteiro: falta só guardar, e o computador não volta mais.
            if sending { if job.status == Status::Processing { job.downloaded = job.total.unwrap_or(0); } job.status = Status::Uploading; }
            else if !job.status.finished() { job.status = Status::Queued; job.downloaded = 0; }
            for v in &mut job.versions {
                // Quem parou foi o servidor, então não conta como desistência do PC.
                if v.on_pc && !v.status.finished() { v.pc_tries = v.pc_tries.saturating_sub(1); }
                v.restart();
            }
            (job.id.clone(), Entry::new(job))
        }).collect();
        let http = crate::net::download_client(cfg.allow_private)?;
        let converter = reqwest::Client::builder().no_proxy().connect_timeout(Duration::from_secs(5)).build()?;
        let tmdb = Tmdb::new(cfg.tmdb.clone(), cfg.tmdb_token.clone())?;
        let anime = Arc::new(Anime::open(cfg.anilist.clone(), cfg.anime_list.clone(), cfg.data.clone())?);
        let torrents = cfg.qbittorrent.clone().map(|(url, key)| Torrents::new(url, key, &cfg.data, cfg.torrent_poll)).transpose()?;
        let prowlarr = cfg.prowlarr.clone().map(|(url, key)| Prowlarr::new(&url, key)).transpose()?;
        let finder = Finder::new(cfg.subtitles.clone(), cfg.allow_private)?;
        let follows = Follows::open(&cfg.data)?;
        let queue = Arc::new(Self {
            follows,
            torrents, prowlarr,
            tmdb, anime,
            cfg, jobs: Mutex::new(jobs), wake: Notify::new(), wake_conversions: Notify::new(), wake_lookups: Notify::new(), finder, told: Default::default(),
            http, converter, jellyfin, peeks: tokio::sync::Semaphore::new(2),
            loans: Default::default(), pc_seen: Default::default(),
        });
        let mut jobs = queue.jobs.lock().unwrap();
        for e in jobs.values_mut().filter(|e| e.job.status == Status::Uploading) {
            let whole = e.job.total == Some(e.job.downloaded);
            e.incoming = if whole { Some(Incoming::whole(e.job.downloaded)) } else { queue.resume_upload(&e.job.id) };
            if !whole { e.job.downloaded = e.incoming.as_ref().map_or(0, Incoming::resumed_at); }
        }
        queue.drop_stray_subtitles(|id| jobs.get(id).is_some_and(|e| !e.job.status.finished()));
        // Sobras de envios que já acabaram.
        for f in std::fs::read_dir(&staging)?.flatten() {
            let p = f.path();
            let known = p.file_stem().is_some_and(|s| jobs.get(&*s.to_string_lossy()).is_some_and(|e| e.incoming.is_some()));
            if p.extension().is_some_and(|e| e == "upload") && !known { std::fs::remove_file(p)?; }
        }
        drop(jobs);
        Ok(queue)
    }

    pub fn add(&self, url: Url, media: Media, ids: Option<Ids>, versions: &[Kind], prefer_pc: bool) -> Result<Job> {
        let job = Job { url: Some(url), ids, ..Job::new(media, versions, prefer_pc)? };
        self.insert(&mut self.jobs.lock().unwrap(), vec![job.clone()])?;
        self.wake.notify_one();
        Ok(job)
    }

    /// Guarda todos ou, se o disco recusar, nenhum.
    pub fn insert(&self, jobs: &mut HashMap<String, Entry>, new: Vec<Job>) -> Result<()> {
        let ids: Vec<String> = new.iter().map(|j| j.id.clone()).collect();
        jobs.extend(new.into_iter().map(|j| (j.id.clone(), Entry::new(j))));
        self.save(jobs).inspect_err(|_| for id in &ids { jobs.remove(id); })
    }

    pub fn list(&self) -> Vec<Job> {
        let mut all: Vec<Job> = self.jobs.lock().unwrap().values().map(|e| e.job.clone()).collect();
        all.sort_by_key(|j| std::cmp::Reverse(j.created_at));
        all
    }

    pub fn get(&self, id: &str) -> Option<Job> {
        self.jobs.lock().unwrap().get(id).map(|e| e.job.clone())
    }

    /// Cancela o que está em andamento, ou tira da lista o que já terminou. Nunca apaga da biblioteca.
    /// Com o original pronto, "em andamento" são as versões menores.
    pub fn remove(&self, id: &str) -> Result<Removal> {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(e) = jobs.get_mut(id) else { return Ok(Removal::NotFound) };
        let before = e.job.clone();
        let done = match e.job.status {
            Status::Processing => return Ok(Removal::Busy),
            Status::Done if e.job.versions.iter().any(|v| !v.status.finished()) => {
                e.job.versions.iter_mut().for_each(Version::cancel);
                e.cancel.cancel();
                Removal::Cancelled
            }
            s if s.finished() => { jobs.remove(id); Removal::Removed }
            s => {
                e.job.status = Status::Cancelled;
                e.cancel.cancel();
                if s == Status::Uploading { let _ = std::fs::remove_file(self.upload_part(id)); }
                self.drop_staged_subtitles(id);
                Removal::Cancelled
            }
        };
        self.save(&jobs)?;
        self.follows.removed(&before);
        self.wake_conversions.notify_one();
        if let Some(t) = &self.torrents { t.wake.notify_one(); }
        Ok(done)
    }

    pub fn save(&self, jobs: &HashMap<String, Entry>) -> Result<()> {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let list: Vec<&Job> = jobs.values().map(|e| &e.job).collect();
        let tmp = self.cfg.data.join("jobs.json.tmp");
        // Links podem carregar tokens, então só o dono lê o arquivo.
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(&serde_json::to_vec(&list)?)?;
        f.sync_all()?;
        std::fs::rename(tmp, self.cfg.data.join("jobs.json"))?;
        Ok(())
    }

    /// Altera a importação, a menos que ela já tenha terminado ou sido cancelada.
    pub fn update(&self, id: &str, persist: bool, f: impl FnOnce(&mut Job)) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(e) = jobs.get_mut(id).filter(|e| !e.job.status.finished()) else { return false };
        f(&mut e.job);
        if persist && let Err(e) = self.save(&jobs) { tracing::error!("não salvei a fila: {e:#}"); }
        true
    }

    pub async fn run(self: Arc<Self>) {
        self.take_in_what_arrived();
        loop {
            let next = {
                let jobs = self.jobs.lock().unwrap();
                jobs.values().filter(|e| e.job.status == Status::Queued && e.job.torrent.is_none())
                    .min_by_key(|e| e.job.created_at).map(|e| (e.job.clone(), e.cancel.clone()))
            };
            match next {
                Some((job, cancel)) => {
                    self.process(job, cancel).await;
                    self.wake_conversions.notify_one();
                }
                None => self.wake.notified().await,
            }
        }
    }

    async fn process(&self, job: Job, cancel: CancellationToken) {
        let part = self.cfg.data.join("staging").join(format!("{}.part", job.id));
        let result = loop {
            let attempt = tokio::select! {
                _ = cancel.cancelled() => break Ok(()),
                r = self.download(&job, &part) => r,
            };
            match attempt {
                Ok(dest) => {
                    if !self.update(&job.id, true, |j| j.status = Status::Processing) { break Ok(()) }
                    break self.finish(&job, &part, &dest).await;
                }
                Err(e) if e.is::<NoSpace>() => {
                    let _ = tokio::fs::remove_file(&part).await;
                    self.update(&job.id, true, |j| { j.status = Status::WaitingSpace; j.downloaded = 0; });
                    tokio::select! {
                        _ = cancel.cancelled() => break Ok(()),
                        _ = tokio::time::sleep(self.cfg.retry * 2) => {}
                    }
                }
                Err(e) => break Err(e),
            }
        };
        let _ = tokio::fs::remove_file(&part).await;
        if let Err(e) = result {
            // `without_url` evita expor em log o token que um link pode ter.
            let text = match e.downcast::<reqwest::Error>() {
                Ok(e) => {
                    let e = e.without_url();
                    tracing::warn!(id = job.id, "erro de rede: {e:?}");
                    describe(&e)
                }
                Err(e) => format!("{e:#}"),
            };
            tracing::warn!(id = job.id, "importação falhou: {text}");
            self.update(&job.id, true, |j| { j.status = Status::Failed; j.error = Some(text); });
            self.drop_staged_subtitles(&job.id);
        }
    }

    /// Baixa para `part` e devolve o caminho final relativo à biblioteca.
    async fn download(&self, job: &Job, part: &Path) -> Result<PathBuf> {
        self.library_mounted().await;
        self.update(&job.id, true, |j| j.status = Status::Downloading);
        let res = self.http.get(job.url.clone().context("sem link")?).send().await?.error_for_status()?;
        let head = |n: &str| res.headers().get(n).and_then(|v| v.to_str().ok());
        let ext = media::pick_extension(head("content-disposition"), res.url().path(), head("content-type"))
            .ok_or_else(|| anyhow!("o link não entrega um arquivo de vídeo (tipo: {})", head("content-type").unwrap_or("desconhecido")))?;
        if head("content-type").is_some_and(|t| t.starts_with("text/html")) {
            bail!("o link abre uma página, não o arquivo de vídeo");
        }
        let dest = job.media.library_path(&ext);
        if self.cfg.library.join(&dest).exists() { bail!("já existe na biblioteca: {}", dest.display()); }

        let total = res.content_length();
        let (free, capacity) = self.space()?;
        if self.room(total.unwrap_or(0)) > capacity {
            bail!("o arquivo não cabe neste disco");
        }
        if self.room(total.unwrap_or(0)) > free { return Err(NoSpace.into()); }
        {
            let mut jobs = self.jobs.lock().unwrap();
            if !self.fits(self.reserved(&jobs, &job.id), total.unwrap_or(0)) { return Err(NoSpace.into()); }
            if let Some(e) = jobs.get_mut(&job.id) { e.job.total = total; }
        }

        let mut file = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(part).await?);
        let (mut done, mut checked) = (0u64, 0u64);
        let mut body = res.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await?;
            done += chunk.len() as u64;
            self.update(&job.id, false, |j| j.downloaded = done);
            if done - checked >= SPACE_CHECK_EVERY {
                checked = done;
                if self.space()?.0 < self.cfg.min_free { return Err(NoSpace.into()); }
                // Sem tamanho anunciado, só dá para conferir o teto pelo caminho.
                if total.is_none() && !self.fits(self.reserved(&self.jobs.lock().unwrap(), &job.id), done) { return Err(NoSpace.into()); }
            }
        }
        file.flush().await?;
        file.get_ref().sync_all().await?;
        if done == 0 || total.is_some_and(|t| t != done) { bail!("download incompleto: {done} bytes recebidos"); }
        Ok(dest)
    }

    pub async fn finish(&self, job: &Job, part: &Path, dest: &Path) -> Result<()> {
        self.place(&job.id, part, dest).await?;
        self.settle(job, dest).await
    }

    pub async fn settle(&self, job: &Job, dest: &Path) -> Result<()> {
        // O arquivo já está salvo: se o aviso ao Jellyfin falhar, a importação continua valendo.
        let subtitles = self.shelve_subtitles(job, dest).await;
        if let Some(ids) = &job.ids { self.identify(dest, Who::Ids(ids.clone())).await; }
        let warning = self.jellyfin.refresh().await.err().map(|e| format!("salvo, mas o Jellyfin não foi avisado: {e:#}")).or(subtitles);
        tracing::info!(id = job.id, path = %dest.display(), "importação concluída");
        let lookup = self.lookup_for(job, dest);
        self.update(&job.id, true, |j| { j.path = Some(dest.into()); j.error = warning; j.lookup = lookup; j.status = Status::Done; });
        self.wake_lookups.notify_one();
        Ok(())
    }

    /// Põe um arquivo pronto na biblioteca, sem nunca trocar um que já está lá.
    pub async fn place(&self, id: &str, part: &Path, dest: &Path) -> Result<()> {
        loop {
            self.library_mounted().await;
            match self.try_place(id, part, dest).await {
                // A montagem caiu no meio: o recebido continua aqui, e a cópia recomeça quando ela voltar.
                Err(e) if part.exists() && !self.library_ready() => tracing::warn!("a biblioteca caiu durante a cópia: {e:#}"),
                done => return done,
            }
        }
    }

    async fn try_place(&self, id: &str, part: &Path, dest: &Path) -> Result<()> {
        let target = self.cfg.library.join(dest);
        let dir = target.parent().context("destino inválido")?;
        tokio::fs::create_dir_all(dir).await?;
        if target.exists() { bail!("já existe na biblioteca: {}", dest.display()); }
        if let Err(e) = tokio::fs::rename(part, &target).await {
            if e.kind() != std::io::ErrorKind::CrossesDevices { return Err(e.into()); }
            // Outro disco: copia com nome oculto para o Jellyfin nunca ver um arquivo pela metade.
            let hidden = dir.join(format!(".{id}.part"));
            let copied = async {
                tokio::fs::copy(part, &hidden).await?;
                tokio::fs::File::open(&hidden).await?.sync_all().await?;
                tokio::fs::rename(&hidden, &target).await
            }.await;
            if let Err(e) = copied { let _ = tokio::fs::remove_file(&hidden).await; return Err(e.into()); }
        }
        Ok(())
    }

    /// Se a biblioteca está no lugar. Sem a montagem, a pasta existe, mas é do disco local.
    pub fn library_ready(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        if !self.cfg.library_is_mount { return true; }
        let device = |p: &Path| std::fs::metadata(p).map(|m| m.dev());
        let Ok(library) = device(&self.cfg.library) else { return false };
        // No contêiner a pasta é sempre um ponto de montagem; o que muda é o tipo do que está nela.
        let kind = rustix::fs::statfs(&self.cfg.library).map(|s| s.f_type as u64);
        device(&self.cfg.data).is_ok_and(|data| data != library) && kind.is_ok_and(|k| k == FUSE || k == PROC)
    }

    pub async fn library_mounted(&self) {
        let mut told = false;
        while !self.library_ready() {
            if !std::mem::replace(&mut told, true) { tracing::warn!("a biblioteca não está montada; esperando"); }
            tokio::time::sleep(self.cfg.retry).await;
        }
    }

    /// Mede o vídeo de um link pelo começo dele. `None` quando o começo não basta para saber.
    pub async fn peek(&self, url: Url) -> Result<Option<(Probe, Option<u64>)>> {
        let Some(base) = self.cfg.converter.as_deref() else { return Ok(None) };
        let _turn = self.peeks.acquire().await?;
        let part = self.cfg.data.join("staging").join(format!("medir-{}.part", uuid::Uuid::new_v4()));
        let measured = tokio::time::timeout(Duration::from_secs(20), async {
            let res = self.http.get(url).send().await?.error_for_status()?;
            let total = res.content_length();
            let (mut head, mut body) = (Vec::new(), res.bytes_stream());
            while head.len() < PEEK && let Some(chunk) = body.next().await { head.extend_from_slice(&chunk?); }
            drop(body);
            tokio::fs::write(&part, head).await?;
            let Some(mut probe) = self.probe(base, &part).await? else { return anyhow::Ok(None) };
            // O arquivo medido está cortado; a taxa certa vem do tamanho anunciado.
            probe.bitrate = total.map(|t| (t as f64 * 8.0 / probe.duration) as u64);
            Ok(Some((probe, total)))
        }).await;
        let _ = tokio::fs::remove_file(&part).await;
        measured.context("o link demorou demais")?
    }

    /// Bytes livres e capacidade do disco dos downloads.
    /// O que as outras importações e as conversões em andamento ocupam ou vão ocupar.
    pub fn reserved(&self, jobs: &HashMap<String, Entry>, except: &str) -> u64 {
        jobs.values().map(|Entry { job, incoming, .. }| {
            let arriving = matches!(job.status, Status::Downloading | Status::Processing) || (job.status == Status::Uploading && incoming.is_some());
            // Um vídeo já importado continua no disco enquanto o torrent dele não sai.
            let held = job.status.finished() && job.torrent.as_ref().is_some_and(|t| t.held);
            let own = (arriving || held) && job.id != except;
            let import = if own { job.total.unwrap_or(0).max(job.downloaded) } else { 0 };
            let versions = job.versions.iter().filter(|v| v.status == VersionStatus::Converting);
            versions.filter_map(|v| v.estimate).fold(import, u64::saturating_add)
        }).fold(0, u64::saturating_add)
    }

    /// Se cabe no teto. O que passa dele sozinho não esperaria nunca: entra quando não há mais nada.
    pub fn fits(&self, reserved: u64, size: u64) -> bool {
        reserved == 0 || reserved.saturating_add(size) <= self.cfg.max_staging
    }

    /// Quanto precisa estar livre para receber um arquivo. Numa biblioteca montada, ele ainda
    /// ocupa o cache de envio, neste mesmo disco, enquanto o recebido não é apagado.
    pub fn room(&self, size: u64) -> u64 {
        size.saturating_mul(if self.cfg.library_is_mount { 2 } else { 1 }).saturating_add(self.cfg.min_free)
    }

    pub fn space(&self) -> Result<(u64, u64)> {
        let s = rustix::fs::statvfs(&self.cfg.data)?;
        Ok((s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize))
    }
}

/// O erro de rede em palavras de quem colou o link; o detalhe técnico fica no log.
pub fn describe(e: &reqwest::Error) -> String {
    let mut cause = std::error::Error::source(e);
    while let Some(c) = cause {
        let text = c.to_string();
        if crate::net::REFUSALS.contains(&text.as_str()) { return text; }
        cause = c.source();
    }
    if let Some(status) = e.status() {
        return match status.as_u16() {
            401 | 403 => "o servidor do link recusou o acesso (o link pode ter expirado)".into(),
            404 | 410 => "o arquivo não existe mais nesse link".into(),
            code => format!("o servidor do link respondeu com erro (HTTP {code})"),
        };
    }
    if e.is_timeout() { "o servidor do link demorou demais para responder" }
    else if e.is_connect() { "não foi possível conectar ao servidor do link" }
    else { "a conexão com o servidor do link falhou" }.into()
}
