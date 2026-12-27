//! Envio de um arquivo do computador, em pedaços. O que já chegou sobrevive a quedas, dos dois lados.
use crate::{ApiError, jobs::{Job, Queue, Status}, loans::CHUNK, media::{self, Media}, versions::Kind};
use anyhow::Context;
use axum::http::StatusCode;
use serde::Deserialize;
use std::{io::SeekFrom, path::PathBuf, sync::Arc, time::{Duration, Instant}};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

/// Depois disso sem um pedaço novo, o envio foi esquecido e só ocupa o disco.
pub const FORGOTTEN: Duration = Duration::from_secs(24 * 3600);

#[derive(Deserialize)]
pub struct NewUpload {
    /// O nome do arquivo no computador; dele saem a extensão e a pista de qual legenda combina.
    pub name: String,
    pub size: u64,
    pub media: Media,
    #[serde(default)]
    pub ids: Option<crate::tmdb::Ids>,
    #[serde(default)]
    pub versions: Vec<Kind>,
    #[serde(default)]
    pub prefer_pc: bool,
}

/// Um envio que já tem lugar no disco.
pub struct Incoming {
    /// Bytes já gravados. A trava também põe os pedaços em fila.
    received: Arc<tokio::sync::Mutex<u64>>,
    seen: Instant,
    /// Chegou tudo, e o servidor está guardando.
    finishing: bool,
}
impl Incoming {
    pub fn new(received: u64) -> Self { Self { received: Arc::new(tokio::sync::Mutex::new(received)), seen: Instant::now(), finishing: false } }
    /// De onde continua, enquanto ninguém mais o usa.
    pub fn resumed_at(&self) -> u64 { self.received.try_lock().map_or(0, |n| *n) }
    /// Um que já chegou inteiro.
    pub fn whole(size: u64) -> Self { Self { finishing: true, ..Self::new(size) } }
}

fn refuse(code: StatusCode, why: impl Into<String>) -> ApiError { ApiError(code, why.into()) }
fn gone() -> ApiError { refuse(StatusCode::NOT_FOUND, "este envio não existe mais") }

impl Queue {
    pub fn upload_part(&self, id: &str) -> PathBuf { self.cfg.data.join("staging").join(format!("{id}.upload")) }

    pub fn add_upload(&self, new: NewUpload) -> Result<Job, ApiError> {
        let bad = |why: &str| refuse(StatusCode::BAD_REQUEST, why);
        let ext = media::video_extension(&new.name).ok_or_else(|| bad("este arquivo não é um vídeo que o servidor aceite"))?;
        if new.size == 0 { return Err(bad("o arquivo está vazio")); }
        let capacity = self.space()?.1;
        if self.room(new.size) > capacity { return Err(bad("o arquivo não cabe no disco do servidor")); }
        let dest = new.media.library_path(&ext);
        if self.library_ready() && self.cfg.library.join(&dest).exists() {
            return Err(refuse(StatusCode::CONFLICT, format!("já existe na biblioteca: {}", dest.display())));
        }
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.values().any(|e| !e.job.status.finished() && e.job.media.library_path("") == new.media.library_path("")) {
            return Err(refuse(StatusCode::CONFLICT, "este título já está a caminho"));
        }
        let mut job = Job::new(new.media, &new.versions, new.prefer_pc)?;
        job.status = Status::Uploading;
        job.total = Some(new.size);
        job.upload = Some(ext);
        job.ids = new.ids;
        job.release = Some(new.name);
        self.insert(&mut jobs, vec![job.clone()])?;
        Ok(job)
    }

    /// Reserva lugar para o envio, se ainda não tem. `Err` com 507 enquanto não couber.
    fn incoming(&self, id: &str) -> Result<(Arc<tokio::sync::Mutex<u64>>, u64), ApiError> {
        let mut jobs = self.jobs.lock().unwrap();
        let size = jobs.get(id).filter(|e| e.job.status == Status::Uploading).and_then(|e| e.job.total).ok_or_else(gone)?;
        if jobs[id].incoming.is_none() {
            if self.room(size) > self.space()?.0 || !self.fits(self.reserved(&jobs, id), size) {
                return Err(refuse(StatusCode::INSUFFICIENT_STORAGE, "esperando espaço no servidor"));
            }
        }
        let e = jobs.get_mut(id).ok_or_else(gone)?;
        let i = e.incoming.get_or_insert_with(|| Incoming::new(0));
        if i.finishing { return Err(refuse(StatusCode::CONFLICT, "o arquivo já chegou inteiro")); }
        i.seen = Instant::now();
        Ok((i.received.clone(), size))
    }

    pub async fn uploaded(&self, id: &str) -> Result<u64, ApiError> {
        let (received, _) = self.incoming(id)?;
        Ok(*received.lock().await)
    }

    /// Guarda um pedaço. `Err` com o total recebido quando ele não é a continuação do que já chegou.
    pub async fn upload(self: &Arc<Self>, id: &str, offset: u64, bytes: &[u8]) -> Result<Result<u64, u64>, ApiError> {
        let (received, size) = self.incoming(id)?;
        let mut received = received.lock().await;
        if offset != *received { return Ok(Err(*received)); }
        let end = offset + bytes.len() as u64;
        if end > size { return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "o arquivo é maior do que o anunciado")); }
        if self.space()?.0 < self.cfg.min_free.saturating_add(bytes.len() as u64) {
            return Err(refuse(StatusCode::INSUFFICIENT_STORAGE, "esperando espaço no servidor"));
        }
        let part = self.upload_part(id);
        let write = async {
            let mut f = tokio::fs::OpenOptions::new().write(true).create(true).truncate(false).open(&part).await?;
            // Corta o resto de um pedaço que tenha ficado pela metade.
            f.set_len(offset).await?;
            f.seek(SeekFrom::Start(offset)).await?;
            f.write_all(bytes).await?;
            f.sync_data().await
        };
        write.await.context("não gravei o pedaço")?;
        *received = end;
        let mut whole = None;
        {
            let mut jobs = self.jobs.lock().unwrap();
            match jobs.get_mut(id).filter(|e| e.job.status == Status::Uploading) {
                Some(e) => {
                    e.job.downloaded = end;
                    if end == size {
                        if let Some(i) = &mut e.incoming { i.finishing = true; }
                        whole = Some(e.job.clone());
                        // Daqui em diante um reinício do servidor termina sozinho.
                        self.save(&jobs)?;
                    }
                }
                // Cancelado durante a gravação.
                None => { let _ = std::fs::remove_file(&part); return Err(gone()); }
            }
        }
        // Em tarefa própria: o computador já pode desligar.
        if let Some(job) = whole { let queue = self.clone(); tokio::spawn(async move { queue.take_in(job).await }); }
        Ok(Ok(end))
    }

    /// Confere e guarda um arquivo que chegou inteiro.
    pub async fn take_in(self: Arc<Self>, job: Job) {
        let part = self.upload_part(&job.id);
        let dest = job.media.library_path(job.upload.as_deref().unwrap_or("mkv"));
        let result = async {
            self.library_mounted().await;
            // O servidor caiu entre guardar o arquivo e anotar que guardou.
            if !part.exists() && std::fs::metadata(self.cfg.library.join(&dest)).is_ok_and(|m| Some(m.len()) == job.total) {
                return self.settle(&job, &dest).await;
            }
            if let Some(base) = self.cfg.converter.as_deref() {
                loop {
                    match self.probe(base, &part).await {
                        Ok(Some(_)) => break,
                        Ok(None) => anyhow::bail!("o arquivo não é um vídeo legível"),
                        // O conversor está fora do ar; o arquivo espera aqui.
                        Err(_) => tokio::time::sleep(self.cfg.retry).await,
                    }
                    if self.get(&job.id).is_none_or(|j| j.status != Status::Uploading) { return Ok(()); }
                }
            }
            if !self.update(&job.id, true, |j| j.status = Status::Processing) { return Ok(()); }
            self.finish(&job, &part, &dest).await
        }.await;
        let _ = tokio::fs::remove_file(&part).await;
        if let Err(e) = result {
            let text = format!("{e:#}");
            tracing::warn!(id = job.id, "envio não entrou: {text}");
            self.update(&job.id, true, |j| { j.status = Status::Failed; j.error = Some(text); });
            self.drop_staged_subtitles(&job.id);
        }
        self.wake_conversions.notify_one();
    }

    pub fn take_in_what_arrived(self: &Arc<Self>) {
        let arrived: Vec<Job> = self.jobs.lock().unwrap().values()
            .filter(|e| e.job.status == Status::Uploading && e.incoming.as_ref().is_some_and(|i| i.finishing)).map(|e| e.job.clone()).collect();
        for job in arrived { tokio::spawn(self.clone().take_in(job)); }
    }

    /// Retoma ao iniciar: volta ao último pedaço inteiro, porque o seguinte pode ter ficado pela metade.
    pub fn resume_upload(&self, id: &str) -> Option<Incoming> {
        let part = self.upload_part(id);
        let whole = std::fs::metadata(&part).ok()?.len() / CHUNK as u64 * CHUNK as u64;
        std::fs::OpenOptions::new().write(true).open(&part).and_then(|f| f.set_len(whole)).ok()?;
        Some(Incoming::new(whole))
    }

    pub fn drop_forgotten_uploads(&self) {
        let forgotten: Vec<String> = self.jobs.lock().unwrap().iter()
            .filter(|(_, e)| e.job.status == Status::Uploading && e.incoming.as_ref().is_some_and(|i| !i.finishing && i.seen.elapsed() > FORGOTTEN))
            .map(|(id, _)| id.clone()).collect();
        for id in forgotten {
            self.update(&id, true, |j| { j.status = Status::Failed; j.error = Some("o envio parou por mais de um dia".into()); });
            let _ = std::fs::remove_file(self.upload_part(&id));
            self.drop_staged_subtitles(&id);
        }
    }
}
