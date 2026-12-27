//! Legendas em arquivo, guardadas ao lado do vídeo com o nome que o Jellyfin associa a ele.
use crate::{ApiError, jobs::{Job, Queue, Status}, library::owns_copies, media::{Audio, Media}, versions::Kind};
use anyhow::{Context, Result};
use axum::http::StatusCode;
use encoding_rs::Encoding;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{Arc, atomic::Ordering}, time::Duration};

const EXTENSIONS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];
/// O Jellyfin varre a biblioteca inteira; várias legendas seguidas pedem uma varredura só.
const SETTLE: Duration = Duration::from_secs(2);

/// O que o nome do arquivo diz da legenda: `Filme.pt-BR.forced.srt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Sidecar {
    /// O que vem depois do nome do vídeo, sem o ponto.
    pub name: String,
    pub language: Option<String>,
    pub forced: bool,
    pub sdh: bool,
}

impl Sidecar {
    fn read(file: &str, stem: &str) -> Option<Self> {
        let name = file.strip_prefix(stem)?.strip_prefix('.')?;
        let (tags, ext) = name.rsplit_once('.').unwrap_or(("", name));
        if !EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) { return None; }
        let has = |any: &[&str]| tags.split('.').any(|t| any.contains(&t.to_ascii_lowercase().as_str()));
        Some(Self {
            language: tags.split('.').find(|t| is_language(t) && !FORCED.contains(t) && !SDH.contains(t)).map(Into::into),
            forced: has(FORCED), sdh: has(SDH), name: name.into(),
        })
    }
}
const FORCED: &[&str] = &["forced", "foreign"];
const SDH: &[&str] = &["sdh", "cc", "hi"];

fn is_language(t: &str) -> bool {
    let letters = |s: &str, n: std::ops::RangeInclusive<usize>| n.contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphabetic());
    t.split_once('-').map_or(letters(t, 2..=3), |(a, b)| letters(a, 2..=3) && letters(b, 2..=4))
}

/// Uma legenda chegando.
#[derive(Deserialize)]
pub struct Tags {
    pub language: String,
    #[serde(default)]
    pub forced: bool,
    #[serde(default)]
    pub sdh: bool,
    /// Extensão do arquivo.
    pub format: String,
}

impl Tags {
    fn name(&self) -> Result<String, ApiError> {
        let format = self.format.to_ascii_lowercase();
        if !is_language(&self.language) { return Err(bad("idioma inválido")); }
        if !EXTENSIONS.contains(&format.as_str()) { return Err(bad("o servidor aceita legendas .srt, .ass, .ssa e .vtt")); }
        let (forced, sdh) = (if self.forced { ".forced" } else { "" }, if self.sdh { ".sdh" } else { "" });
        Ok(format!("{}{forced}{sdh}.{format}", self.language))
    }
}

fn bad(why: &str) -> ApiError { ApiError(StatusCode::BAD_REQUEST, why.into()) }

/// O texto em UTF-8, ou `None` se não é uma legenda.
pub fn text(bytes: &[u8], tags: &Tags) -> Option<String> {
    let encoding = match Encoding::for_bom(bytes) {
        Some((e, _)) => e,
        None if std::str::from_utf8(bytes).is_ok() => encoding_rs::UTF_8,
        // Sem marca nenhuma, o que se usava em cada idioma antes do UTF-8.
        None => match tags.language.split('-').next().unwrap_or_default().to_ascii_lowercase().as_str() {
            "ru" | "rus" | "uk" | "ukr" | "bg" | "bul" | "sr" | "srp" => encoding_rs::WINDOWS_1251,
            "pl" | "pol" | "cs" | "cze" | "ces" | "hu" | "hun" | "ro" | "rum" | "ron" | "hr" | "hrv" | "sk" | "slo" | "slk" | "sl" | "slv" => encoding_rs::WINDOWS_1250,
            "el" | "gre" | "ell" => encoding_rs::WINDOWS_1253,
            "tr" | "tur" => encoding_rs::WINDOWS_1254,
            "he" | "heb" => encoding_rs::WINDOWS_1255,
            "ar" | "ara" => encoding_rs::WINDOWS_1256,
            "ja" | "jpn" => encoding_rs::SHIFT_JIS,
            "ko" | "kor" => encoding_rs::EUC_KR,
            "zh" | "chi" | "zho" => encoding_rs::GB18030,
            _ => encoding_rs::WINDOWS_1252,
        },
    };
    let text = encoding.decode(bytes).0.into_owned();
    let real = match tags.format.to_ascii_lowercase().as_str() {
        "ass" | "ssa" => text.contains("[Events]") && text.contains("Dialogue:"),
        "vtt" => text.starts_with("WEBVTT") && text.contains("-->"),
        _ => text.contains("-->"),
    };
    (real && !text.contains('\0')).then_some(text)
}

/// Um episódio ou filme com os arquivos que podem receber legenda.
#[derive(Serialize)]
pub struct Shelf {
    pub label: String,
    season: Option<u16>,
    episode: Option<u16>,
    pub files: Vec<Edition>,
    /// Com que título e ano outro arquivo entra ao lado destes; o Jellyfin pode mostrar outro nome.
    title: Option<String>,
    year: Option<u16>,
    #[serde(skip)]
    pub media: Media,
}

#[derive(Serialize)]
pub struct Edition {
    pub path: PathBuf,
    pub audio: Option<Audio>,
    /// O que distingue este arquivo dos outros do mesmo título.
    edition: Option<String>,
    subtitles: Vec<Sidecar>,
    /// As versões menores deste arquivo, que levam as mesmas legendas.
    #[serde(skip)]
    copies: Vec<PathBuf>,
    #[serde(skip)]
    pub owns_copies: bool,
}

pub fn stem(video: &Path) -> String { video.file_stem().unwrap_or_default().to_string_lossy().into_owned() }

/// O que sobra do nome depois do que é igual em todos os arquivos do título.
fn edition(media: &Media, file: &Path) -> Option<String> {
    let name = stem(file);
    let rest = match media {
        Media::Movie { .. } => name.strip_prefix(&*file.parent()?.file_name()?.to_string_lossy()),
        Media::Episode { season, episode, .. } => {
            let mark = format!("S{season:02}E{episode:02}");
            name.to_ascii_uppercase().find(&mark).map(|i| &name[i + mark.len()..])
        }
    };
    let rest = rest.unwrap_or(&name).trim_matches([' ', '-', '[', ']', '.', '_']);
    (!rest.is_empty()).then(|| rest.into())
}

pub fn sidecars(names: &[String], video: &Path) -> Vec<Sidecar> {
    let stem = stem(video);
    let mut found: Vec<_> = names.iter().filter_map(|n| Sidecar::read(n, &stem)).collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

pub fn names_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|f| f.file_name().to_string_lossy().into_owned()).collect()
}

/// Grava ao lado do vídeo, no lugar de outra do mesmo idioma e tipo.
fn write_beside(video: &Path, name: &str, text: &str) -> Result<()> {
    use std::io::Write;
    let dir = video.parent().context("destino inválido")?;
    let stem = stem(video);
    let hidden = dir.join(format!(".{}.part", uuid::Uuid::new_v4()));
    let target = dir.join(format!("{stem}.{name}"));
    let written = (|| {
        let mut f = std::fs::File::create(&hidden)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&hidden, &target)
    })();
    if let Err(e) = written { let _ = std::fs::remove_file(&hidden); return Err(e.into()); }
    let same = |s: &Sidecar| s.language.as_ref().map(|l| l.to_ascii_lowercase());
    let new = Sidecar::read(&format!("{stem}.{name}"), &stem).context("nome inválido")?;
    for old in sidecars(&names_in(dir), video) {
        // Só a que tem outro formato; uma com mais alguma coisa no nome não é a mesma.
        let plain = old.name.split('.').count() == name.split('.').count();
        if old.name != name && plain && same(&old) == same(&new) && (old.forced, old.sdh) == (new.forced, new.sdh) {
            std::fs::remove_file(dir.join(format!("{stem}.{}", old.name)))?;
        }
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> { tokio::task::spawn_blocking(f).await? }

impl Queue {
    fn ready(&self) -> Result<(), ApiError> {
        if self.library_ready() { return Ok(()); }
        Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "a biblioteca está fora do ar; tente daqui a pouco".into()))
    }

    /// Os arquivos por trás de um item e as legendas que já têm.
    pub async fn shelves(&self, item: &str) -> Result<Vec<Shelf>, ApiError> {
        self.ready()?;
        let titles = self.editions(item).await?;
        let library = self.cfg.library.clone();
        Ok(blocking(move || {
            let mut dirs: HashMap<PathBuf, Vec<String>> = HashMap::new();
            Ok(titles.into_iter().map(|(media, files)| {
                let several = files.len() > 1;
                let files: Vec<Edition> = files.iter().map(|path| {
                    let dir = path.parent().unwrap_or(Path::new("")).to_path_buf();
                    let names = dirs.entry(dir).or_insert_with_key(|d| names_in(&library.join(d)));
                    let copied = matches!(media, Media::Episode { .. }) || owns_copies(&files, path);
                    Edition {
                        edition: several.then(|| edition(&media, path)).flatten(), subtitles: sidecars(names, path),
                        copies: Kind::ALL.iter().filter(|_| copied).map(|k| media.version_path(path, *k)).filter(|p| library.join(p).exists()).collect(),
                        owns_copies: copied, audio: Audio::of(path), path: path.clone(),
                    }
                }).collect();
                let (season, episode) = match media { Media::Episode { season, episode, .. } => (Some(season), Some(episode)), _ => (None, None) };
                let (title, year) = files.iter().find_map(|f| media.named_like(&f.path)).unzip();
                Shelf { label: media.label(), season, episode, files, title, year: year.flatten(), media }
            }).collect())
        }).await?)
    }

    /// O arquivo pedido, se é mesmo do item, e as cópias dele.
    async fn videos(&self, item: &str, file: &Path) -> Result<Vec<PathBuf>, ApiError> {
        let found = self.shelves(item).await?.into_iter().flat_map(|s| s.files).find(|f| f.path == file);
        let found = found.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "o servidor não achou este vídeo na biblioteca".into()))?;
        Ok(std::iter::once(found.path).chain(found.copies).map(|p| self.cfg.library.join(p)).collect())
    }

    pub async fn add_subtitle(self: &Arc<Self>, item: &str, file: &Path, tags: &Tags, bytes: &[u8]) -> Result<(), ApiError> {
        let name = tags.name()?;
        let text = text(bytes, tags).ok_or_else(|| bad("este arquivo não é uma legenda"))?;
        let videos = self.videos(item, file).await?;
        self.shelve_text(videos, name, text).await?;
        Ok(())
    }

    /// Grava ao lado do primeiro vídeo e dos outros que existirem.
    pub async fn write_subtitle(self: &Arc<Self>, videos: Vec<PathBuf>, tags: &Tags, text: &str) -> Result<()> {
        let name = tags.name().map_err(|e| anyhow::anyhow!(e.1))?;
        self.shelve_text(videos, name, text.into()).await
    }

    async fn shelve_text(self: &Arc<Self>, videos: Vec<PathBuf>, name: String, text: String) -> Result<()> {
        blocking(move || videos.iter().filter(|v| v.exists()).try_for_each(|v| write_beside(v, &name, &text))).await?;
        self.clone().tell_jellyfin();
        Ok(())
    }

    pub async fn remove_subtitle(self: &Arc<Self>, item: &str, file: &Path, name: &str) -> Result<(), ApiError> {
        let videos = self.videos(item, file).await?;
        let name = name.to_string();
        let removed = blocking(move || {
            let mut any = false;
            for v in &videos {
                let Some(dir) = v.parent() else { continue };
                // Só o que a pasta mostra como legenda deste vídeo, nunca um caminho montado pelo pedido.
                if sidecars(&names_in(dir), v).iter().any(|s| s.name == name) {
                    std::fs::remove_file(dir.join(format!("{}.{name}", stem(v))))?;
                    any = true;
                }
            }
            Ok(any)
        }).await?;
        if !removed { return Err(ApiError(StatusCode::NOT_FOUND, "esta legenda não existe mais".into())); }
        self.clone().tell_jellyfin();
        Ok(())
    }

    fn staged(&self, id: &str) -> Vec<(PathBuf, String)> {
        let dir = self.cfg.data.join("staging");
        sidecars(&names_in(&dir), &dir.join(format!("{id}.x"))).into_iter().map(|s| (dir.join(format!("{id}.{}", s.name)), s.name)).collect()
    }

    /// Uma legenda que acompanha uma importação: espera o vídeo e entra junto com ele.
    pub async fn attach_subtitle(self: &Arc<Self>, id: &str, tags: &Tags, bytes: &[u8]) -> Result<(), ApiError> {
        let name = tags.name()?;
        let text = text(bytes, tags).ok_or_else(|| bad("este arquivo não é uma legenda"))?;
        let jobs = self.jobs.lock().unwrap();
        // Com a fila travada, o vídeo não termina de entrar enquanto a legenda é guardada.
        match jobs.get(id).map(|e| e.job.status) {
            None => Err(ApiError(StatusCode::NOT_FOUND, "importação não encontrada".into())),
            Some(s) if s == Status::Processing || s.finished() => Err(ApiError(StatusCode::CONFLICT, "este vídeo já está entrando na biblioteca; adicione a legenda pelo menu dele".into())),
            Some(_) => Ok(write_beside(&self.cfg.data.join("staging").join(format!("{id}.x")), &name, &text)?),
        }
    }

    pub fn drop_staged_subtitles(&self, id: &str) {
        for (path, _) in self.staged(id) { let _ = std::fs::remove_file(path); }
    }

    /// Apaga as que ficaram de importações encerradas.
    pub fn drop_stray_subtitles(&self, waiting: impl Fn(&str) -> bool) {
        let dir = self.cfg.data.join("staging");
        for n in names_in(&dir) {
            let is_subtitle = n.rsplit_once('.').is_some_and(|(_, e)| EXTENSIONS.contains(&e));
            if is_subtitle && !n.split('.').next().is_some_and(&waiting) { let _ = std::fs::remove_file(dir.join(n)); }
        }
    }

    /// Põe as legendas que esperavam o vídeo ao lado dele. Devolve o que deu errado.
    pub async fn shelve_subtitles(&self, job: &Job, dest: &Path) -> Option<String> {
        let (staged, video) = (self.staged(&job.id), self.cfg.library.join(dest));
        if staged.is_empty() { return None; }
        let id = job.id.clone();
        let done = blocking(move || {
            for (path, name) in staged {
                write_beside(&video, &name, &std::fs::read_to_string(&path)?)?;
                let _ = std::fs::remove_file(path);
            }
            Ok(())
        }).await;
        done.err().map(|e| { tracing::warn!(id, "legenda não entrou: {e:#}"); format!("o vídeo entrou, mas a legenda não: {e:#}") })
    }

    /// Uma versão menor que acabou de ficar pronta leva as legendas do original.
    pub async fn copy_subtitles(&self, original: &Path, copy: &Path) -> Result<()> {
        let (original, copy) = (self.cfg.library.join(original), self.cfg.library.join(copy));
        blocking(move || {
            let dir = original.parent().context("sem pasta")?;
            for s in sidecars(&names_in(dir), &original) {
                // Uma que não esteja em UTF-8 foi posta à mão, e fica só no original.
                let Ok(text) = std::fs::read_to_string(dir.join(format!("{}.{}", stem(&original), s.name))) else { continue };
                write_beside(&copy, &s.name, &text)?;
            }
            Ok(())
        }).await
    }

    fn tell_jellyfin(self: Arc<Self>) {
        let mine = self.told.fetch_add(1, Ordering::Relaxed) + 1;
        tokio::spawn(async move {
            tokio::time::sleep(SETTLE).await;
            if self.told.load(Ordering::Relaxed) != mine { return; }
            if let Err(e) = self.jellyfin.refresh().await { tracing::warn!("o Jellyfin não foi avisado das legendas: {e:#}"); }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(language: &str, format: &str) -> Tags { Tags { language: language.into(), forced: false, sdh: false, format: format.into() } }
    const LINE: &str = "1\n00:00:01,000 --> 00:00:02,000\nOlá, ação\n";

    #[test]
    fn old_encodings_become_utf8() {
        let latin = encoding_rs::WINDOWS_1252.encode(LINE).0;
        assert!(std::str::from_utf8(&latin).is_err());
        assert_eq!(text(&latin, &tags("pt-BR", "srt")).unwrap(), LINE);
        assert_eq!(text(LINE.as_bytes(), &tags("pt-BR", "srt")).unwrap(), LINE);
        assert_eq!(text(&[b"\xEF\xBB\xBF", LINE.as_bytes()].concat(), &tags("pt-BR", "srt")).unwrap(), LINE);
        let wide: Vec<u8> = [0xFEFF].into_iter().chain(LINE.encode_utf16()).flat_map(u16::to_le_bytes).collect();
        assert_eq!(text(&wide, &tags("pt-BR", "srt")).unwrap(), LINE);
        let russian = "1\n00:00:01,000 --> 00:00:02,000\nПривет\n";
        assert_eq!(text(&encoding_rs::WINDOWS_1251.encode(russian).0, &tags("ru", "srt")).unwrap(), russian);
        assert_eq!(text(b"PK\x03\x04", &tags("pt-BR", "srt")), None);
        assert_eq!(text(LINE.as_bytes(), &tags("pt-BR", "ass")), None);
    }

    #[test]
    fn names_say_the_language_and_the_kind() {
        let s = |f: &str| Sidecar::read(f, "Filme (2007)").map(|s| (s.language, s.forced, s.sdh));
        assert_eq!(s("Filme (2007).pt-BR.srt"), Some((Some("pt-BR".into()), false, false)));
        assert_eq!(s("Filme (2007).en.forced.sdh.ASS"), Some((Some("en".into()), true, true)));
        assert_eq!(s("Filme (2007).srt"), Some((None, false, false)));
        assert_eq!(s("Filme (2007) - 720p.pt-BR.srt"), None);
        assert_eq!(s("Filme (2007).mkv"), None);
        assert!(tags("../x", "srt").name().is_err() && tags("pt", "exe").name().is_err());
    }

    #[test]
    fn a_new_subtitle_takes_the_place_of_the_same_kind_only() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("F.mkv");
        for (n, t) in [("pt-BR.ass", "velha"), ("pt-BR.forced.srt", "f"), ("en.srt", "en")] { write_beside(&video, n, t).unwrap(); }
        write_beside(&video, "pt-BR.srt", "nova").unwrap();
        let mut now = names_in(dir.path());
        now.sort();
        assert_eq!(now, ["F.en.srt", "F.pt-BR.forced.srt", "F.pt-BR.srt"]);
    }

    #[test]
    fn editions_are_what_tells_the_files_apart() {
        let film = Media::Movie { title: "T".into(), year: Some(2007), audio: None };
        assert_eq!(edition(&film, Path::new("movies/T (2007)/T (2007) - Dublado.mkv")).as_deref(), Some("Dublado"));
        assert_eq!(edition(&film, Path::new("movies/T (2007)/T (2007).mkv")), None);
        let ep = Media::Episode { title: "D".into(), year: None, season: 1, episode: 2, audio: None };
        assert_eq!(edition(&ep, Path::new("series/D/S/D S01E02 - Dublado.mkv")).as_deref(), Some("Dublado"));
    }
}
