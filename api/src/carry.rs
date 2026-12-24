//! O Jellyfin conhece um vídeo pelo caminho: com outro nome, ele volta como novo, sem progresso,
//! favoritos nem o que foi corrigido à mão. Aqui isso é guardado antes e devolvido depois.
use crate::{jellyfin::Jellyfin, jobs::Queue};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::Arc, time::{Duration, Instant}};

const LOOK_EVERY: Duration = Duration::from_secs(1);
/// Uma varredura já em andamento pode ter passado pela pasta antes da troca.
const ASK_AGAIN: Duration = Duration::from_secs(60);
const GIVE_UP: Duration = Duration::from_secs(3600);

/// De cada usuário, o que ele tem num vídeo.
type Marks = BTreeMap<String, Value>;

#[derive(Default, Serialize, Deserialize)]
pub struct Carry { files: Vec<File>, items: Vec<Item> }

#[derive(Serialize, Deserialize)]
struct File { path: PathBuf, marks: Marks }

/// Um título como aparece no catálogo, que pode juntar vários arquivos.
#[derive(Serialize, Deserialize)]
struct Item { id: String, path: PathBuf, marks: Marks, details: Value, /** Tipo, formato e conteúdo em base64. */ images: Vec<(String, String, String)> }

/// O título e o arquivo dele que estão em `path`.
fn at<'a>(all: &'a [Value], path: &Path) -> Option<(&'a str, &'a str)> {
    all.iter().find_map(|i| {
        let source = i["MediaSources"].as_array()?.iter().find(|s| s["Path"].as_str().is_some_and(|p| Path::new(p) == path))?;
        Some((i["Id"].as_str()?, source["Id"].as_str()?))
    })
}

fn is_marked(data: &Value) -> bool {
    ["PlaybackPositionTicks", "PlayCount"].iter().any(|k| data[k].as_u64().is_some_and(|n| n > 0))
        || ["Played", "IsFavorite", "Likes"].iter().any(|k| data[k] == true) || data["Rating"].is_number()
}

async fn marks(jellyfin: &Jellyfin, users: &[String], id: &str) -> Result<Marks> {
    let mut all = Marks::new();
    for user in users {
        let data = jellyfin.marks(id, user).await?;
        if is_marked(&data) { all.insert(user.clone(), data); }
    }
    Ok(all)
}

impl Carry {
    /// Guarda o que há nos vídeos que vão mudar de nome, com os caminhos que o Jellyfin enxerga.
    pub async fn gather(jellyfin: &Jellyfin, moved: &[(PathBuf, PathBuf)]) -> Result<Self> {
        let (all, users) = (jellyfin.videos().await?, jellyfin.users().await?);
        let mut carry = Carry::default();
        let mut ids = vec![];
        for (old, new) in moved {
            let Some((item, source)) = at(&all, old) else { continue };
            ids.extend([item.to_string(), source.to_string()]);
            carry.files.push(File { path: new.clone(), marks: marks(jellyfin, &users, source).await? });
            if carry.items.iter().any(|i| i.id == item) { continue; }
            let user = users.first().context("o Jellyfin não tem usuários")?;
            let details = jellyfin.details(item, user).await?;
            let mut images = vec![];
            for kind in ["Primary", "Logo", "Thumb"].into_iter().filter(|k| details["ImageTags"][k].is_string()) {
                let (format, bytes) = jellyfin.image(item, kind).await?;
                images.push((kind.into(), format, bytes));
            }
            carry.items.push(Item { id: item.into(), path: new.clone(), marks: marks(jellyfin, &users, item).await?, details, images });
        }
        if jellyfin.playing().await?.iter().any(|p| ids.contains(p)) { bail!(Watching); }
        Ok(carry)
    }

    /// Espera o Jellyfin achar os arquivos com o nome novo e devolve tudo. Dá o que cada título virou.
    async fn give_back(&self, jellyfin: &Jellyfin) -> Result<Vec<(String, String)>> {
        let started = Instant::now();
        let mut asked: Option<Instant> = None;
        let all = loop {
            if started.elapsed() > GIVE_UP { bail!("o Jellyfin não achou os arquivos com o nome novo"); }
            if asked.is_none_or(|t| t.elapsed() > ASK_AGAIN) && jellyfin.refresh().await.is_ok() { asked = Some(Instant::now()); }
            tokio::time::sleep(LOOK_EVERY).await;
            // Enquanto varre, ele ainda pode trocar o que for devolvido pelo que acha na internet.
            if !matches!(jellyfin.scanning().await, Ok(false)) { continue; }
            if let Ok(all) = jellyfin.videos().await && self.files.iter().all(|f| at(&all, &f.path).is_some()) { break all; }
        };
        for f in &self.files {
            let Some((_, source)) = at(&all, &f.path) else { continue };
            for (user, data) in &f.marks { jellyfin.set_marks(source, user, data).await?; }
        }
        let mut became = vec![];
        for i in &self.items {
            let Some((now, _)) = at(&all, &i.path) else { continue };
            became.push((i.id.clone(), now.to_string()));
            if now == i.id { continue; }
            jellyfin.set_details(now, &i.details).await?;
            for (kind, format, bytes) in &i.images { jellyfin.set_image(now, kind, format, bytes).await?; }
            // Outro arquivo pode ter passado a representar o título.
            for (user, data) in &i.marks {
                if !is_marked(&jellyfin.marks(now, user).await?) { jellyfin.set_marks(now, user, data).await?; }
            }
        }
        Ok(became)
    }
}

#[derive(Debug)]
pub struct Watching;
impl std::fmt::Display for Watching {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("alguém está assistindo a este vídeo; tente depois") }
}
impl std::error::Error for Watching {}

impl Queue {
    fn carries(&self) -> PathBuf { self.cfg.data.join("carry") }

    /// Anota no disco, para a troca sobreviver a uma queda do servidor.
    pub fn note_carry(&self, carry: &Carry) -> Result<PathBuf> {
        std::fs::create_dir_all(self.carries())?;
        let file = self.carries().join(format!("{}.json", uuid::Uuid::new_v4()));
        let part = file.with_extension("part");
        std::fs::write(&part, serde_json::to_vec(carry)?)?;
        std::fs::rename(&part, &file)?;
        Ok(file)
    }

    pub async fn finish_carry(&self, carry: &Carry, note: &Path) -> Vec<(String, String)> {
        let done = carry.give_back(&self.jellyfin).await;
        let _ = std::fs::remove_file(note);
        done.unwrap_or_else(|e| { tracing::error!("progresso e edições não voltaram depois da troca de nome: {e:#}"); vec![] })
    }

    /// Termina as devoluções que uma queda interrompeu.
    pub async fn resume_carries(self: Arc<Self>) {
        for f in std::fs::read_dir(self.carries()).into_iter().flatten().flatten().map(|f| f.path()) {
            match std::fs::read(&f).ok().filter(|_| f.extension().is_some_and(|e| e == "json")).and_then(|b| serde_json::from_slice::<Carry>(&b).ok()) {
                Some(carry) => { let q = self.clone(); tokio::spawn(async move { q.finish_carry(&carry, &f).await }); }
                None => { let _ = std::fs::remove_file(f); }
            }
        }
    }
}
