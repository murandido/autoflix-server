//! O que o nome de um lançamento diz: de que série, quais episódios, com que áudio e em que qualidade.
//! Aqui ninguém confere a escolha antes de baixar; na dúvida, a resposta é não.
use crate::{media::Audio, torrents::plain};
use serde::{Deserialize, Serialize};

/// O áudio que se quer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Voice { /** Dublado, ou com os dois. */ Portuguese, /** O de origem, com legenda. */ Original }

/// Um episódio e todos os jeitos de chamá-lo.
#[derive(Clone, Debug, Default)]
pub struct Target {
    pub names: Vec<String>,
    /// O ano da série e o do episódio: os dois aparecem depois do título.
    pub years: Vec<u16>,
    pub season: u16,
    pub episode: u16,
    pub anime: bool,
    /// Num anime, onde ele cai nas temporadas como foram lançadas.
    pub aired: Option<Aired>,
    /// A numeração do TMDB, nos sites, é a de outro episódio.
    pub shadowed: bool,
    /// O episódio numa contagem só, desde o começo da série.
    pub running: Option<u16>,
}

/// Uma temporada lançada, com o nome e o número dela, e o episódio contado nela.
#[derive(Clone, Debug, Default)]
pub struct Aired { pub names: Vec<String>, pub season: Option<u16>, pub episode: u16, /** Contado desde o começo desta parte. */ pub within: u16 }

/// Os episódios que um nome diz ter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Numbers { pub seasons: Option<(u16, u16)>, /** `None` para a temporada inteira. */ pub episodes: Option<(u16, u16)> }

fn split(text: &str) -> Vec<String> { plain(text).split(' ').filter(|w| !w.is_empty()).map(|w| unrevised(w).into()).collect() }
/// "05v2" é o episódio 5, corrigido.
fn unrevised(w: &str) -> &str {
    match w.rsplit_once('v') { Some((n, v)) if v.len() == 1 && v.as_bytes()[0].is_ascii_digit() && n.ends_with(|c: char| c.is_ascii_digit()) => n, _ => w }
}
fn digits(w: &str, longest: usize) -> Option<u16> { (!w.is_empty() && w.len() <= longest && w.bytes().all(|b| b.is_ascii_digit())).then(|| w.parse().ok()).flatten() }

/// "s01e02e03" dá a temporada 1 e os episódios 2 a 3; "1x02" também vale.
fn marked(w: &str) -> Option<Numbers> {
    if let Some((s, e)) = w.split_once('x') {
        let (s, e) = (digits(s, 2)?, digits(e, 3)?);
        return Some(Numbers { seasons: Some((s, s)), episodes: Some((e, e)) });
    }
    let rest = w.strip_prefix('s')?;
    let Some((s, e)) = rest.split_once('e') else { let s = digits(rest, 2)?; return Some(Numbers { seasons: Some((s, s)), episodes: None }) };
    let s = digits(s, 2)?;
    let mut all = e.split('e').map(|n| digits(n, 4));
    let first = all.next()??;
    Some(Numbers { seasons: Some((s, s)), episodes: Some((first, all.next_back().flatten().unwrap_or(first).max(first))) })
}

/// "e05", "ep05" ou "episodio 5".
fn episode_word(words: &[String]) -> Option<u16> {
    let w = words.first()?;
    if ["episodio", "episode", "ep"].contains(&w.as_str()) { return digits(words.get(1)?, 3); }
    digits(w.strip_prefix("ep").or(w.strip_prefix('e'))?, 4)
}

/// Os números no começo de `words`. Só um anime pode trazer o episódio solto, como em "Frieren - 05".
fn numbers(words: &[String], anime: bool) -> Option<Numbers> {
    let w = words.first()?.as_str();
    let next = words.get(1).map(String::as_str).unwrap_or_default();
    // "1a temporada", "temporada 1", "season 1".
    let ordinal = |w: &str| digits(w.trim_end_matches(['a', 'ª', 'º', 'o']), 2);
    let (mut n, used) = if let Some(n) = marked(w) { (n, 1) }
        else if ["temporada", "season"].contains(&next) && let Some(s) = ordinal(w) { (Numbers { seasons: Some((s, s)), episodes: None }, 2) }
        else if ["temporada", "season", "temp"].contains(&w) && let Some(s) = digits(next, 2) { (Numbers { seasons: Some((s, s)), episodes: None }, 2) }
        else if let Some(e) = episode_word(words) { return Some(Numbers { seasons: None, episodes: Some((e, e)) }) }
        else if anime && let Some(e) = digits(w, 4) { return Some(Numbers { seasons: None, episodes: Some((e, e)) }) }
        else { return None };
    let rest = &words[used..];
    let Some((first, _)) = n.episodes else {
        // "S01-S03", "S01 E05" e, nos animes, "S2 - 05".
        if let Some(Numbers { seasons: Some((to, _)), episodes: None }) = rest.first().and_then(|w| marked(w)) { n.seasons = n.seasons.map(|(s, _)| (s, to.max(s))); }
        else if let Some(e) = episode_word(rest).or_else(|| rest.first().filter(|_| anime).and_then(|w| digits(w, 3))) { n.episodes = Some((e, e)); }
        return Some(n);
    };
    // "S01E01-E03" e "S01E01-03". O ano e a resolução não têm dois dígitos.
    let to = rest.first().and_then(|w| digits(w.strip_prefix('e').unwrap_or(w), 2)).filter(|to| *to > first);
    if let (Some(to), Some((a, b))) = (to, n.episodes) { n.episodes = Some((a, b.max(to))); }
    Some(n)
}

impl Numbers {
    fn has(&self, season: Option<u16>, episode: u16) -> bool {
        let season = match (self.seasons, season) { (Some((a, b)), Some(s)) => (a..=b).contains(&s), (None, None) => true, _ => false };
        season && self.episodes.is_none_or(|(a, b)| (a..=b).contains(&episode))
    }
    pub fn whole(&self) -> bool { self.episodes.is_none() }
}

/// O que vem depois do título, se o lançamento é mesmo dele: "Dark" não abre "Dark Matter S01".
fn after(release: &[String], name: &str, years: &[u16], anime: bool) -> Option<Numbers> {
    let name = split(name);
    if name.is_empty() || !release.starts_with(&name) { return None; }
    let mut rest = &release[name.len()..];
    if let Some(y) = rest.first().and_then(|w| digits(w, 4)).filter(|y| (1930..2100).contains(y)) {
        // Outra série com o mesmo nome.
        if !years.iter().any(|mine| mine.abs_diff(y) <= 1) { return None; }
        rest = &rest[1..];
    }
    numbers(rest, anime)
}

/// Sem as etiquetas de grupo do começo.
fn untagged(mut title: &str) -> &str {
    title = title.trim_start();
    while let Some((_, rest)) = title.strip_prefix('[').and_then(|t| t.split_once(']')) { title = rest.trim_start(); }
    title
}

impl Target {
    /// Os episódios que o lançamento diz ter, se este está entre eles.
    pub fn found_in(&self, release: &str) -> Option<Numbers> {
        let words = split(untagged(release));
        if let Some(a) = &self.aired {
            // O nome da temporada lançada já diz qual é: "Frieren 2nd Season - 05".
            let mut own = a.names.iter().filter(|n| self.names.iter().all(|m| plain(m) != plain(n)));
            if let Some(n) = own.find_map(|n| after(&words, n, &self.years, true)) && (n.has(n.seasons.and(a.season), a.within) || n.has(n.seasons.and(a.season), a.episode)) { return Some(n); }
            if a.season.is_some() && let Some(n) = self.names.iter().find_map(|m| after(&words, m, &self.years, true)) && n.has(a.season, a.episode) { return Some(n); }
        }
        let n = self.names.iter().find_map(|m| after(&words, m, &self.years, self.anime))?;
        let running = self.anime && n.seasons.is_none() && self.running.is_some_and(|r| n.has(None, r));
        (running || !self.shadowed && n.has(Some(self.season), self.episode)).then_some(n)
    }

    /// Se um vídeo de dentro do lançamento é este episódio.
    pub fn is_file(&self, file: &str, of: &Numbers, alone: bool) -> bool {
        let name = file.rsplit('/').next().unwrap_or_default();
        let name = name.rsplit_once('.').map_or(name, |(n, _)| n);
        let words = split(untagged(name));
        if words.iter().any(|w| ["sample", "trailer", "extras", "ncop", "nced"].contains(&w.as_str())) { return false; }
        if self.found_in(name).is_some_and(|n| !n.whole()) { return true; }
        // Sem o título, vale a numeração, completada pela do lançamento.
        let loose = (0..words.len()).find_map(|i| if i == 0 { numbers(&words, true) } else { marked(&words[i]).or_else(|| Some(Numbers { seasons: None, episodes: episode_word(&words[i..]).map(|e| (e, e)) })) }.filter(|n| !n.whole()));
        let one = of.seasons.filter(|(a, b)| a == b);
        match loose {
            Some(n) => {
                let n = Numbers { seasons: n.seasons.or(one), ..n };
                let aired = self.aired.as_ref().is_some_and(|a| a.season.is_some() && n.has(a.season, a.episode));
                aired || !self.shadowed && n.has(Some(self.season), self.episode) || n.seasons.is_none() && self.running.is_some_and(|r| self.anime && n.has(None, r))
            }
            None => alone && of.episodes.is_some_and(|(a, b)| a == b),
        }
    }

    /// O que perguntar aos sites: o episódio e, por último, a temporada inteira.
    pub fn queries(&self) -> Vec<String> {
        let mut all: Vec<String> = vec![];
        let mut add = |q: String| if !all.iter().any(|o| plain(o) == plain(&q)) { all.push(q); };
        if let Some(a) = &self.aired { if let Some(name) = a.names.iter().find(|n| latin(n)) { add(format!("{} {:02}", spelled(name), a.within)); } }
        for name in self.names.iter().filter(|n| latin(n)) { add(format!("{} S{:02}E{:02}", spelled(name), self.season, self.episode)); }
        for name in self.names.iter().filter(|n| latin(n)) { add(format!("{} S{:02}", spelled(name), self.season)); }
        all
    }
}

/// Os sites não usam pontuação, nem outros alfabetos.
fn spelled(name: &str) -> String {
    let plain: String = name.chars().filter(|c| !matches!(c, '\'' | '’')).map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn latin(name: &str) -> bool { name.chars().any(char::is_alphanumeric) && !name.chars().any(|c| c.is_alphabetic() && c as u32 > 0x24F) }

/// Idiomas que aparecem nos nomes, com o código de cada um.
const TONGUES: [(&str, &[&str]); 14] = [
    ("es", &["spanish", "spa", "castellano", "latino", "esp"]), ("it", &["italian", "ita"]), ("fr", &["french", "vff", "vostfr", "truefrench", "fre"]), ("de", &["german", "ger"]),
    ("hi", &["hindi", "hin"]), ("ta", &["tamil"]), ("te", &["telugu"]), ("ru", &["russian", "rus"]), ("uk", &["ukr", "ukrainian"]), ("pl", &["polish", "pldub"]), ("tr", &["turkish", "turko", "tur"]),
    ("ko", &["korean"]), ("zh", &["chinese"]), ("ar", &["arabic"]),
];

/// O que o nome conta do áudio: a etiqueta e se é certeza de que há português. `None` para o de outro idioma.
fn voice(release: &str, original: &str, anime: bool) -> Option<(Option<Audio>, bool)> {
    let (lower, words) = (release.to_lowercase(), split(release));
    let says = |any: &[&str]| words.iter().any(|w| any.contains(&w.as_str()));
    // Como o leitor dos sites brasileiros marca o que achou.
    if lower.contains("[brazilian]") { return Some((Some(if lower.contains("[eng]") || lower.contains("[jap]") { Audio::Dual } else { Audio::Dubbed }), true)); }
    if says(&["dublado", "dublada", "nacional"]) { return Some((Some(if says(&["dual"]) { Audio::Dual } else { Audio::Dubbed }), true)); }
    let portuguese = says(&["portugues", "portuguese", "ptbr"]) || lower.contains("pt-br") || lower.contains("pt br");
    if !portuguese && TONGUES.iter().any(|(code, names)| *code != original && says(names)) { return None; }
    if says(&["dual"]) { return if anime && !portuguese { Some((None, false)) } else { Some((Some(Audio::Dual), portuguese)) }; }
    if says(&["dub", "dubbed"]) { return portuguese.then_some((Some(Audio::Dubbed), true)); }
    Some((None, false))
}

/// O que se quer de um episódio.
#[derive(Clone, Debug)]
pub struct Wish { pub voice: Voice, pub quality: u16, /** O idioma de origem, como o TMDB escreve. */ pub original: String, pub minutes: u16 }

impl Wish {
    /// Um arquivo pequeno demais é falso; um grande demais não é o que se pediu.
    pub fn fits(&self, size: u64) -> bool {
        let per_minute = size / u64::from(self.minutes.max(1)) / 1_000_000;
        (2..=if self.quality > 720 { 130 } else { 60 }).contains(&per_minute)
    }

    /// Quanto vale um lançamento, e a etiqueta de áudio dele. `None` se não serve.
    pub fn judge(&self, release: &str, seeds: u32, size: Option<u64>, anime: bool) -> Option<(i32, Option<Audio>)> {
        let words = split(release);
        let says = |any: &[&str]| words.iter().any(|w| any.contains(&w.as_str()));
        if says(&["cam", "hdcam", "camrip", "hdts", "telesync", "telecine", "trailer", "sample", "3d", "ost", "soundtrack", "2160p", "4k", "uhd", "hardcoded", "hardsub"]) { return None; }
        if size.is_some_and(|s| !self.fits(s)) { return None; }
        let (tag, sure) = voice(release, &self.original, anime)?;
        let sound = match (self.voice, tag) {
            _ if self.original == "pt" => 0,
            (Voice::Portuguese, Some(Audio::Dual)) => if sure { 23 } else { 6 },
            (Voice::Portuguese, Some(Audio::Dubbed)) => 20,
            (Voice::Portuguese, _) => return None,
            (Voice::Original, Some(Audio::Dubbed)) => return None,
            (Voice::Original, _) => 0,
        };
        let picture = match (self.quality > 720, says(&["1080p", "1080i"]), says(&["720p"])) { (true, true, _) | (false, _, true) => 30, (true, _, true) => 15, (false, true, _) => 12, _ => 0 };
        let source = if says(&["web", "webdl", "webrip", "bluray", "bdrip", "brrip"]) { 5 } else if says(&["hdtv"]) { 2 } else { 0 };
        // Quem tem o arquivo pesa muito até haver gente bastante; depois tanto faz.
        let people = match seeds { 0 => -25, 1 => 0, 2..=4 => 8, 5..=14 => 14, 15..=49 => 18, _ => 20 };
        Some((sound + picture + source + people + if says(&["proper", "repack"]) { 2 } else { 0 }, tag))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dark(episode: u16) -> Target { Target { names: vec!["Dark".into()], years: vec![2017, 2019], season: 2, episode, ..Default::default() } }

    #[test]
    fn only_the_episode_asked_for() {
        let t = dark(3);
        for yes in ["Dark S02E03 1080p WEB", "Dark.2017.S02E03.720p", "[site] Dark 2x03", "Dark S02E01-E04 1080p", "Dark S02E03E04", "Dark.S02E03.2019.WEB-DL", "Dark S02 E03", "Dark.S02.COMPLETE.1080p", "Dark 2ª Temporada Dublado",
            "Dark Temporada 2 1080p", "Dark S01-S03 1080p", "Dark.S02.10bit", "DARK.S02.NFLX.2017.1080p.NF.WEB-DL.DDP5.1.x264-NTb", "Dark S02 E03 - Hardcoded Eng Subs"] { assert!(t.found_in(yes).is_some(), "{yes}"); }
        for no in ["Dark S02E04 1080p", "Dark S01E03", "Dark.S03.1080p", "Dark Matter S02E03", "Dark 1995 S02E03", "The Dark S02E03", "Yandere Dark Elf S02E03", "Dark 1080p", "Dark 03", "Darker S02E03", "Dark S02E10-E12"] { assert!(t.found_in(no).is_none(), "{no}"); }
        assert!(t.found_in("Dark S02 1080p").unwrap().whole() && !t.found_in("Dark S02E03").unwrap().whole());
    }

    #[test]
    fn anime_goes_by_other_numbers() {
        // O TMDB chama de episódio 33 da primeira temporada o quinto da segunda.
        let t = Target { names: vec!["Frieren".into(), "Sousou no Frieren".into()], years: vec![2023, 2026], season: 1, episode: 33, anime: true, running: Some(33),
            shadowed: false,
            aired: Some(Aired { names: vec!["Sousou no Frieren 2nd Season".into()], season: Some(2), episode: 5, within: 5 }) };
        for yes in ["[SubsPlease] Sousou no Frieren S2 - 05 (1080p) [ABC].mkv", "[Erai-raws] Sousou no Frieren 2nd Season - 05 [1080p]", "Frieren S02E05 1080p", "Frieren S01E33", "[X] Sousou no Frieren - 33 [1080p]", "[Erai-raws] Sousou no Frieren 2nd Season - 05v2 [1080p].mkv", "Frieren S02E05v2"] { assert!(t.found_in(yes).is_some(), "{yes}"); }
        for no in ["[SubsPlease] Sousou no Frieren - 05 (1080p)", "Frieren S01E05", "Sousou no Frieren S2 - 06", "Sousou no Frieren 2nd Season - 33"] { assert!(t.found_in(no).is_none(), "{no}"); }
        assert_eq!(t.queries()[0], "Sousou no Frieren 2nd Season 05");
    }

    #[test]
    fn files_inside_a_season_are_told_apart() {
        let t = dark(3);
        let whole = t.found_in("Dark S02 1080p").unwrap();
        for yes in ["Dark S02/Dark.S02E03.mkv", "x/03 - Fantasmas.mkv", "x/Episodio 03.mkv", "x/dark.2x03.mkv"] { assert!(t.is_file(yes, &whole, false), "{yes}"); }
        for no in ["Dark S02/Dark.S02E04.mkv", "x/13 - Fim.mkv", "x/Dark.S01E03.mkv", "x/Sample/dark.s02e03.sample.mkv", "x/bonus.mkv"] { assert!(!t.is_file(no, &whole, false), "{no}"); }
        let one = t.found_in("Dark S02E03").unwrap();
        assert!(t.is_file("video.mkv", &one, true) && !t.is_file("video.mkv", &one, false) && !t.is_file("Dark.S02E04.mkv", &one, true));
        // Num pacote de várias temporadas, só o que diz de qual é.
        let many = t.found_in("Dark S01-S03").unwrap();
        assert!(t.is_file("a/Dark.S02E03.mkv", &many, false) && !t.is_file("a/03.mkv", &many, false));
    }

    #[test]
    fn the_audio_and_the_picture_decide() {
        let wish = |voice, quality| Wish { voice, quality, original: "en".into(), minutes: 50 };
        let (dub, own) = (wish(Voice::Portuguese, 1080), wish(Voice::Original, 1080));
        let score = |w: &Wish, r: &str, seeds| w.judge(r, seeds, None, false).map(|(s, _)| s);
        for no in ["X S01E01 1080p WEB", "X S01E01 1080p Hindi Dual Audio", "X S01E01 LEGENDADO", "X S01E01 2160p DUBLADO", "X S01E01 HDCAM Dublado"] { assert_eq!(score(&dub, no, 50), None, "{no}"); }
        for no in ["X S01E01 1080p DUBLADO", "X S01E01 1080p ITA", "X S01E01 [Brazilian]", "X S01 E01 - Hardcoded Eng Subs"] { assert_eq!(score(&own, no, 50), None, "{no}"); }
        assert!(score(&own, "X S01E01 1080p WEB", 5) > score(&own, "X S01E01 720p WEB", 90));
        assert!(score(&wish(Voice::Original, 720), "X S01E01 720p", 5) > score(&wish(Voice::Original, 720), "X S01E01 1080p", 5));
        assert!(score(&dub, "X S01E01 1080p [Brazilian] [Eng]", 5) > score(&dub, "X S01E01 1080p DUAL", 60), "o que tem português com certeza vem antes");
        assert!(score(&own, "X S01E01 1080p", 1) > score(&own, "X S01E01 1080p PROPER", 0));
        assert_eq!(dub.judge("X S01E01 1080p [Brazilian]", 3, None, false).unwrap().1, Some(Audio::Dubbed));
        // Uma série coreana diz "Korean" e está certa; num anime, "dual" é japonês e inglês.
        let korean = Wish { original: "ko".into(), ..own.clone() };
        assert!(score(&korean, "X S01E01 1080p KOREAN WEB", 5).is_some() && score(&own, "X S01E01 1080p KOREAN WEB", 5).is_none());
        assert!(dub.judge("X S01E01 Dual Audio", 9, None, true).is_none());
        assert!(own.fits(2_000_000_000) && !own.fits(20_000_000) && !own.fits(20_000_000_000));
    }
}
