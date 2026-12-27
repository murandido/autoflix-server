//! Versões menores do que já está na biblioteca: acha os arquivos pelo Jellyfin e os põe na fila.
use crate::{convert_queue::Version, jobs::{Job, Queue, Status}, media::{Audio, Media}, versions::{Kind, Probe}};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::{Component, Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};

/// Quantos arquivos um pedido alcança; uma série maior que isto pode ir por temporada.
const MAX_ITEMS: usize = 1000;

#[derive(Deserialize)]
pub struct Copies { pub item: String, #[serde(default)] pub versions: Vec<Kind>, #[serde(default)] pub prefer_pc: bool }

/// Um original que já está na biblioteca.
struct Title { media: Media, path: PathBuf, size: u64, probe: Probe }

impl Title {
    /// Por que não vale ou não dá para fazer esta versão.
    fn refusal(&self, kind: Kind, library: &Path) -> Option<&'static str> {
        if !self.media.groups_versions(&self.path) { return Some("o arquivo precisa começar com o nome da pasta para o Jellyfin juntar as versões"); }
        if library.join(self.media.version_path(&self.path, kind)).exists() { return Some("já existe na biblioteca"); }
        kind.pointless(&self.probe)
    }
}

impl Queue {
    /// Os originais atrás de um item: o próprio filme ou episódio, ou todos os de uma série ou temporada.
    async fn titles(&self, item: &str) -> Result<Vec<Title>> {
        Ok(self.items_behind(item).await?.iter().flat_map(|i| self.titles_in(i)).collect())
    }

    /// Os arquivos originais de cada título, do maior para o menor.
    pub async fn editions(&self, item: &str) -> Result<Vec<(Media, Vec<PathBuf>)>> {
        Ok(self.items_behind(item).await?.iter().filter_map(|i| Some((media_of(i)?, self.originals(i).into_iter().map(|(p, _)| p).collect()))).filter(|(_, f): &(_, Vec<_>)| !f.is_empty()).collect())
    }

    /// Que título é um arquivo do item, o número dele no TMDB e, num episódio, a série no Jellyfin.
    pub async fn known_as(&self, item: &str, file: &Path) -> Result<Option<(Media, Option<u32>, Option<String>)>> {
        let items = self.items_behind(item).await?;
        let Some(i) = items.iter().find(|i| self.originals(i).iter().any(|(p, _)| p == file)) else { return Ok(None) };
        Ok(media_of(i).map(|media| match media {
            // O número de um episódio é outro, e não o da série.
            Media::Episode { .. } => (media, None, i["SeriesId"].as_str().map(String::from)),
            Media::Movie { .. } => (media, tmdb_of(i), None),
        }))
    }

    async fn items_behind(&self, item: &str) -> Result<Vec<Value>> {
        ensure!(!item.is_empty() && item.chars().all(|c| c.is_ascii_hexdigit() || c == '-'), "item inválido");
        let Some(item) = self.jellyfin.items(&[("ids", item)]).await?.into_iter().next() else { return Ok(vec![]) };
        // De uma série, a temporada e o episódio pedidos; sem eles, tudo.
        let (series, season, episode) = match item["Type"].as_str() {
            Some("Series") => (&item["Id"], None, None),
            Some("Season") => (&item["SeriesId"], Some(&item["IndexNumber"]), None),
            Some("Episode") => (&item["SeriesId"], Some(&item["ParentIndexNumber"]), Some(&item["IndexNumber"])),
            _ => return Ok(vec![item]),
        };
        let Some(series) = series.as_str() else { return Ok(vec![]) };
        let series = self.original_series(series).await?;
        let mut found = self.jellyfin.items(&[("parentId", &series), ("recursive", "true"), ("includeItemTypes", "Episode"),
            ("isMissing", "false"), ("sortBy", "ParentIndexNumber,IndexNumber"), ("limit", &MAX_ITEMS.to_string())]).await?;
        found.retain(|e| season.is_none_or(|n| *n == e["ParentIndexNumber"]) && episode.is_none_or(|n| *n == e["IndexNumber"]));
        Ok(found)
    }

    /// As cópias de uma série formam outra série no Jellyfin, com as mesmas pastas em outra biblioteca.
    /// A partir de qualquer uma, a dos originais.
    async fn original_series(&self, id: &str) -> Result<String> {
        let all = self.jellyfin.items(&[("recursive", "true"), ("includeItemTypes", "Series")]).await?;
        let folder = |s: &Value| Some(Path::new(s["Path"].as_str()?).strip_prefix(&self.cfg.jellyfin_library).ok()?.to_path_buf());
        let copied = all.iter().find(|s| s["Id"] == id).and_then(folder)
            .and_then(|p| Kind::ALL.iter().find_map(|k| p.strip_prefix(k.series_folder()).ok().map(PathBuf::from)));
        let original = copied.and_then(|inside| all.iter().find(|s| folder(s).is_some_and(|p| p == Path::new("series").join(&inside) || p == inside)));
        Ok(original.and_then(|s| s["Id"].as_str()).unwrap_or(id).into())
    }

    /// O maior arquivo sem etiqueta e o de cada etiqueta: são os que têm cópias próprias.
    fn titles_in(&self, item: &Value) -> Vec<Title> {
        let Some(media) = media_of(item) else { return vec![] };
        with_copies(self.originals(item)).into_iter().filter_map(|(path, source)| Some(Title {
            media: media.clone(), size: std::fs::metadata(self.cfg.library.join(&path)).ok()?.len(), path, probe: known(source)?,
        })).collect()
    }

    /// Um item pode já reunir cópias; aqui, só o que não foi feito por este serviço, o maior primeiro.
    fn originals<'a>(&self, item: &'a Value) -> Vec<(PathBuf, &'a Value)> {
        let mut all: Vec<_> = item["MediaSources"].as_array().into_iter().flatten()
            .filter_map(|s| Some((self.inside(s["Path"].as_str()?)?, s)))
            .filter(|(p, _)| !Media::is_copy(p)).collect();
        all.sort_by_key(|(_, s)| std::cmp::Reverse(s["Size"].as_u64()));
        all
    }

    /// O caminho do Jellyfin, relativo à biblioteca. `None` para o que está fora dela.
    fn inside(&self, path: &str) -> Option<PathBuf> {
        let path = Path::new(path).strip_prefix(&self.cfg.jellyfin_library).ok()?;
        if !path.components().all(|c| matches!(c, Component::Normal(_))) { return None; }
        let real = self.cfg.library.join(path).canonicalize().ok()?;
        (real.is_file() && real.starts_with(self.cfg.library.canonicalize().ok()?)).then(|| path.into())
    }

    /// O que as versões ocupariam, pelo que o Jellyfin já sabe dos arquivos.
    pub async fn estimate_copies(&self, item: &str) -> Result<Value> {
        let titles = self.titles(item).await?;
        let wanted = |t: &Title, k: Kind| t.refusal(k, &self.cfg.library).is_none();
        let versions: Vec<Value> = Kind::ALL.iter().filter(|_| !titles.is_empty()).map(|&k| {
            let made: Vec<&Title> = titles.iter().filter(|t| wanted(t, k)).collect();
            match made.is_empty() {
                true => json!({ "kind": k, "skipped": titles[0].refusal(k, &self.cfg.library) }),
                false => json!({ "kind": k, "size": made.iter().map(|t| k.estimate(&t.probe)).sum::<u64>(), "count": made.len(),
                    "duration": made.iter().map(|t| t.probe.duration).sum::<f64>() }),
            }
        }).collect();
        let on = self.cfg.converter.is_some();
        Ok(json!({
            "available": on, "pc": on && titles.iter().any(|t| !t.probe.hdr), "titles": titles.len(),
            "original": titles.iter().map(|t| t.size).sum::<u64>(), "versions": versions,
        }))
    }

    /// Põe na fila o que ainda não foi feito nem pedido. Devolve quantos títulos entraram.
    pub async fn add_copies(&self, req: &Copies) -> Result<usize> {
        let titles = self.titles(&req.item).await?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).context("relógio errado")?.as_millis() as u64;
        let mut jobs = self.jobs.lock().unwrap();
        let mut added = vec![];
        for t in titles {
            let asked = |k: Kind| jobs.values().any(|e| e.job.path.as_ref() == Some(&t.path)
                && e.job.versions.iter().any(|v| v.kind == k && !v.status.finished()));
            let versions: Vec<Version> = Kind::ALL.into_iter()
                .filter(|&k| req.versions.contains(&k) && t.refusal(k, &self.cfg.library).is_none() && !asked(k)).map(Version::new).collect();
            if versions.is_empty() { continue; }
            // A ordem dos episódios vale também na fila.
            let created_at = now + added.len() as u64;
            added.push(Job {
                id: uuid::Uuid::new_v4().to_string(), url: None, upload: None, torrent: None, ids: None, release: None, lookup: None, voice: None, media: t.media, status: Status::Done, downloaded: t.size, total: Some(t.size),
                error: None, path: Some(t.path), created_at, versions, prefer_pc: req.prefer_pc, source: None, drive: None,
            });
        }
        let count = added.len();
        self.insert(&mut jobs, added)?;
        drop(jobs);
        self.wake_conversions.notify_one();
        Ok(count)
    }
}

/// De cada etiqueta, e dos sem etiqueta, só o primeiro: as cópias dos outros teriam o mesmo nome.
fn with_copies<T>(originals: Vec<(PathBuf, T)>) -> Vec<(PathBuf, T)> {
    let mut seen = vec![];
    originals.into_iter().filter(|(p, _)| { let tag = Audio::of(p); !seen.contains(&tag) && { seen.push(tag); true } }).collect()
}

/// Se as cópias deste título são deste arquivo, entre todos os `files`, do maior para o menor.
pub fn owns_copies(files: &[PathBuf], file: &Path) -> bool {
    files.iter().find(|f| Audio::of(f) == Audio::of(file)).is_some_and(|f| f == file)
}

pub fn tmdb_of(item: &Value) -> Option<u32> { item["ProviderIds"]["Tmdb"].as_str()?.parse().ok() }

fn media_of(item: &Value) -> Option<Media> {
    let text = |k: &str| item[k].as_str().map(String::from);
    let number = |k: &str| item[k].as_u64().and_then(|n| u16::try_from(n).ok());
    Some(match item["Type"].as_str()? {
        "Movie" => Media::Movie { title: text("Name")?, year: number("ProductionYear"), audio: None },
        "Episode" => Media::Episode { title: text("SeriesName")?, year: None, season: number("ParentIndexNumber")?, episode: number("IndexNumber")?, audio: None },
        _ => return None,
    })
}

/// O bastante para estimar; a conversão mede o arquivo de novo.
fn known(source: &Value) -> Option<Probe> {
    let streams = source["MediaStreams"].as_array()?;
    let video = streams.iter().find(|s| s["Type"] == "Video")?;
    let size = |k: &str| video[k].as_u64().and_then(|n| u32::try_from(n).ok());
    Some(Probe {
        duration: source["RunTimeTicks"].as_u64().filter(|t| *t > 0)? as f64 / 1e7,
        width: size("Width")?, height: size("Height")?, bitrate: source["Bitrate"].as_u64(),
        audio_tracks: streams.iter().filter(|s| s["Type"] == "Audio").count() as u32,
        hdr: video["VideoRange"] == "HDR", ..Default::default()
    })
}
