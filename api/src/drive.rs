//! O que já está na biblioteca, mas ainda não chegou ao Google Drive. Quem escreve o relato é o
//! `drive.sh`, do lado de fora da montagem.
use crate::{convert_queue::VersionStatus, jobs::{Job, Queue, Status}};
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeSet, HashMap}, path::{Path, PathBuf}, time::Duration};

/// O relato sai de poucos em poucos segundos; um velho é de um rclone que parou.
const STALE: Duration = Duration::from_secs(60);
/// Um filme sobe em minutos. Tanto tempo assim é sinal de que o Google não está aceitando.
const STUCK: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Deserialize)]
struct Report { queue: Waiting, #[serde(default)] stats: Stats }
#[derive(Deserialize)]
struct Waiting { #[serde(default)] queue: Option<Vec<Item>> }
#[derive(Deserialize)]
struct Item { name: PathBuf }
#[derive(Default, Deserialize)]
struct Stats { #[serde(default)] transferring: Vec<Transfer> }
#[derive(Deserialize)]
struct Transfer { name: PathBuf, #[serde(default)] bytes: u64, #[serde(default)] size: u64 }

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Sending {
    /// De 0 a 1; `None` enquanto espera a vez.
    progress: Option<f64>,
    stuck: bool,
}

#[derive(Serialize)]
pub struct Summary { waiting: usize, /** Os títulos que não conseguem subir. */ stuck: BTreeSet<String> }

impl Queue {
    /// Por arquivo, a partir da biblioteca. Vazio se ela não vem do Drive ou se não há relato.
    async fn sending(&self) -> HashMap<PathBuf, Sending> {
        let Some(report) = self.report().await else { return HashMap::new() };
        let mut all = HashMap::new();
        for Item { name } in report.queue.queue.unwrap_or_default() {
            let since = tokio::fs::metadata(self.cfg.library.join(&name)).await.and_then(|m| m.modified()).ok();
            let progress = report.stats.transferring.iter().find(|t| t.name == name && t.size > 0).map(|t| (t.bytes as f64 / t.size as f64).min(1.0));
            let stuck = since.and_then(|t| t.elapsed().ok()).is_some_and(|age| age > STUCK);
            all.insert(name, Sending { progress, stuck });
        }
        all
    }

    async fn report(&self) -> Option<Report> {
        if !self.cfg.library_is_mount { return None; }
        let file = self.cfg.library.parent()?.join("enviando.json");
        let age = tokio::fs::metadata(&file).await.ok()?.modified().ok()?.elapsed().unwrap_or_default();
        if age > STALE { return None; }
        let text = tokio::fs::read(&file).await.ok()?;
        serde_json::from_slice(&text).inspect_err(|e| tracing::warn!("relato do rclone ilegível: {e}")).ok()
    }

    pub async fn waiting_for_drive(&self) -> Summary {
        let all = self.sending().await;
        let title = |file: &Path| file.components().nth(1).map(|c| c.as_os_str().to_string_lossy().into_owned());
        Summary { waiting: all.len(), stuck: all.iter().filter(|(_, s)| s.stuck).filter_map(|(f, _)| title(f)).collect() }
    }

    /// Diz, em cada importação pronta, o que falta chegar ao Drive.
    pub async fn with_drive(&self, mut jobs: Vec<Job>) -> Vec<Job> {
        let all = self.sending().await;
        if all.is_empty() { return jobs; }
        for job in &mut jobs {
            let Some(path) = job.path.clone().filter(|_| job.status == Status::Done) else { continue };
            job.drive = all.get(&path).cloned();
            for v in job.versions.iter_mut().filter(|v| v.status == VersionStatus::Done) {
                v.drive = all.get(&job.media.version_path(&path, v.kind)).cloned();
            }
        }
        jobs
    }
}
