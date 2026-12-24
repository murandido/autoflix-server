//! O que está sendo importado e onde fica na biblioteca, no padrão de nomes do Jellyfin.
use serde::{Deserialize, Serialize};
use crate::versions::Kind;
use std::path::{Path, PathBuf};

const VIDEO_EXTENSIONS: [&str; 8] = ["mkv", "mp4", "m4v", "webm", "avi", "mov", "ts", "m2ts"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Media {
    Movie { title: String, year: Option<u16> },
    Episode { title: String, year: Option<u16>, season: u16, episode: u16 },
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
            Media::Movie { title, year } => with_year(title, *year),
            Media::Episode { title, season, episode, .. } => format!("{} S{season:02}E{episode:02}", clean(title)),
        }
    }

    /// Caminho relativo à raiz da biblioteca.
    pub fn library_path(&self, ext: &str) -> PathBuf {
        match self {
            Media::Movie { title, year } => {
                let name = with_year(title, *year);
                PathBuf::from("movies").join(&name).join(format!("{name}.{ext}"))
            }
            Media::Episode { title, year, season, episode } => PathBuf::from("series")
                .join(with_year(title, *year))
                .join(format!("Season {season:02}"))
                .join(format!("{} S{season:02}E{episode:02}.{ext}", clean(title))),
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
                original.with_file_name(format!("{folder} - {}.mp4", kind.label()))
            }
            Media::Episode { .. } => {
                let inside = original.strip_prefix("series").unwrap_or(original);
                Path::new(kind.series_folder()).join(inside).with_extension("mp4")
            }
        }
    }
}

impl Media {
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
        Kind::ALL.iter().any(|k| path.starts_with(k.series_folder()) || name.ends_with(&format!(" - {}", k.label())))
    }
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
        let m = Media::Movie { title: "Missão: Impossível".into(), year: Some(1996) };
        assert_eq!(m.library_path("mkv").to_str().unwrap(), "movies/Missão Impossível (1996)/Missão Impossível (1996).mkv");
        let e = Media::Episode { title: "Dark".into(), year: None, season: 1, episode: 2 };
        assert_eq!(e.library_path("mp4").to_str().unwrap(), "series/Dark/Season 01/Dark S01E02.mp4");
    }

    #[test]
    fn versions_sit_where_jellyfin_finds_them() {
        let m = Media::Movie { title: "Dr. No".into(), year: None };
        let v = |m: &Media, k| m.version_path(&m.library_path("mkv"), k).to_str().unwrap().to_string();
        assert_eq!(v(&m, Kind::P1080), "movies/Dr. No/Dr. No - 1080p leve.mp4");
        let e = Media::Episode { title: "Dark".into(), year: Some(2017), season: 1, episode: 2 };
        assert_eq!(v(&e, Kind::P720), "series-720p/Dark (2017)/Season 01/Dark S01E02.mp4");
    }

    #[test]
    fn titles_cannot_leave_the_library() {
        let m = Media::Movie { title: "../../etc/passwd".into(), year: None };
        assert_eq!(m.library_path("mkv").components().count(), 3);
        assert!(!m.library_path("mkv").to_str().unwrap().contains("/.."));
        assert!(Media::Movie { title: "../..".into(), year: None }.validate().is_err());
    }

    #[test]
    fn extension_sources_in_order() {
        assert_eq!(pick_extension(Some("attachment; filename=\"a.b.MKV\""), "/x.mp4", None).as_deref(), Some("mkv"));
        assert_eq!(pick_extension(None, "/x.mp4", None).as_deref(), Some("mp4"));
        assert_eq!(pick_extension(None, "/get", Some("video/webm")).as_deref(), Some("webm"));
        assert_eq!(pick_extension(None, "/index.html", Some("text/html")), None);
    }
}
