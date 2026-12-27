//! Acha filmes e séries no TMDB, com textos no idioma pedido, e diz o que já está na biblioteca.
use crate::{ApiError, anime::{Extra, Numbering, Part, day}, jobs::Queue, versions::Kind};
use anyhow::{Context, Result};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, path::{Path, PathBuf}, sync::Mutex, time::{Duration, Instant}};

/// Por quanto tempo uma resposta do TMDB serve de novo.
const FRESH: Duration = Duration::from_secs(6 * 3600);
const MAX_KEPT: usize = 300;
const POSTERS: &str = "https://image.tmdb.org/t/p/w342";

/// Como cada serviço numera um título. O do TVDB é o que os sites costumam seguir; o do AniList fica para os animes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ids {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tvdb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anilist: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TitleKind { Movie, Series }

#[derive(Debug, Serialize)]
pub struct Found {
    kind: TitleKind, pub title: String, pub original_title: String, pub year: Option<u16>, overview: String, poster: Option<String>, pub ids: Ids,
    /// O item do Jellyfin, para o que já está na biblioteca.
    item: Option<String>,
}

#[derive(Serialize)]
pub struct Details {
    #[serde(flatten)] pub found: Found, pub seasons: Vec<Season>, pub anime: bool,
    /// As temporadas como foram lançadas, só para animes.
    pub parts: Vec<Part>,
    /// Os especiais, com nome e data para dar para reconhecer cada um.
    specials: Vec<Special>,
    /// Os especiais que o AniList tem como títulos à parte.
    extras: Vec<Extra>,
    /// O que já foi escolhido para os arquivos desta série.
    numbering: Option<Numbering>,
    /// Como os sites de torrent costumam chamar o título, se for diferente dos outros nomes.
    pub english_title: Option<String>,
}
#[derive(Serialize)]
pub struct Special { number: u16, name: String, date: Option<String> }
impl Special {
    fn nameless(&self) -> bool {
        self.name.is_empty() || self.name.rsplit_once(' ').is_some_and(|(word, n)| !word.contains(' ') && n.parse() == Ok(self.number))
    }
}
#[derive(Serialize)]
pub struct Season { pub number: u16, name: String, /** O número do primeiro episódio: há séries que continuam a contagem da temporada anterior. */ pub first: u16, pub episodes: u16, /** Os episódios que já estão na biblioteca. */ have: Vec<u16> }

#[derive(Deserialize)]
pub struct Search { q: String, year: Option<u16>, #[serde(default)] language: String }
#[derive(Default, Deserialize)]
pub struct In { #[serde(default)] language: String }

pub struct Tmdb { http: reqwest::Client, base: String, token: Option<String>, kept: Mutex<HashMap<String, (Instant, Value)>> }

fn language(asked: &str) -> &str {
    let fits = (2..=5).contains(&asked.len()) && asked.chars().all(|c| c.is_ascii_alphabetic() || c == '-');
    if fits { asked } else { "pt-BR" }
}

impl Tmdb {
    pub fn new(base: String, token: Option<String>) -> Result<Self> {
        Ok(Self { http: reqwest::Client::builder().timeout(Duration::from_secs(10)).build()?, base, token, kept: Mutex::default() })
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, ApiError> {
        let token = self.token.as_deref().ok_or_else(|| ApiError(StatusCode::SERVICE_UNAVAILABLE, "falta a chave do TMDB neste servidor".into()))?;
        let key = format!("{path} {query:?}");
        if let Some((at, answer)) = self.kept.lock().unwrap().get(&key) && at.elapsed() < FRESH { return Ok(answer.clone()); }
        let failed = |e: reqwest::Error| {
            // Uma chave curta vai no endereço, que não pode parar no log.
            tracing::warn!("o TMDB falhou: {:?}", e.without_url());
            ApiError(StatusCode::BAD_GATEWAY, "o TMDB não respondeu; tente daqui a pouco".into())
        };
        let req = self.http.get(format!("{}/3/{path}", self.base)).query(query);
        // O token de leitura é longo e tem pontos; a chave antiga, não.
        let req = if token.contains('.') { req.bearer_auth(token) } else { req.query(&[("api_key", token)]) };
        let res = req.send().await.map_err(failed)?;
        match res.status() {
            StatusCode::UNAUTHORIZED => return Err(ApiError(StatusCode::BAD_GATEWAY, "o TMDB recusou a chave deste servidor".into())),
            StatusCode::NOT_FOUND => return Err(ApiError(StatusCode::NOT_FOUND, "o TMDB não tem este título".into())),
            _ => {}
        }
        let answer: Value = res.error_for_status().map_err(failed)?.json().await.map_err(failed)?;
        let mut kept = self.kept.lock().unwrap();
        if kept.len() >= MAX_KEPT { kept.clear(); }
        kept.insert(key, (Instant::now(), answer.clone()));
        Ok(answer)
    }

    /// A série e a temporada como vieram, no idioma de sempre.
    pub async fn series(&self, id: u32) -> Result<Value, ApiError> { self.get(&format!("tv/{id}"), &[("language", language("")), ("append_to_response", "external_ids")]).await }
    pub async fn season(&self, id: u32, season: u16) -> Result<Value, ApiError> { self.get(&format!("tv/{id}/season/{season}"), &[("language", language(""))]).await }

    async fn search(&self, text: &str, language: &str) -> Result<Vec<Found>, ApiError> {
        let all = self.get("search/multi", &[("query", text), ("language", language), ("include_adult", "false")]).await?;
        Ok(all["results"].as_array().into_iter().flatten().filter_map(|r| match r["media_type"].as_str()? {
            "movie" => read(r, TitleKind::Movie),
            "tv" => read(r, TitleKind::Series),
            _ => None,
        }).collect())
    }
}

fn read(r: &Value, kind: TitleKind) -> Option<Found> {
    let (title, original, date) = match kind {
        TitleKind::Movie => ("title", "original_title", "release_date"),
        TitleKind::Series => ("name", "original_name", "first_air_date"),
    };
    let text = |k: &str| r[k].as_str().unwrap_or_default().trim().to_string();
    Some(Found {
        kind, title: Some(text(title)).filter(|t| !t.is_empty())?, original_title: text(original),
        year: text(date).get(..4).and_then(|y| y.parse().ok()), overview: text("overview"),
        poster: poster(r),
        ids: Ids { tmdb: Some(number(&r["id"])?), tvdb: number(&r["external_ids"]["tvdb_id"]), anilist: None }, item: None,
    })
}

pub fn poster(r: &Value) -> Option<String> { r["poster_path"].as_str().map(|p| format!("{POSTERS}{p}")) }

pub fn number<T: TryFrom<u64>>(v: &Value) -> Option<T> { v.as_u64().filter(|n| *n > 0).and_then(|n| n.try_into().ok()) }

/// One Piece, no TMDB, começa a segunda temporada no episódio 62: o último que foi ao ar passa do tamanho da temporada dele.
fn counts_on(r: &Value) -> bool {
    let last = &r["last_episode_to_air"];
    let (Some(season), Some(episode)) = (last["season_number"].as_u64(), last["episode_number"].as_u64()) else { return false };
    let count = |s: &Value| s["episode_count"].as_u64().unwrap_or(0);
    let regular = || r["seasons"].as_array().into_iter().flatten().filter_map(|s| Some((s["season_number"].as_u64().filter(|n| *n > 0)?, count(s))));
    let before: u64 = regular().filter(|(n, _)| *n < season).map(|(_, c)| c).sum();
    before > 0 && episode > before && regular().any(|(n, c)| n == season && episode > c)
}

/// Animação feita no Japão, na China ou na Coreia.
fn is_anime(r: &Value) -> bool {
    r["genres"].as_array().is_some_and(|g| g.iter().any(|g| g["id"] == 16))
        && r["origin_country"].as_array().is_some_and(|c| c.iter().any(|c| ["JP", "CN", "KR", "TW"].contains(&c.as_str().unwrap_or_default())))
}

/// "2014-12-09" em dias.
pub fn day_of(date: &str) -> Option<i64> {
    let mut n = date.splitn(3, '-').map(|n| n.parse().ok());
    Some(day(n.next()??, n.next()??, n.next()??))
}

/// "Shingeki no Kyojin OVA" dá "Shingeki no Kyojin".
fn without_mark(text: &str) -> Option<&str> {
    let (title, mark) = text.rsplit_once(' ')?;
    ["ova", "ovas", "oad", "oads", "sp", "special", "specials", "especial", "especiais"].contains(&mark.to_lowercase().as_str()).then(|| title.trim())
}

/// "Duna 2021" dá `("Duna", 2021)`.
fn dated(text: &str) -> Option<(&str, u16)> {
    let (title, year) = text.rsplit_once(' ')?;
    let year = year.trim_matches(['(', ')']).parse().ok().filter(|y| (1880..2100).contains(y))?;
    Some((title.trim(), year))
}

impl Queue {
    pub async fn search_titles(&self, s: &Search) -> Result<Vec<Found>, ApiError> {
        let (text, language) = (s.q.trim(), language(&s.language));
        if text.is_empty() || text.chars().count() > 200 { return Ok(vec![]); }
        let mut found = self.tmdb.search(text, language).await?;
        let mut year = s.year;
        if found.is_empty() && let Some((title, y)) = dated(text) {
            found = self.tmdb.search(title, language).await?;
            year = year.or(Some(y));
        }
        if found.is_empty() { found = self.search_anime(text, language).await; }
        if found.is_empty() && let Some(title) = without_mark(text) { found = self.tmdb.search(title, language).await?; }
        // O TMDB ordena por popularidade: "dark" traria "Sombras da Noite" (Dark Shadows) antes de "Dark".
        let wanted = [text, dated(text).map_or(text, |(title, _)| title)].map(str::to_lowercase);
        let exact = |f: &Found| [&f.title, &f.original_title].iter().any(|t| wanted.contains(&t.to_lowercase()));
        found.sort_by_key(|f| (year.is_some() && f.year != year, !exact(f)));
        self.mark_owned(&mut found).await;
        Ok(found)
    }

    /// O TMDB não conhece nomes como "Sousou no Frieren 2nd Season"; o AniList, sim.
    async fn search_anime(&self, text: &str, language: &str) -> Vec<Found> {
        let found = self.anime.search(text).await;
        let each = found.iter().map(|(series, id, anilist)| async move {
            let (kind, path) = if *series { (TitleKind::Series, format!("tv/{id}")) } else { (TitleKind::Movie, format!("movie/{id}")) };
            let mut found = read(&self.tmdb.get(&path, &[("language", language), ("append_to_response", "external_ids")]).await.ok()?, kind)?;
            found.ids.anilist = Some(*anilist);
            Some(found)
        });
        futures_util::future::join_all(each).await.into_iter().flatten().collect()
    }

    pub async fn title(&self, kind: TitleKind, id: u32, at: &In) -> Result<Details, ApiError> {
        let path = match kind { TitleKind::Movie => format!("movie/{id}"), TitleKind::Series => format!("tv/{id}") };
        let r = self.tmdb.get(&path, &[("language", language(&at.language)), ("append_to_response", "external_ids")]).await?;
        let mut found = [read(&r, kind).context("o TMDB respondeu sem título")?];
        self.mark_owned(&mut found).await;
        let [found] = found;
        let have = match found.item.as_deref().filter(|_| kind == TitleKind::Series) {
            Some(item) => self.episodes_of(item).await.unwrap_or_else(|e| { tracing::warn!("não vi os episódios da biblioteca: {e:#}"); vec![] }),
            None => vec![],
        };
        // Sem ele, a busca de torrents ainda tem os outros nomes.
        let english = if language(&at.language).starts_with("en") { None } else { self.tmdb.get(&path, &[("language", "en-US")]).await.ok() };
        let english_title = english.and_then(|r| read(&r, kind)).map(|e| e.title).filter(|t| *t != found.title && *t != found.original_title);
        let running = counts_on(&r);
        let mut before = 0;
        let seasons: Vec<Season> = r["seasons"].as_array().into_iter().flatten().filter_map(|s| {
            // Zero é a temporada dos especiais.
            let at: u16 = s["season_number"].as_u64()?.try_into().ok()?;
            let mut have: Vec<u16> = have.iter().filter(|(season, _)| *season == at).map(|(_, e)| *e).collect();
            have.sort_unstable();
            have.dedup();
            let episodes = number(&s["episode_count"]).unwrap_or(0);
            let first = if running && at > 0 { before + 1 } else { 1 };
            if at > 0 { before += episodes; }
            Some(Season { number: at, name: s["name"].as_str().unwrap_or_default().into(), first, episodes, have })
        }).collect();
        let anime = kind == TitleKind::Series && is_anime(&r);
        let spans: Vec<_> = seasons.iter().map(|s| (s.number, s.first, s.episodes)).collect();
        let specials = if seasons.iter().any(|s| s.number == 0 && s.episodes > 0) { self.specials(id, language(&at.language)).await } else { vec![] };
        let days: Vec<_> = specials.iter().filter_map(|s| Some((s.number, day_of(s.date.as_deref()?)?))).collect();
        let (parts, extras) = if anime { self.anime.parts(id, &spans, &days).await } else { Default::default() };
        Ok(Details { english_title, found, seasons, anime, parts, specials, extras, numbering: self.anime.numbering(id).filter(|_| kind == TitleKind::Series) })
    }

    /// Sem eles, ainda dá para importar pelo número.
    async fn specials(&self, series: u32, language: &str) -> Vec<Special> {
        let read = async |language: &str| -> Vec<Special> {
            let r = match self.tmdb.get(&format!("tv/{series}/season/0"), &[("language", language)]).await {
                Ok(r) => r,
                Err(e) => { tracing::warn!("não vi os especiais da série {series}: {}", e.1); return vec![]; }
            };
            r["episodes"].as_array().into_iter().flatten().filter_map(|e| Some(Special {
                number: number(&e["episode_number"])?, name: e["name"].as_str().unwrap_or_default().trim().into(),
                date: e["air_date"].as_str().filter(|d| !d.is_empty()).map(Into::into),
            })).collect()
        };
        let mut all = read(language).await;
        // Sem tradução, o TMDB só diz "Episódio 3", e o nome em inglês diz mais.
        if !language.starts_with("en") && all.iter().any(Special::nameless) {
            let english: HashMap<u16, String> = read("en-US").await.into_iter().map(|s| (s.number, s.name)).collect();
            for s in all.iter_mut().filter(|s| s.nameless()) {
                if let Some(name) = english.get(&s.number).filter(|n| !n.is_empty()) { s.name = name.clone(); }
            }
        }
        all
    }

    pub async fn episodes_of(&self, series: &str) -> Result<Vec<(u16, u16)>> {
        let all = self.jellyfin.items(&[("parentId", series), ("recursive", "true"), ("includeItemTypes", "Episode"), ("isMissing", "false")]).await?;
        Ok(all.iter().filter_map(|e| {
            let first: u16 = number(&e["IndexNumber"])?;
            // Um arquivo pode trazer mais de um episódio.
            let last = number(&e["IndexNumberEnd"]).unwrap_or(first).max(first);
            Some((e["ParentIndexNumber"].as_u64()?.try_into().ok()?, first, last))
        }).flat_map(|(season, first, last)| (first..=last).map(move |e| (season, e))).collect())
    }

    /// Sem o Jellyfin, a busca continua valendo; só não diz o que já existe.
    async fn mark_owned(&self, found: &mut [Found]) {
        if found.is_empty() { return; }
        let owned = match self.jellyfin.items(&[("recursive", "true"), ("includeItemTypes", "Movie,Series")]).await {
            Ok(all) => all,
            Err(e) => return tracing::warn!("não vi o que já está na biblioteca: {e:#}"),
        };
        // As cópias de uma série são outra série, em outra biblioteca.
        let copied = |i: &Value| i["Path"].as_str().and_then(|p| Path::new(p).strip_prefix(&self.cfg.jellyfin_library).ok())
            .is_some_and(|p| Kind::ALL.iter().any(|k| p.starts_with(k.series_folder())));
        let known: HashMap<(TitleKind, u32), &str> = owned.iter().filter(|i| !copied(i)).filter_map(|i| {
            let kind = if i["Type"] == "Series" { TitleKind::Series } else { TitleKind::Movie };
            Some(((kind, i["ProviderIds"]["Tmdb"].as_str()?.parse().ok()?), i["Id"].as_str()?))
        }).collect();
        for f in found { f.item = f.ids.tmdb.and_then(|id| known.get(&(f.kind, id))).map(|i| i.to_string()); }
    }

    /// Falhar aqui não estraga a importação: o Jellyfin ainda procura pelo nome.
    pub async fn identify(&self, path: &Path, how: Who) {
        let (library, path) = (self.cfg.library.clone(), path.to_path_buf());
        let done = tokio::task::spawn_blocking(move || match how {
            Who::Ids(ids) => note_ids(&library, &ids, &path),
            Who::SameAs(original) => share_ids(&library, &original, &path),
        }).await;
        if let Ok(Err(e)) = done { tracing::warn!("não anotei os IDs do título: {e}"); }
    }
}

pub enum Who { Ids(Ids), SameAs(PathBuf) }

/// Deixa ao lado de um título novo quem ele é, no formato que o Jellyfin lê. O que já existia
/// não muda: alguém pode ter corrigido à mão.
fn note_ids(library: &Path, ids: &Ids, path: &Path) -> std::io::Result<()> {
    let Some((folder, note, tag)) = note_at(library, path) else { return Ok(()) };
    if note.exists() || other_videos(&folder, &library.join(path)) { return Ok(()); }
    // No AniList cada temporada é um título, e o arquivo fala da série inteira.
    let anilist = ids.anilist.filter(|_| tag == "movie");
    let lines: String = [("tmdb", ids.tmdb), ("tvdb", ids.tvdb), ("anilist", anilist)].iter().filter_map(|(name, id)| {
        let main = if *name == "tmdb" { r#" default="true""# } else { "" };
        id.map(|id| format!("  <uniqueid type=\"{name}\"{main}>{id}</uniqueid>\n"))
    }).collect();
    if lines.is_empty() { return Ok(()); }
    std::fs::write(note, format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<{tag}>\n{lines}</{tag}>\n"))
}

/// A cópia de uma série é outra série no Jellyfin, e precisa saber quem é também.
fn share_ids(library: &Path, original: &Path, copy: &Path) -> std::io::Result<()> {
    let (Some((_, from, _)), Some((folder, to, _))) = (note_at(library, original), note_at(library, copy)) else { return Ok(()) };
    if from.exists() && !to.exists() && !other_videos(&folder, &library.join(copy)) { std::fs::copy(from, to)?; }
    Ok(())
}

/// A pasta do título de um arquivo da biblioteca, o arquivo com os IDs e a marca dele.
fn note_at(library: &Path, path: &Path) -> Option<(PathBuf, PathBuf, &'static str)> {
    let mut parts = path.components();
    let (shelf, title) = (parts.next()?, parts.next()?);
    parts.next()?;
    let folder = library.join(shelf).join(title);
    let (name, tag) = if shelf.as_os_str() == "movies" { ("movie.nfo", "movie") } else { ("tvshow.nfo", "tvshow") };
    Some((folder.clone(), folder.join(name), tag))
}

fn other_videos(folder: &Path, mine: &Path) -> bool {
    std::fs::read_dir(folder).into_iter().flatten().flatten().map(|f| f.path()).any(|p| {
        if p.is_dir() { other_videos(&p, mine) } else { p != mine && crate::media::video_extension(&p.to_string_lossy()).is_some() }
    })
}
