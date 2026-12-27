//! As versões menores que podem acompanhar o original: quais valem a pena e quanto ocupam.
use serde::{Deserialize, Serialize};

const AUDIO_BITRATE: u64 = 160_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "1080p")]
    P1080,
}

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::P720, Kind::P1080];

    /// Nome da versão no Jellyfin, tirado do fim do nome do arquivo.
    pub fn label(self) -> &'static str { match self { Kind::P720 => "720p", Kind::P1080 => "1080p leve" } }

    /// Pasta e biblioteca dos episódios nesta versão: o Jellyfin só junta versões de filmes.
    pub fn series_folder(self) -> &'static str { match self { Kind::P720 => "series-720p", Kind::P1080 => "series-1080p-leve" } }
    pub fn series_library(self) -> &'static str { match self { Kind::P720 => "Séries 720p", Kind::P1080 => "Séries 1080p leve" } }

    pub fn size(self) -> (u32, u32) { match self { Kind::P720 => (1280, 720), Kind::P1080 => (1920, 1080) } }
    pub fn max_bitrate(self) -> u64 { match self { Kind::P720 => 3_000_000, Kind::P1080 => 6_000_000 } }

    /// Por que esta versão não acrescenta nada a este original, se for o caso.
    pub fn pointless(self, src: &Probe) -> Option<&'static str> {
        let above = |(w, h): (u32, u32)| src.width > w + w / 50 || src.height > h + h / 50;
        if src.dolby_vision_only { return Some("o original usa um Dolby Vision que não dá para converter com as cores certas"); }
        match self {
            Kind::P720 => (!above(self.size())).then_some("o original já é 720p ou menor"),
            Kind::P1080 if above(self.size()) => None,
            Kind::P1080 if !above(Kind::P720.size()) => Some("o original é menor que 1080p"),
            // Abaixo disso a economia não paga horas de processador.
            Kind::P1080 => src.bitrate.is_some_and(|b| b < 9_000_000).then_some("o original já é leve"),
        }
    }

    /// O maior tamanho que esta versão pode ter, em bytes.
    pub fn estimate(self, src: &Probe) -> u64 {
        let bitrate = self.max_bitrate() + AUDIO_BITRATE * u64::from(src.audio_tracks);
        (src.duration * bitrate as f64 / 8.0) as u64
    }
}

/// O que o conversor precisa saber de um vídeo.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    /// Quadros por segundo, em média.
    pub fps: f64,
    pub bitrate: Option<u64>,
    pub audio_tracks: u32,
    /// Índices das legendas em texto; as em imagem (PGS, DVD) não cabem num MP4.
    pub text_subtitles: Vec<u32>,
    pub image_subtitles: u32,
    /// Os idiomas das faixas de áudio e das legendas completas, quando o arquivo diz.
    #[serde(default)]
    pub audio_languages: Vec<String>,
    #[serde(default)]
    pub subtitle_languages: Vec<String>,
    pub hdr: bool,
    pub dolby_vision_only: bool,
    pub interlaced: bool,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub pixel_format: String,
    /// Até onde vai a imagem, quando o arquivo diz.
    #[serde(default)]
    pub video_duration: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(width: u32, height: u32, mbps: u64) -> Probe {
        Probe { duration: 7200.0, width, height, bitrate: Some(mbps * 1_000_000), audio_tracks: 1, ..Default::default() }
    }
    fn wanted(p: &Probe) -> Vec<Kind> { Kind::ALL.into_iter().filter(|k| k.pointless(p).is_none()).collect() }

    #[test]
    fn only_versions_smaller_than_the_original() {
        assert_eq!(wanted(&src(3840, 2160, 50)), [Kind::P720, Kind::P1080]);
        assert_eq!(wanted(&src(1920, 800, 25)), [Kind::P720, Kind::P1080], "filme em tela larga");
        assert_eq!(wanted(&src(1920, 1080, 5)), [Kind::P720]);
        assert_eq!(wanted(&src(1440, 1080, 5)), [Kind::P720], "4:3");
        assert_eq!(wanted(&src(1280, 720, 20)), []);
        assert_eq!(wanted(&src(720, 480, 5)), []);
    }

    #[test]
    fn a_two_hour_film_in_720p_takes_under_three_gigabytes() {
        let gb = Kind::P720.estimate(&src(1920, 1080, 10)) as f64 / 1e9;
        assert!((2.7..3.0).contains(&gb), "{gb}");
    }
}
