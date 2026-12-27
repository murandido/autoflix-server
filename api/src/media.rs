//! O que está sendo importado e onde fica na biblioteca, no padrão de nomes do Jellyfin.
use serde::{Deserialize, Serialize};
use crate::versions::Kind;
use std::path::{Path, PathBuf};

const VIDEO_EXTENSIONS: [&str; 8] = ["mkv", "mp4", "m4v", "webm", "avi", "mov", "ts", "m2ts"];

/// O que distingue este arquivo de outro do mesmo título.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Audio { Dubbed, Subtitled, Dual }

impl Audio {
    /// Como vai no nome do arquivo, de onde o Jellyfin tira o nome da versão.
    pub fn label(self) -> &'static str { match self { Audio::Dubbed => "Dublado", Audio::Subtitled => "Legendado", Audio::Dual => "Dual áudio" } }

    /// A etiqueta no nome de um arquivo e o que vem depois dela: "Filme - Dublado 720p" dá `(Dubbed, "720p")`.
    fn read(name: &str) -> Option<(Self, &str)> {
        let end = name.rsplit_once(" - ")?.1;
        [Audio::Dubbed, Audio::Subtitled, Audio::Dual].into_iter().find_map(|a| {
            let rest = end.strip_prefix(a.label())?;
            (rest.is_empty() || rest.starts_with(' ')).then(|| (a, rest.trim_start()))
        })
    }

    pub fn of(file: &Path) -> Option<Self> { Self::read(&file.file_stem()?.to_string_lossy()).map(|(a, _)| a) }

    /// O mesmo arquivo com outra etiqueta, ou sem nenhuma.
    pub fn retag(file: &Path, new: Option<Self>) -> PathBuf {
        let name = file.file_stem().unwrap_or_default().to_string_lossy();
        let (title, rest) = match (Self::read(&name), name.rsplit_once(" - ")) {
            (Some((_, rest)), Some((title, _))) => (title, rest),
            _ => (&*name, ""),
        };
        let end = [new.map_or("", Self::label), rest].join(" ");
        let end = if end.trim().is_empty() { String::new() } else { format!(" - {}", end.trim()) };
        let ext = file.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        file.with_file_name(format!("{title}{end}{ext}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Media {
    Movie {
        title: String, year: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio: Option<Audio>,
    },
    Episode {
        title: String, year: Option<u16>, season: u16, episode: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio: Option<Audio>,
    },
}

impl Media {
    pub fn validate(&self) -> Result<(), String> {
        let (Media::Movie { title, .. } | Media::Episode { title, .. }) = self;
        if clean(title).is_empty() {
            return Err("informe o título".into());
        }
        Ok(())
    }

    /// Como a pessoa reconhece o título.
    pub fn label(&self) -> String {
        match self {
            Media::Movie { title, year, .. } => with_year(title, *year),
            Media::Episode { title, season, episode, .. } => format!("{} S{season:02}E{episode:02}", clean(title)),
        }
    }

    /// Caminho relativo à raiz da biblioteca.
    pub fn library_path(&self, ext: &str) -> PathBuf {
        let (Media::Movie { audio, .. } | Media::Episode { audio, .. }) = self;
        let tag = audio.map(|a| format!(" - {}", a.label())).unwrap_or_default();
        match self {
            Media::Movie { title, year, .. } => {
                let name = with_year(title, *year);
                PathBuf::from("movies").join(&name).join(format!("{name}{tag}.{ext}"))
            }
            Media::Episode { title, year, season, episode, .. } => PathBuf::from("series")
                .join(with_year(title, *year))
                .join(format!("Season {season:02}"))
                .join(format!("{} S{season:02}E{episode:02}{tag}.{ext}", clean(title))),
        }
    }
}

impl Media {
    /// Onde fica uma versão menor do que está em `original`. A de filme fica ao lado, com o nome
    /// que o Jellyfin entende como versão; a de episódio, na biblioteca daquela qualidade.
    pub fn version_path(&self, original: &Path, kind: Kind) -> PathBuf {
        match self {
            Media::Movie { .. } => {
                // O Jellyfin junta como versões os arquivos que começam com o nome da pasta.
                let folder = original.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy();
                // A cópia de um arquivo com etiqueta a leva junto: "Dublado 720p".
                let tag = Audio::of(original).map(|a| format!("{} ", a.label())).unwrap_or_default();
                original.with_file_name(format!("{folder} - {tag}{}.mp4", kind.label()))
            }
            Media::Episode { .. } => {
                let inside = original.strip_prefix("series").unwrap_or(original);
                Path::new(kind.series_folder()).join(inside).with_extension("mp4")
            }
        }
    }
}

impl Media {
    /// O título e o ano com que um arquivo novo cai na mesma pasta que `file` e vira versão dele.
    /// `None` para o que foi guardado com outro padrão de nomes.
    pub fn named_like(&self, file: &Path) -> Option<(String, Option<u16>)> {
        let up = match self { Media::Movie { .. } => 1, Media::Episode { .. } => 2 };
        let folder = file.ancestors().nth(up)?.file_name()?.to_str()?;
        let (title, year) = undated(folder);
        let same = match self {
            Media::Movie { .. } => Media::Movie { title: title.clone(), year, audio: None },
            Media::Episode { season, episode, .. } => Media::Episode { title: title.clone(), year, season: *season, episode: *episode, audio: None },
        }.library_path("x");
        let begins = stem(file).strip_prefix(&stem(&same)).is_some_and(|rest| rest.is_empty() || rest.starts_with(" - "));
        (same.parent() == file.parent() && begins).then_some((title, year))
    }

    /// Se uma cópia de `original` vai aparecer junto dele, e não como outro título.
    pub fn groups_versions(&self, original: &Path) -> bool {
        let Media::Movie { .. } = self else { return true };
        // Solto na raiz da biblioteca, o filme não tem pasta própria.
        let Some(folder) = original.parent().filter(|p| p.components().count() > 1).and_then(Path::file_name) else { return false };
        let (folder, name) = (folder.to_string_lossy(), original.file_stem().unwrap_or_default().to_string_lossy());
        name.strip_prefix(&*folder).is_some_and(|rest| rest.is_empty() || rest.trim_start().starts_with(['-', '[']))
    }

    /// Se o arquivo é uma versão menor feita por este serviço.
    pub fn is_copy(path: &Path) -> bool {
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let tagged = Audio::read(&name).map(|(_, rest)| rest);
        Kind::ALL.iter().any(|k| path.starts_with(k.series_folder()) || name.ends_with(&format!(" - {}", k.label())) || tagged == Some(k.label()))
    }
}

fn stem(file: &Path) -> String { file.file_stem().unwrap_or_default().to_string_lossy().into_owned() }

/// "Dark (2017)" dá o título e o ano.
pub fn undated(folder: &str) -> (String, Option<u16>) {
    let dated = folder.strip_suffix(')').and_then(|f| f.rsplit_once(" (")).and_then(|(t, y)| Some((t.to_string(), Some(y.parse().ok()?))));
    dated.unwrap_or_else(|| (folder.into(), None))
}

fn with_year(title: &str, year: Option<u16>) -> String {
    let title = clean(title);
    year.map_or(title.clone(), |y| format!("{title} ({y})"))
}

/// Tira do título tudo que mudaria de pasta ou que o Drive e outros sistemas recusam.
fn clean(title: &str) -> String {
    let spaced: String = title
        .chars()
        .map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { ' ' } else { c })
        .collect();
    let joined = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let short: String = joined.trim_matches(['.', ' ']).chars().take(100).collect();
    short.trim_end_matches(['.', ' ']).to_string()
}

pub fn video_extension(name: &str) -> Option<String> {
    let ext = name.rsplit_once('.')?.1.trim().to_ascii_lowercase();
    VIDEO_EXTENSIONS.contains(&ext.as_str()).then_some(ext)
}

/// Extensão pelo nome que o servidor sugere, pelo link ou, por último, pelo tipo do conteúdo.
pub fn pick_extension(disposition: Option<&str>, url_path: &str, content_type: Option<&str>) -> Option<String> {
    let suggested = disposition.and_then(|d| {
        d.split(';')
            .filter_map(|p| p.trim().split_once('='))
            .filter(|(k, _)| k.trim().to_ascii_lowercase().starts_with("filename"))
            .find_map(|(_, v)| video_extension(v.trim().trim_matches('"')))
    });
    suggested.or_else(|| video_extension(url_path)).or_else(|| {
        let ext = match content_type?.split(';').next()?.trim() {
            "video/x-matroska" => "mkv",
            "video/mp4" => "mp4",
            "video/webm" => "webm",
            "video/quicktime" => "mov",
            _ => return None,
        };
        Some(ext.into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_jellyfin_layout() {
        let m = Media::Movie { title: "Missão: Impossível".into(), year: Some(1996), audio: None };
        assert_eq!(m.library_path("mkv").to_str().unwrap(), "movies/Missão Impossível (1996)/Missão Impossível (1996).mkv");
        let e = Media::Episode { title: "Dark".into(), year: None, season: 1, episode: 2, audio: None };
        assert_eq!(e.library_path("mp4").to_str().unwrap(), "series/Dark/Season 01/Dark S01E02.mp4");
    }

    #[test]
    fn versions_sit_where_jellyfin_finds_them() {
        let m = Media::Movie { title: "Dr. No".into(), year: None, audio: None };
        let v = |m: &Media, k| m.version_path(&m.library_path("mkv"), k).to_str().unwrap().to_string();
        assert_eq!(v(&m, Kind::P1080), "movies/Dr. No/Dr. No - 1080p leve.mp4");
        let e = Media::Episode { title: "Dark".into(), year: Some(2017), season: 1, episode: 2, audio: None };
        assert_eq!(v(&e, Kind::P720), "series-720p/Dark (2017)/Season 01/Dark S01E02.mp4");
    }

    #[test]
    fn a_tag_comes_and_goes_without_touching_the_rest_of_the_name() {
        let to = |f: &str, a| Audio::retag(Path::new(f), a).to_string_lossy().into_owned();
        assert_eq!(to("m/T (2007)/T (2007).mkv", Some(Audio::Dubbed)), "m/T (2007)/T (2007) - Dublado.mkv");
        assert_eq!(to("T (2007) - Dublado.mkv", Some(Audio::Dual)), "T (2007) - Dual áudio.mkv");
        assert_eq!(to("T (2007) - Dublado.mkv", None), "T (2007).mkv");
        assert_eq!(to("T (2007) - 4K.mkv", Some(Audio::Dubbed)), "T (2007) - 4K - Dublado.mkv");
        assert_eq!(to("T (2007) - 4K - Dublado.mkv", None), "T (2007) - 4K.mkv");
        assert_eq!(to("T (2007) - Dublado Estendido.mkv", Some(Audio::Subtitled)), "T (2007) - Legendado Estendido.mkv");
    }

    #[test]
    fn a_new_file_takes_the_name_of_the_folder_not_of_the_catalogue() {
        let film = Media::Movie { title: "Matrix".into(), year: Some(1999), audio: None };
        let like = |m: &Media, f: &str| m.named_like(Path::new(f));
        assert_eq!(like(&film, "movies/The Matrix (1999)/The Matrix (1999) - Dublado.mkv"), Some(("The Matrix".into(), Some(1999))));
        assert_eq!(like(&film, "movies/Mr. X/Mr. X.mkv"), Some(("Mr. X".into(), None)));
        for odd in ["movies/The Matrix (1999)/matrix.1080p.mkv", "movies/solto.mkv", "movies/Box/The Matrix (1999)/The Matrix (1999).mkv"] { assert_eq!(like(&film, odd), None, "{odd}"); }
        let ep = Media::Episode { title: "Dark".into(), year: None, season: 2, episode: 1, audio: None };
        assert_eq!(like(&ep, "series/Dark (2017)/Season 02/Dark S02E01 - Dual áudio.mkv"), Some(("Dark".into(), Some(2017))));
        assert_eq!(like(&ep, "series/Dark (2017)/S2/Dark S02E01.mkv"), None);
    }

    #[test]
    fn tags_tell_the_files_of_a_title_apart() {
        let film = |audio| Media::Movie { title: "Tropa".into(), year: Some(2007), audio };
        let dubbed = film(Some(Audio::Dubbed)).library_path("mkv");
        assert_eq!(dubbed.to_str().unwrap(), "movies/Tropa (2007)/Tropa (2007) - Dublado.mkv");
        let copy = film(None).version_path(&dubbed, Kind::P1080);
        assert_eq!(copy.to_str().unwrap(), "movies/Tropa (2007)/Tropa (2007) - Dublado 1080p leve.mp4");
        assert!(Media::is_copy(&copy) && !Media::is_copy(&dubbed) && film(None).groups_versions(&dubbed));
        assert_eq!(Audio::of(&copy), Some(Audio::Dubbed));
        let ep = Media::Episode { title: "Dark".into(), year: None, season: 1, episode: 2, audio: Some(Audio::Dual) };
        assert_eq!(ep.library_path("mkv").to_str().unwrap(), "series/Dark/Season 01/Dark S01E02 - Dual áudio.mkv");
        assert_eq!(ep.version_path(&ep.library_path("mkv"), Kind::P720).to_str().unwrap(), "series-720p/Dark/Season 01/Dark S01E02 - Dual áudio.mp4");
        // Só vale como etiqueta a palavra inteira, no fim do nome.
        assert_eq!(Audio::of(Path::new("Filme - Dubladores.mkv")), None);
        assert_eq!(Audio::of(Path::new("Dublado (1999).mkv")), None);
        // As filas salvas antes das etiquetas continuam valendo.
        let old: Media = serde_json::from_str(r#"{"type":"movie","title":"A","year":null}"#).unwrap();
        assert_eq!(old.library_path("mkv").to_str().unwrap(), "movies/A/A.mkv");
    }

    #[test]
    fn titles_cannot_leave_the_library() {
        let m = Media::Movie { title: "../../etc/passwd".into(), year: None, audio: None };
        assert_eq!(m.library_path("mkv").components().count(), 3);
        assert!(!m.library_path("mkv").to_str().unwrap().contains("/.."));
        assert!(Media::Movie { title: "../..".into(), year: None, audio: None }.validate().is_err());
    }

    #[test]
    fn extension_sources_in_order() {
        assert_eq!(pick_extension(Some("attachment; filename=\"a.b.MKV\""), "/x.mp4", None).as_deref(), Some("mkv"));
        assert_eq!(pick_extension(None, "/x.mp4", None).as_deref(), Some("mp4"));
        assert_eq!(pick_extension(None, "/get", Some("video/webm")).as_deref(), Some("webm"));
        assert_eq!(pick_extension(None, "/index.html", Some("text/html")), None);
    }
}
