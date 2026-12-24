//! Conversão emprestada: um PC com o app aberto pega uma versão da fila, converte e devolve o arquivo.
//! O servidor continua dono da fila; um PC que some só devolve a tarefa.
use crate::{ApiError, convert_queue::VersionStatus, jobs::{Queue, Status}, versions::{Kind, Probe}};
use anyhow::{Context, Result};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::{io::SeekFrom, path::PathBuf, sync::Arc, time::Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

/// Tamanho dos pedaços do envio; cabe com folga no limite de proxies comuns.
pub const CHUNK: usize = 8 << 20;
/// Um PC que pega a mesma tarefa tantas vezes sem terminar não vai conseguir.
const MAX_TRIES: u8 = 3;

pub struct Loan {
    job: String,
    kind: Kind,
    pc: String,
    seen: Instant,
    part: PathBuf,
    /// O original, para o PC ler.
    original: PathBuf,
    source: Probe,
    limit: u64,
    /// O PC terminou de enviar e o servidor está conferindo: não vence mais.
    finishing: bool,
    /// Bytes já recebidos. A trava também põe os envios em fila.
    received: Arc<tokio::sync::Mutex<u64>>,
}

/// O que o PC recebe para trabalhar.
#[derive(Debug, Serialize)]
pub struct Task {
    pub loan: String,
    pub job: String,
    pub kind: Kind,
    pub title: String,
    pub source: Probe,
    pub width: u32,
    pub height: u32,
    pub max_bitrate: u64,
    /// O envio não pode passar disto.
    pub max_size: u64,
    pub chunk: usize,
    /// Sem sinal por este tempo, em segundos, a tarefa volta para a fila.
    pub expires_after: u64,
}

#[derive(Deserialize)]
pub struct Claim { pub pc: String }
#[derive(Deserialize)]
pub struct Beat { pub progress: f32 }
#[derive(Deserialize)]
pub struct Finish { pub size: u64 }
#[derive(Default, Deserialize)]
pub struct Return { #[serde(default)] pub failed: bool }

fn gone() -> ApiError { ApiError(StatusCode::NOT_FOUND, "esta tarefa não é mais deste PC".into()) }
fn refuse(code: StatusCode, why: impl Into<String>) -> ApiError { ApiError(code, why.into()) }

impl Queue {
    /// Entrega a versão mais antiga que espera por um PC.
    pub fn claim(&self, pc: String) -> Result<Option<Task>> {
        self.saw_pc();
        // O mesmo PC de volta: o app reabriu, e o que ele fazia antes se perdeu.
        let stale: Vec<String> = self.loans.lock().unwrap().iter().filter(|(_, l)| l.pc == pc && !l.finishing).map(|(t, _)| t.clone()).collect();
        for token in stale { self.give_back(&token, false, true); }

        if !self.library_ready() { return Ok(None); }
        let free = self.space()?.0;
        let mut jobs = self.jobs.lock().unwrap();
        let reserved = self.reserved(&jobs, "");
        let mut waiting: Vec<_> = jobs.values_mut().filter(|e| e.job.status == Status::Done && e.job.prefer_pc).collect();
        waiting.sort_by_key(|e| e.job.created_at);
        let mut task = None;
        for e in waiting {
            let (Some(source), Some(path)) = (e.job.source.clone(), e.job.path.clone()) else { continue };
            let Some(v) = e.job.versions.iter_mut().find(|v| v.for_pc()) else { continue };
            let Some(estimate) = v.estimate else { continue };
            // O teto de taxa é uma média; trechos curtos passam um pouco dele.
            let limit = estimate + estimate / 5 + CHUNK as u64;
            if self.room(limit) > free || !self.fits(reserved, estimate) { v.status = VersionStatus::WaitingSpace; continue; }
            v.status = VersionStatus::Converting;
            v.on_pc = true;
            v.pc_tries += 1;
            let (token, kind) = (uuid::Uuid::new_v4().to_string(), v.kind);
            let (width, height) = kind.size();
            self.loans.lock().unwrap().insert(token.clone(), Loan {
                job: e.job.id.clone(), kind, pc, seen: Instant::now(), source: source.clone(), limit, finishing: false,
                part: self.cfg.data.join("staging").join(format!("pc-{token}.part")),
                original: self.cfg.library.join(path), received: Default::default(),
            });
            task = Some(Task {
                loan: token, job: e.job.id.clone(), kind, title: e.job.media.label(), source, width, height,
                max_bitrate: kind.max_bitrate(), max_size: limit, chunk: CHUNK, expires_after: self.cfg.loan_ttl.as_secs(),
            });
            break;
        }
        if task.is_some() { self.save(&jobs)?; }
        Ok(task)
    }

    fn saw_pc(&self) { *self.pc_seen.lock().unwrap() = Some(Instant::now()); }

    /// Usa um empréstimo ainda válido e renova o prazo dele.
    fn with_loan<T>(&self, token: &str, f: impl FnOnce(&mut Loan) -> T) -> Result<T, ApiError> {
        let mine = {
            let mut loans = self.loans.lock().unwrap();
            loans.get_mut(token).filter(|l| !l.finishing).map(|l| (l.job.clone(), l.kind))
        };
        let (job, kind) = mine.ok_or_else(gone)?;
        // Cancelada enquanto o PC trabalhava.
        if !self.update_version(&job, kind, false, |_| {}) { self.forget(token); return Err(gone()); }
        self.saw_pc();
        let mut loans = self.loans.lock().unwrap();
        let loan = loans.get_mut(token).filter(|l| !l.finishing).ok_or_else(gone)?;
        loan.seen = Instant::now();
        Ok(f(loan))
    }

    /// Só o original desta tarefa, e só enquanto ela vale.
    pub fn loan_original(&self, token: &str) -> Result<PathBuf, ApiError> { self.with_loan(token, |l| l.original.clone()) }

    pub fn beat(&self, token: &str, progress: f32) -> Result<(), ApiError> {
        let (job, kind) = self.with_loan(token, |l| (l.job.clone(), l.kind))?;
        self.update_version(&job, kind, false, |v| v.progress = if progress.is_finite() { progress.clamp(0.0, 1.0) } else { 0.0 });
        Ok(())
    }

    pub async fn received(&self, token: &str) -> Result<u64, ApiError> {
        let received = self.with_loan(token, |l| l.received.clone())?;
        Ok(*received.lock().await)
    }

    /// Guarda um pedaço. `Err` com o total recebido quando ele não é a continuação do que já chegou.
    pub async fn receive(&self, token: &str, offset: u64, bytes: &[u8]) -> Result<Result<u64, u64>, ApiError> {
        let (received, part, limit) = self.with_loan(token, |l| (l.received.clone(), l.part.clone(), l.limit))?;
        let mut received = received.lock().await;
        if offset != *received { return Ok(Err(*received)); }
        let end = offset + bytes.len() as u64;
        if end > limit { return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "a versão pronta é maior do que o previsto")); }
        if self.space()?.0 < self.cfg.min_free.saturating_add(bytes.len() as u64) {
            return Err(refuse(StatusCode::INSUFFICIENT_STORAGE, "sem espaço livre suficiente"));
        }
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
        // Devolvida ou vencida durante a gravação: o arquivo já não serve.
        if self.with_loan(token, |_| ()).is_err() { let _ = tokio::fs::remove_file(&part).await; return Err(gone()); }
        Ok(Ok(end))
    }

    /// Confere o arquivo inteiro e o põe na biblioteca. Se não servir, o servidor faz a versão.
    pub async fn finish_loan(self: &Arc<Self>, token: &str, size: u64) -> Result<(), ApiError> {
        let received = self.with_loan(token, |l| l.received.clone())?;
        if *received.lock().await != size { return Err(refuse(StatusCode::CONFLICT, "faltam pedaços do arquivo")); }
        let (job, kind, part, source) = self.with_loan(token, |l| { l.finishing = true; (l.job.clone(), l.kind, l.part.clone(), l.source.clone()) })?;
        // Em tarefa própria: o PC desistir da resposta não pode deixar o arquivo no meio do caminho.
        let (queue, token) = (self.clone(), token.to_string());
        tokio::spawn(async move {
            let checked = match queue.cfg.converter.as_deref() {
                Some(base) => queue.probe(base, &part).await,
                None => Ok(None),
            };
            let checked = match checked {
                Ok(made) => made.map_or(Err("não é um vídeo legível"), |m| fits(&m, &source, kind)),
                Err(_) => {
                    // O conversor está fora do ar: o PC tenta de novo daqui a pouco.
                    if let Some(l) = queue.loans.lock().unwrap().get_mut(&token) { l.finishing = false; l.seen = Instant::now(); }
                    return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "não consegui conferir o arquivo agora"));
                }
            };
            if let Err(why) = checked {
                tracing::warn!(id = job, "versão {} feita no PC recusada: {why}", kind.label());
                queue.give_back(&token, true, false);
                return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, why));
            }
            let current = queue.get(&job).filter(|j| j.versions.iter().any(|v| v.kind == kind && !v.status.finished()));
            let Some(current) = current else { queue.forget(&token); return Err(gone()) };
            let shelved = queue.shelve(&current, kind, &part, size).await;
            queue.forget(&token);
            shelved.map_err(|e| {
                let why = format!("{e:#}");
                queue.update_version(&job, kind, true, |v| v.fail(why.clone()));
                refuse(StatusCode::CONFLICT, why)
            })
        }).await.context("a conferência parou")?
    }

    /// Devolve a tarefa à fila. `failed`: este PC não dá conta, então fica para o servidor.
    pub fn give_back(&self, token: &str, failed: bool, counts: bool) -> bool {
        let Some((job, kind)) = self.forget(token) else { return false };
        self.update_version(&job, kind, true, |v| {
            v.restart();
            if !counts { v.pc_tries = v.pc_tries.saturating_sub(1); }
            v.server_only |= failed || v.pc_tries >= MAX_TRIES;
        });
        if let Some(e) = self.jobs.lock().unwrap().get_mut(&job) { e.waiting_since = Instant::now(); }
        self.wake_conversions.notify_one();
        true
    }

    fn forget(&self, token: &str) -> Option<(String, Kind)> {
        let loan = self.loans.lock().unwrap().remove(token)?;
        let _ = std::fs::remove_file(&loan.part);
        Some((loan.job, loan.kind))
    }

    /// Recolhe as tarefas de PCs que sumiram e acorda a fila, que pode ter esperado o bastante.
    pub async fn watch_loans(self: Arc<Self>) {
        loop {
            tokio::time::sleep((self.cfg.loan_ttl / 8).max(std::time::Duration::from_millis(5))).await;
            let lost: Vec<String> = self.loans.lock().unwrap().iter()
                .filter(|(_, l)| !l.finishing && l.seen.elapsed() > self.cfg.loan_ttl).map(|(t, _)| t.clone()).collect();
            for token in lost {
                tracing::info!("um PC sumiu no meio de uma conversão; ela voltou para a fila");
                self.give_back(&token, false, true);
            }
            self.drop_forgotten_uploads();
            self.wake_conversions.notify_one();
        }
    }
}

/// O que vem de um PC só entra se for mesmo a versão pedida, no formato que toca em todo lugar.
fn fits(made: &Probe, src: &Probe, kind: Kind) -> Result<(), &'static str> {
    let (w, h) = kind.size();
    let length = made.video_duration.unwrap_or(0.0);
    if made.codec != "h264" || made.pixel_format != "yuv420p" { return Err("o formato do vídeo não é o combinado"); }
    if made.width > w || made.height > h { return Err("a resolução é maior que a pedida"); }
    if length < src.duration * 0.95 || length > src.duration * 1.05 { return Err("a duração não bate com a do original"); }
    if made.audio_tracks != src.audio_tracks { return Err("faltam faixas de áudio"); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_version_asked_for_gets_in() {
        let src = Probe { duration: 100.0, width: 1920, height: 1080, audio_tracks: 2, ..Default::default() };
        let good = Probe { duration: 100.0, video_duration: Some(99.0), width: 1280, height: 720, audio_tracks: 2, codec: "h264".into(), pixel_format: "yuv420p".into(), ..Default::default() };
        assert!(fits(&good, &src, Kind::P720).is_ok());
        for bad in [
            Probe { codec: "hevc".into(), ..good.clone() }, Probe { pixel_format: "yuv420p10le".into(), ..good.clone() },
            Probe { height: 1080, ..good.clone() }, Probe { video_duration: Some(50.0), ..good.clone() },
            Probe { video_duration: None, ..good.clone() }, Probe { audio_tracks: 1, ..good.clone() },
        ] { assert!(fits(&bad, &src, Kind::P720).is_err(), "{bad:?}"); }
    }
}
