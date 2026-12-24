//! Põe, troca ou tira a etiqueta de um vídeo que já está na biblioteca. Ela mora no nome do arquivo,
//! então o vídeo, as cópias dele e as legendas de todos mudam de nome juntos.
use crate::{ApiError, carry::{Carry, Watching}, jobs::Queue, media::{Audio, Media}, subtitles::{names_in, sidecars, stem}, versions::Kind};
use anyhow::Result;
use axum::http::StatusCode;
use serde::Deserialize;
use std::{path::{Path, PathBuf}, sync::Arc, time::Duration};

#[derive(Deserialize)]
pub struct Retag { item: String, files: Vec<PathBuf>, #[serde(default)] audio: Option<Audio> }

/// Duas trocas ao mesmo tempo poderiam querer o mesmo nome.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Quanto quem pediu espera pelo Jellyfin; depois disso, ele termina sozinho.
const WAIT_JELLYFIN: Duration = Duration::from_secs(30);

fn conflict(why: impl Into<String>) -> ApiError { ApiError(StatusCode::CONFLICT, why.into()) }

/// O vídeo e as cópias dele, com o nome velho e o novo.
fn videos(library: &Path, media: &Media, old: &Path, new: &Path, owns_copies: bool) -> Vec<(PathBuf, PathBuf)> {
    let copies = Kind::ALL.iter().filter(|_| owns_copies).map(|k| (media.version_path(old, *k), media.version_path(new, *k)));
    std::iter::once((old.to_path_buf(), new.to_path_buf())).chain(copies).filter(|(a, _)| library.join(a).exists()).collect()
}

/// Os mesmos, inteiros e com as legendas de cada um.
fn moves(library: &Path, videos: &[(PathBuf, PathBuf)]) -> Vec<(PathBuf, PathBuf)> {
    videos.iter().map(|(a, b)| (library.join(a), library.join(b))).flat_map(|(a, b)| {
        let dir = a.parent().unwrap_or(library).to_path_buf();
        let subtitles: Vec<_> = sidecars(&names_in(&dir), &a).into_iter()
            .map(|s| (dir.join(format!("{}.{}", stem(&a), s.name)), dir.join(format!("{}.{}", stem(&b), s.name)))).collect();
        std::iter::once((a, b)).chain(subtitles)
    }).collect()
}

/// Renomeia tudo ou nada: se um falha, os que já mudaram voltam.
fn rename_all(moves: &[(PathBuf, PathBuf)]) -> std::io::Result<()> {
    for (i, (from, to)) in moves.iter().enumerate() {
        if let Err(e) = std::fs::rename(from, to) {
            for (from, to) in moves[..i].iter().rev() {
                if let Err(e) = std::fs::rename(to, from) { tracing::error!("não voltei {} ao nome antigo: {e}", to.display()); }
            }
            return Err(e);
        }
    }
    Ok(())
}

impl Queue {
    /// Devolve quantos vídeos mudaram e o que o item virou no Jellyfin, se já der para saber.
    pub async fn retag(self: &Arc<Self>, req: Retag) -> Result<(usize, Option<String>), ApiError> {
        let _turn = ONE_AT_A_TIME.lock().await;
        let shelves = self.shelves(&req.item).await?;
        let (mut changed, mut plan) = (vec![], vec![]);
        for file in &req.files {
            let shelf = shelves.iter().find(|s| s.files.iter().any(|f| f.path == *file))
                .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "o servidor não achou este vídeo na biblioteca".into()))?;
            if Audio::of(file) == req.audio { continue; }
            if shelf.files.iter().any(|f| f.path != *file && req.audio.is_some() && f.audio == req.audio) {
                return Err(conflict(format!("{} já tem um arquivo com esta etiqueta", shelf.label)));
            }
            if !shelf.media.groups_versions(file) { return Err(conflict("o arquivo precisa começar com o nome da pasta para ter etiqueta")); }
            let new = Audio::retag(file, req.audio);
            if Media::is_copy(&new) { return Err(conflict(format!("com este nome, {} passaria por uma cópia menor", shelf.label))); }
            let owns = shelf.files.iter().any(|f| f.path == *file && f.owns_copies);
            plan.push((shelf.media.clone(), file.clone(), new.clone(), owns));
            changed.push((file.clone(), new));
        }
        if changed.is_empty() { return Ok((0, Some(req.item))); }
        self.free_to_rename(&changed)?;

        let library = self.cfg.library.clone();
        let moved = tokio::task::spawn_blocking(move || plan.iter().flat_map(|(m, old, new, owns)| videos(&library, m, old, new, *owns)).collect::<Vec<_>>())
            .await.map_err(anyhow::Error::from)?;
        let seen_at = Path::new(&self.cfg.jellyfin_library);
        let seen: Vec<_> = moved.iter().map(|(a, b)| (seen_at.join(a), seen_at.join(b))).collect();
        let carry = Carry::gather(&self.jellyfin, &seen).await.map_err(|e| match e.downcast::<Watching>() { Ok(w) => conflict(w.to_string()), Err(e) => e.into() })?;
        let note = self.note_carry(&carry)?;
        if let Err(e) = self.rename_videos(moved).await { let _ = std::fs::remove_file(&note); return Err(e); }
        // Daqui em diante os nomes já mudaram: nada mais pode deixar o Jellyfin sem saber.
        let kept = self.follow_renames(&changed, req.audio);
        tracing::info!(files = changed.len(), audio = ?req.audio, "etiqueta trocada");
        let (queue, item) = (self.clone(), req.item.replace('-', ""));
        let settled = tokio::spawn(async move { queue.finish_carry(&carry, &note).await });
        kept?;
        let became = tokio::time::timeout(WAIT_JELLYFIN, settled).await.ok().and_then(|r| r.ok());
        // Uma série ou temporada continua sendo a mesma.
        let now = became.map(|b| b.into_iter().find(|(old, _)| *old == item).map_or(req.item, |(_, new)| new));
        Ok((changed.len(), now))
    }

    async fn rename_videos(&self, moved: Vec<(PathBuf, PathBuf)>) -> Result<(), ApiError> {
        let library = self.cfg.library.clone();
        let taken = tokio::task::spawn_blocking(move || {
            let all = moves(&library, &moved);
            // Outro vídeo com o mesmo nome e outra extensão dividiria as legendas com este.
            let twin = moved.iter().map(|(_, new)| library.join(new)).find(|new| names_in(new.parent().unwrap_or(&library)).iter()
                .any(|n| crate::media::video_extension(n).is_some() && stem(Path::new(n)) == stem(new)));
            if let Some(t) = twin.or_else(|| all.iter().map(|(_, to)| to).find(|to| to.exists()).cloned()) { return Ok(Some(t)); }
            rename_all(&all).map(|()| None)
        }).await.map_err(anyhow::Error::from)?.map_err(anyhow::Error::from)?;
        if let Some(t) = taken { return Err(conflict(format!("já existe na biblioteca: {}", t.file_name().unwrap_or_default().to_string_lossy()))); }
        Ok(())
    }

    /// Recusa enquanto algo ainda lê o arquivo, ou vai chegar com um dos nomes.
    fn free_to_rename(&self, changed: &[(PathBuf, PathBuf)]) -> Result<(), ApiError> {
        let jobs = self.jobs.lock().unwrap();
        for job in jobs.values().map(|e| &e.job) {
            if job.versions.iter().any(|v| !v.status.finished()) && changed.iter().any(|(old, _)| job.path.as_ref() == Some(old)) {
                return Err(conflict(format!("{} ainda está ganhando uma cópia menor; espere terminar", job.media.label())));
            }
            let arriving = job.media.library_path("x").with_extension("");
            if !job.status.finished() && changed.iter().any(|(old, new)| [old, new].iter().any(|p| p.with_extension("") == arriving)) {
                return Err(conflict(format!("{} ainda está chegando; espere terminar", job.media.label())));
            }
        }
        Ok(())
    }

    /// A lista de importações continua apontando para os arquivos certos.
    fn follow_renames(&self, changed: &[(PathBuf, PathBuf)], tag: Option<Audio>) -> Result<()> {
        let mut jobs = self.jobs.lock().unwrap();
        for entry in jobs.values_mut() {
            let Some((_, new)) = changed.iter().find(|(old, _)| entry.job.path.as_ref() == Some(old)) else { continue };
            entry.job.path = Some(new.clone());
            let (Media::Movie { audio, .. } | Media::Episode { audio, .. }) = &mut entry.job.media;
            *audio = tag;
        }
        self.save(&jobs)
    }
}
