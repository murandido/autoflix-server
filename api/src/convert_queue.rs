//! Fila das versões menores: só anda quando não há original para baixar, um arquivo por vez.
use crate::{converter::{ConvertRequest, Event, ProbeRequest}, jobs::{Job, NoSpace, Queue}, media::Media, versions::{Kind, Probe}};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

const MAX_CRASHES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionStatus { Pending, WaitingSpace, Converting, Done, Skipped, Failed, Cancelled }

impl VersionStatus {
    pub fn finished(self) -> bool { !matches!(self, Self::Pending | Self::WaitingSpace | Self::Converting) }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Version {
    pub kind: Kind,
    pub status: VersionStatus,
    /// De 0 a 1.
    pub progress: f32,
    /// O maior tamanho possível, conhecido depois que o original chega.
    pub estimate: Option<u64>,
    pub size: Option<u64>,
    /// Motivo de ter pulado ou falhado, ou um aviso.
    pub note: Option<String>,
    #[serde(default)]
    crashes: u8,
    /// Está sendo feita num PC, e não aqui.
    #[serde(default)]
    pub on_pc: bool,
    /// Quantas vezes um PC pegou esta versão sem terminar.
    #[serde(default)]
    pub pc_tries: u8,
    /// Um PC não dá conta desta: fica para o servidor.
    #[serde(default)]
    pub server_only: bool,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub drive: Option<crate::drive::Sending>,
}

impl Version {
    pub fn new(kind: Kind) -> Self {
        Self { kind, status: VersionStatus::Pending, progress: 0.0, estimate: None, size: None, note: None, crashes: 0, on_pc: false, pc_tries: 0, server_only: false, drive: None }
    }
    pub fn restart(&mut self) {
        if !self.status.finished() { self.status = VersionStatus::Pending; self.progress = 0.0; self.on_pc = false; }
    }
    /// Espera por um PC.
    pub fn for_pc(&self) -> bool { !self.server_only && matches!(self.status, VersionStatus::Pending | VersionStatus::WaitingSpace) }
    pub fn fail(&mut self, note: impl Into<String>) { self.end(VersionStatus::Failed, note); }
    pub fn cancel(&mut self) { if !self.status.finished() { self.status = VersionStatus::Cancelled; } }
    fn end(&mut self, status: VersionStatus, note: impl Into<String>) { self.status = status; self.note = Some(note.into()); }
}

/// O conversor não respondeu ou caiu: vale tentar de novo.
#[derive(Debug)]
struct Unavailable;
impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("o conversor não respondeu") }
}
impl std::error::Error for Unavailable {}

enum Step { Plan(Job), Convert(Job, Kind, CancellationToken) }

impl Queue {
    pub async fn run_conversions(self: Arc<Self>) {
        let Some(base) = self.cfg.converter.clone() else { return };
        loop {
            // Sem a biblioteca, medir ou converter falharia por culpa de ninguém.
            self.library_mounted().await;
            let result = match self.next_step() {
                Some(Step::Plan(job)) => self.plan(&base, &job).await,
                Some(Step::Convert(job, kind, cancel)) => self.convert(&base, &job, kind, cancel).await,
                None => { self.wake_conversions.notified().await; continue }
            };
            if let Err(e) = result {
                tracing::warn!("conversões em espera: {e:#}");
                tokio::select! {
                    _ = self.wake_conversions.notified() => {}
                    _ = tokio::time::sleep(self.cfg.retry) => {}
                }
            }
        }
    }

    fn next_step(&self) -> Option<Step> {
        let jobs = self.jobs.lock().unwrap();
        let mut ready: Vec<_> = jobs.values().filter(|e| e.job.path.is_some() && e.job.versions.iter().any(|v| !v.status.finished())).collect();
        ready.sort_by_key(|e| e.job.created_at);
        // Medir é rápido e já mostra o espaço que as versões vão ocupar.
        if let Some(e) = ready.iter().find(|e| e.job.versions.iter().any(|v| !v.status.finished() && v.estimate.is_none())) {
            return Some(Step::Plan(e.job.clone()));
        }
        if jobs.values().any(|e| e.job.status.busy()) { return None; }
        // As prometidas a um PC esperam por ele, mas não para sempre.
        let seen = *self.pc_seen.lock().unwrap();
        ready.into_iter().find_map(|e| {
            let gave_up = seen.map_or(e.waiting_since, |s| s.max(e.waiting_since)).elapsed() > self.cfg.pc_wait;
            let v = e.job.versions.iter().find(|v| !v.status.finished() && !v.on_pc && (!e.job.prefer_pc || v.server_only || gave_up))?;
            Some(Step::Convert(e.job.clone(), v.kind, e.cancel.clone()))
        })
    }

    pub fn update_version(&self, id: &str, kind: Kind, persist: bool, f: impl FnOnce(&mut Version)) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(v) = jobs.get_mut(id).and_then(|e| e.job.versions.iter_mut().find(|v| v.kind == kind && !v.status.finished())) else { return false };
        f(v);
        if persist && let Err(e) = self.save(&jobs) { tracing::error!("não salvei a fila: {e:#}"); }
        true
    }

    /// `Ok(None)`: o conversor respondeu que não consegue ler o arquivo.
    pub async fn probe(&self, base: &str, input: &Path) -> Result<Option<Probe>> {
        let res = self.converter.post(format!("{base}/probe")).timeout(Duration::from_secs(70))
            .json(&ProbeRequest { input: input.into() }).send().await.map_err(|_| Unavailable)?;
        if res.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY { return Ok(None); }
        Ok(Some(res.error_for_status().map_err(|_| Unavailable)?.json().await?))
    }

    async fn plan(&self, base: &str, job: &Job) -> Result<()> {
        let path = job.path.as_deref().context("sem arquivo")?;
        let src = self.probe(base, &self.cfg.library.join(path)).await?;
        if let Some(e) = self.jobs.lock().unwrap().get_mut(&job.id) { e.job.source = src.clone(); e.waiting_since = std::time::Instant::now(); }
        for kind in job.versions.iter().map(|v| v.kind) {
            self.update_version(&job.id, kind, true, |v| {
                let Some(src) = &src else { return v.end(VersionStatus::Failed, "não foi possível ler o vídeo original") };
                match kind.pointless(src) {
                    Some(why) => v.end(VersionStatus::Skipped, why),
                    None if self.cfg.library.join(job.media.version_path(path, kind)).exists() => v.end(VersionStatus::Skipped, "já existe na biblioteca"),
                    None => {
                        v.estimate = Some(kind.estimate(src));
                        // O ajuste de cores do HDR usa um filtro que só o conversor daqui tem.
                        v.server_only |= src.hdr;
                        if src.image_subtitles > 0 { v.note = Some("legendas em imagem ficam só no original".into()); }
                    }
                }
            });
        }
        Ok(())
    }

    async fn convert(&self, base: &str, job: &Job, kind: Kind, cancel: CancellationToken) -> Result<()> {
        let part = self.cfg.data.join("staging").join(format!("{}-{}.part", job.id, kind.series_folder()));
        let work = async {
            self.convert_into(base, job, kind, &part).await?;
            let size = tokio::fs::metadata(&part).await?.len();
            anyhow::Ok(size)
        };
        let made = tokio::select! {
            _ = cancel.cancelled() => { let _ = tokio::fs::remove_file(&part).await; return Ok(()) }
            r = work => r,
        };
        let result = match made {
            Ok(size) if cancel.is_cancelled() => { let _ = size; Ok(()) }
            Ok(size) => self.shelve(job, kind, &part, size).await,
            Err(e) => Err(e),
        };
        let _ = tokio::fs::remove_file(&part).await;
        let Err(e) = result else { return Ok(()) };
        if e.is::<NoSpace>() {
            self.update_version(&job.id, kind, true, |v| { v.status = VersionStatus::WaitingSpace; v.progress = 0.0; });
            return Err(e);
        }
        if e.is::<Unavailable>() {
            // Cair no meio pode ser falta de memória com este arquivo; não insiste para sempre.
            self.update_version(&job.id, kind, true, |v| {
                if v.status == VersionStatus::Converting && v.progress > 0.0 { v.crashes += 1; }
                v.restart();
                if v.crashes >= MAX_CRASHES { v.end(VersionStatus::Failed, "o conversor caiu várias vezes neste arquivo"); }
            });
            return Err(e);
        }
        tracing::warn!(id = job.id, "versão {} falhou: {e:#}", kind.label());
        self.update_version(&job.id, kind, true, |v| v.end(VersionStatus::Failed, format!("{e:#}")));
        Ok(())
    }

    async fn convert_into(&self, base: &str, job: &Job, kind: Kind, part: &Path) -> Result<()> {
        let estimate = job.versions.iter().find(|v| v.kind == kind).and_then(|v| v.estimate).unwrap_or(0);
        if self.room(estimate) > self.space()?.0 { return Err(NoSpace.into()); }
        if !self.fits(self.reserved(&self.jobs.lock().unwrap(), ""), estimate) { return Err(NoSpace.into()); }
        self.update_version(&job.id, kind, true, |v| v.status = VersionStatus::Converting);
        let input = self.cfg.library.join(job.path.as_deref().context("sem arquivo")?);
        if !input.exists() { bail!("o original não está mais na biblioteca"); }
        let res = self.converter.post(format!("{base}/convert")).json(&ConvertRequest { input, output: part.into(), kind })
            .send().await.map_err(|_| Unavailable)?.error_for_status().map_err(|_| Unavailable)?;
        let (mut body, mut pending) = (res.bytes_stream(), Vec::new());
        while let Some(chunk) = body.next().await {
            pending.extend_from_slice(&chunk.map_err(|_| Unavailable)?);
            while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                match serde_json::from_slice(&line)? {
                    Event::Progress(p) => { self.update_version(&job.id, kind, false, |v| v.progress = p); }
                    Event::Done => return Ok(()),
                    Event::Failed(why) => return Err(anyhow!(why)),
                }
            }
            if self.space()?.0 < self.cfg.min_free { return Err(NoSpace.into()); }
        }
        Err(Unavailable.into())
    }

    pub async fn shelve(&self, job: &Job, kind: Kind, part: &Path, size: u64) -> Result<()> {
        let dest: PathBuf = job.media.version_path(job.path.as_deref().context("sem arquivo")?, kind);
        self.place(&job.id, part, &dest).await?;
        let subtitles = self.copy_subtitles(job.path.as_deref().context("sem arquivo")?, &dest).await;
        // O arquivo já está salvo: falhar daqui para a frente só vira aviso.
        let told = async {
            if let (Media::Episode { .. }, Some(original)) = (&job.media, &job.path) { self.identify(&dest, crate::tmdb::Who::SameAs(original.clone())).await; }
            if matches!(job.media, Media::Episode { .. }) { self.jellyfin.ensure_series_library(kind).await?; }
            self.jellyfin.refresh().await
        }.await;
        self.update_version(&job.id, kind, true, |v| {
            if let Err(e) = told { v.note = Some(format!("salvo, mas o Jellyfin não foi avisado: {e:#}")); }
            if let Err(e) = subtitles { v.note = Some(format!("as legendas não foram junto: {e:#}")); }
            v.status = VersionStatus::Done; v.progress = 1.0; v.size = Some(size);
        });
        tracing::info!(id = job.id, path = %dest.display(), "versão {} pronta", kind.label());
        Ok(())
    }
}
