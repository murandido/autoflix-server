//! Animes: acha pelo nome japonês no AniList e diz onde cada temporada lançada cai na numeração do TMDB.
//! A ligação entre os serviços vem da lista comunitária Fribb/anime-lists.
use crate::{ApiError, jobs::Queue};
use anyhow::{Context, Result};
use axum::http::StatusCode;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::{HashMap, HashSet}, path::PathBuf, sync::{Arc, Mutex}, time::{Duration, Instant, SystemTime}};

const LIST_LASTS: Duration = Duration::from_secs(7 * 24 * 3600);
const TRY_AGAIN: Duration = Duration::from_secs(10 * 60);
const LIST_LIMIT: usize = 64 << 20;
const FRESH: Duration = Duration::from_secs(24 * 3600);
const MAX_KEPT: usize = 300;

/// Como os arquivos de uma série vêm numerados.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Numbering {
    /// Temporada e episódio do TMDB, que é como a biblioteca guarda.
    Tmdb,
    /// Uma contagem só, do primeiro ao último episódio.
    Running,
    /// Pelas temporadas como foram lançadas, que o TMDB às vezes junta.
    Aired,
}

/// Uma temporada lançada, e onde ela começa no TMDB.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Part {
    pub anilist: u32, pub name: Option<String>, /** O nome em japonês, com o nosso alfabeto. */ #[serde(skip)] pub romaji: Option<String>, pub episodes: Option<u16>, pub season: u16, pub first: u16,
    /// A temporada escrita nos arquivos ("S02"), e quantos episódios dela vêm antes desta parte.
    pub aired: Option<u16>, pub aired_before: u16,
}

/// Um especial ou OVA lançado à parte, e onde ele começa entre os especiais do TMDB.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Extra {
    pub anilist: u32, pub first: u16,
    /// Quantos episódios dele se sabe que vêm em seguida no TMDB, contando o primeiro.
    pub episodes: u16,
}

/// Os dias desde 1970 de uma data do calendário.
pub fn day(y: i64, m: i64, d: i64) -> i64 {
    let y = if m > 2 { y } else { y - 1 };
    let (era, m) = (y.div_euclid(400), (m + 9) % 12);
    let of_era = y.rem_euclid(400);
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + (153 * m + 2) / 5 + d - 1 - 719_468
}

/// O especial que estreou no dia certo. A lista só diz que ele é um especial da série, e não qual.
fn special_of(specials: &[(u16, i64)], day: i64, count: Option<u16>) -> Option<u16> {
    // As datas dos dois serviços às vezes diferem de um dia, por causa do fuso.
    let near = |far: i64| specials.iter().filter(move |(_, d)| (d - day).abs() <= far).map(|(n, _)| *n);
    let first = near(0).min().or_else(|| near(1).min())?;
    let last = near(1).max()?;
    // Mais especiais no mesmo dia do que ele tem de episódios: não dá para saber qual é.
    (near(1).filter(|n| *n >= first).count() <= usize::from(count.unwrap_or(1)) && last >= first).then_some(first)
}

/// O TMDB às vezes põe outros especiais no meio de uma OVA. Só quando o último também cai no dia certo vale contar em seguida.
fn in_a_row(specials: &[(u16, i64)], first: u16, count: Option<u16>, end: Option<i64>) -> u16 {
    let (Some(count), Some(end)) = (count.filter(|c| *c > 0), end) else { return 1 };
    let last = specials.iter().find(|(n, _)| Some(*n) == first.checked_add(count - 1));
    if last.is_some_and(|(_, d)| (d - end).abs() <= 1) { count } else { 1 }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Choice {
    #[serde(default, skip_serializing_if = "Option::is_none")] numbering: Option<Numbering>,
    /// Onde a lista estava errada: a temporada e o primeiro episódio certos, por título do AniList.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")] starts: HashMap<u32, (u16, u16)>,
}

#[derive(Deserialize)]
pub struct Chosen { numbering: Option<Numbering>, start: Option<Start> }
#[derive(Deserialize)]
struct Start { anilist: u32, season: u16, first: u16 }

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Entry { anilist: u32, tv: Option<u32>, movie: Option<u32>, season: Option<u16>, before: u16, aired: Option<u16>, aired_before: u16 }

#[derive(Default)]
struct List { entries: Arc<Vec<Entry>>, at: Option<SystemTime>, tried: Option<Instant> }

pub struct Anime {
    http: reqwest::Client, anilist: String, list_url: String, data: PathBuf,
    list: tokio::sync::Mutex<List>, kept: Mutex<HashMap<String, (Instant, Value)>>,
    /// O AniList pediu para esperar até aqui.
    rest: Mutex<Option<Instant>>,
    choices: Mutex<HashMap<u32, Choice>>,
}

/// O que interessa da lista. Uma linha estranha é pulada, e as outras valem.
fn read_list(bytes: &[u8]) -> Result<Vec<Entry>> {
    #[derive(Deserialize)]
    struct Raw { #[serde(default)] anilist_id: Value, #[serde(default)] themoviedb_id: Value, #[serde(default)] season: Value, #[serde(default)] episode_offset: Value }
    fn number<T: TryFrom<u64>>(v: &Value) -> Option<T> { v.as_u64().and_then(|n| n.try_into().ok()) }
    let raw: Vec<Raw> = serde_json::from_slice(bytes).context("a lista de animes está ilegível")?;
    let entries: Vec<Entry> = raw.iter().filter_map(|r| {
        let before = |k: &str| match &r.episode_offset[k] { Value::Null => Some(0), v => number(v) };
        let (tv, movie) = (number(&r.themoviedb_id["tv"]), number(&r.themoviedb_id["movie"]).or_else(|| number(&r.themoviedb_id["movie"][0])));
        if tv.is_none() && movie.is_none() { return None; }
        Some(Entry { anilist: number(&r.anilist_id)?, tv, movie, season: number(&r.season["tmdb"]), before: before("tmdb")?, aired: number(&r.season["tvdb"]), aired_before: before("tvdb")? })
    }).collect();
    anyhow::ensure!(!entries.is_empty(), "a lista de animes veio vazia");
    Ok(entries)
}

impl Anime {
    pub fn open(anilist: String, list_url: String, data: PathBuf) -> Result<Self> {
        let choices = match std::fs::read(data.join("numbering.json")) {
            Ok(b) => serde_json::from_slice(&b).context("numbering.json ilegível")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e.into()),
        };
        let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
        Ok(Self { http, anilist, list_url, data, list: Default::default(), kept: Default::default(), rest: Default::default(), choices: Mutex::new(choices) })
    }

    async fn download(&self) -> Result<Vec<Entry>> {
        let mut body = self.http.get(&self.list_url).send().await?.error_for_status()?.bytes_stream();
        let mut bytes = vec![];
        while let Some(chunk) = body.next().await {
            bytes.extend_from_slice(&chunk?);
            anyhow::ensure!(bytes.len() <= LIST_LIMIT, "a lista de animes está grande demais");
        }
        let (to, new) = (self.data.join("anime-list.json"), self.data.join("anime-list.json.tmp"));
        tokio::task::spawn_blocking(move || {
            let entries = read_list(&bytes)?;
            std::fs::write(&new, serde_json::to_vec(&entries)?)?;
            std::fs::rename(new, to)?;
            Ok(entries)
        }).await?
    }

    /// Sem internet, vale a última lista baixada; sem nenhuma, os animes viram séries comuns.
    async fn entries(self: &Arc<Self>) -> Arc<Vec<Entry>> {
        let mut list = self.list.lock().await;
        if list.at.is_none() {
            let path = self.data.join("anime-list.json");
            let saved = tokio::task::spawn_blocking(move || Some((serde_json::from_slice::<Vec<Entry>>(&std::fs::read(&path).ok()?).ok()?, std::fs::metadata(&path).ok()?.modified().ok()?))).await;
            if let Ok(Some((entries, at))) = saved { (list.entries, list.at) = (Arc::new(entries), Some(at)); }
        }
        let old = list.at.is_none_or(|at| at.elapsed().is_ok_and(|age| age > LIST_LASTS));
        if !old || list.tried.is_some_and(|t| t.elapsed() < TRY_AGAIN) { return list.entries.clone(); }
        list.tried = Some(Instant::now());
        if list.at.is_none() {
            match self.download().await {
                Ok(entries) => (list.entries, list.at) = (Arc::new(entries), Some(SystemTime::now())),
                Err(e) => tracing::warn!("não baixei a lista de animes: {e:#}"),
            }
        } else {
            let me = self.clone();
            tokio::spawn(async move {
                match me.download().await {
                    Ok(entries) => { let mut list = me.list.lock().await; (list.entries, list.at) = (Arc::new(entries), Some(SystemTime::now())); }
                    Err(e) => tracing::warn!("a lista de animes continua a antiga: {e:#}"),
                }
            });
        }
        list.entries.clone()
    }

    /// `None` quando o AniList não responde ou pediu uma pausa: quem chama segue sem ele.
    async fn ask(&self, body: Value) -> Option<Value> {
        let key = body.to_string();
        if let Some((at, answer)) = self.kept.lock().unwrap().get(&key) && at.elapsed() < FRESH { return Some(answer.clone()); }
        if self.rest.lock().unwrap().is_some_and(|until| until > Instant::now()) { return None; }
        let answer = async {
            let res = self.http.post(&self.anilist).header("Accept", "application/json").json(&body).send().await?;
            if res.status() == StatusCode::TOO_MANY_REQUESTS {
                let wait = res.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(60).min(600);
                *self.rest.lock().unwrap() = Some(Instant::now() + Duration::from_secs(wait));
            }
            res.error_for_status()?.json::<Value>().await
        }.await;
        let mut answer = match answer { Ok(a) => a, Err(e) => { tracing::warn!("o AniList falhou: {e}"); return None; } };
        let answer = answer["data"]["Page"]["media"].take();
        if !answer.is_array() { return None; }
        let mut kept = self.kept.lock().unwrap();
        if kept.len() >= MAX_KEPT { kept.clear(); }
        kept.insert(key, (Instant::now(), answer.clone()));
        Some(answer)
    }

    /// Os títulos do TMDB que correspondem à busca, do mais parecido ao menos: série ou filme, ID e o do AniList.
    pub async fn search(self: &Arc<Self>, text: &str) -> Vec<(bool, u32, u32)> {
        if text.chars().count() < 3 { return vec![]; }
        let query = "query($s:String){Page(perPage:10){media(search:$s,type:ANIME,isAdult:false){id}}}";
        let Some(found) = self.ask(json!({ "query": query, "variables": { "s": text } })).await else { return vec![] };
        let ids: Vec<u64> = found.as_array().into_iter().flatten().filter_map(|m| m["id"].as_u64()).collect();
        if ids.is_empty() { return vec![]; }
        let entries = self.entries().await;
        let mut seen = HashSet::new();
        ids.iter().filter_map(|id| {
            let e = entries.iter().find(|e| u64::from(e.anilist) == *id)?;
            // Um especial aponta para a série; quando o TMDB também o tem como filme, é o filme.
            let (tv, movie) = (e.tv.map(|tv| (true, tv)), e.movie.map(|m| (false, m)));
            let (series, tmdb) = if e.season == Some(0) { movie.or(tv) } else { tv.or(movie) }?;
            seen.insert((series, tmdb)).then_some((series, tmdb, e.anilist))
        }).take(5).collect()
    }

    /// As temporadas lançadas de uma série, e os especiais dela. `seasons` traz o número, o primeiro episódio e quantos são,
    /// e `specials`, o número e o dia de cada especial, no TMDB.
    pub async fn parts(self: &Arc<Self>, series: u32, seasons: &[(u16, u16, u16)], specials: &[(u16, i64)]) -> (Vec<Part>, Vec<Extra>) {
        let entries = self.entries().await;
        let fixed = self.choices.lock().unwrap().get(&series).map(|c| c.starts.clone()).unwrap_or_default();
        let mut mine: Vec<&Entry> = entries.iter().filter(|e| e.tv == Some(series) && e.season.is_some_and(|n| n > 0)).collect();
        let extras: Vec<u32> = entries.iter().filter(|e| e.tv == Some(series) && e.season == Some(0) && !specials.is_empty()).map(|e| e.anilist).collect();
        if mine.is_empty() && extras.is_empty() { return Default::default(); }
        mine.sort_by_key(|e| (e.aired, e.aired_before, e.season, e.before));
        let ids: Vec<u32> = mine.iter().map(|e| e.anilist).chain(extras.iter().copied()).take(50).collect();
        let query = "query($i:[Int]){Page(perPage:50){media(id_in:$i,type:ANIME){id episodes startDate{year month day} endDate{year month day} title{romaji english}}}}";
        let known = self.ask(json!({ "query": query, "variables": { "i": ids } })).await.unwrap_or_default();
        let known = |id: u32| known.as_array().into_iter().flatten().find(|m| m["id"] == id);
        let extras = extras.into_iter().filter_map(|id| {
            let m = known(id)?;
            let at = |k: &str| { let of = |p: &str| m[k][p].as_i64(); Some(day(of("year")?, of("month")?, of("day")?)) };
            let count: Option<u16> = m["episodes"].as_u64().and_then(|n| n.try_into().ok());
            let first = special_of(specials, at("startDate")?, count)?;
            Some(Extra { anilist: id, first, episodes: in_a_row(specials, first, count, at("endDate")) })
        }).collect();
        let mut parts: Vec<Part> = vec![];
        // Onde a temporada lançada antes termina, pelas contas do AniList.
        let mut follows: Option<(u16, u16)> = None;
        for e in mine {
            let count: Option<u16> = known(e.anilist).and_then(|m| m["episodes"].as_u64()?.try_into().ok());
            let listed = seasons.iter().find(|(n, ..)| Some(*n) == e.season);
            let start = match (fixed.get(&e.anilist), listed) {
                (Some(start), _) => Some(*start),
                // O que ainda não estreou cairia depois do fim da temporada.
                (None, Some((season, first, all))) => (e.before < *all).then(|| (*season, first + e.before)),
                // O TMDB às vezes junta temporadas depois de a lista ser feita: esta continua a anterior, se couber.
                (None, None) => follows.filter(|(season, first)| {
                    seasons.iter().any(|(n, start, all)| n == season && count.is_some_and(|c| first + c <= start + all))
                }),
            };
            follows = start.zip(count).map(|((season, first), count)| (season, first + count));
            let Some((season, first)) = start else { continue };
            let name = known(e.anilist).and_then(|m| m["title"]["english"].as_str().or(m["title"]["romaji"].as_str())).map(Into::into);
            let romaji = known(e.anilist).and_then(|m| m["title"]["romaji"].as_str()).map(Into::into);
            parts.push(Part { anilist: e.anilist, name, romaji, episodes: None, season, first, aired: e.aired.filter(|n| *n > 0), aired_before: e.aired_before });
        }
        parts.sort_by_key(|p| (p.season, p.first));
        parts.dedup_by_key(|p| (p.season, p.first));
        for i in 0..parts.len() {
            let (season, first) = (parts[i].season, parts[i].first);
            let end = match parts.get(i + 1) {
                Some(next) if next.season == season => Some(next.first),
                _ => seasons.iter().find(|s| s.0 == season).map(|(_, start, count)| start + count),
            };
            parts[i].episodes = end.and_then(|end| end.checked_sub(first)).filter(|n| *n > 0);
        }
        (parts, extras)
    }

    pub fn numbering(&self, series: u32) -> Option<Numbering> { self.choices.lock().unwrap().get(&series).and_then(|c| c.numbering) }

    fn choose(&self, series: u32, chosen: Chosen) -> Result<()> {
        let mut choices = self.choices.lock().unwrap();
        let mut new = choices.clone();
        let choice = new.entry(series).or_default();
        if chosen.numbering.is_some() { choice.numbering = chosen.numbering; }
        if let Some(s) = chosen.start { choice.starts.insert(s.anilist, (s.season, s.first)); }
        let tmp = self.data.join("numbering.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&new)?)?;
        std::fs::rename(tmp, self.data.join("numbering.json"))?;
        *choices = new;
        Ok(())
    }
}

impl Queue {
    /// Guarda como os arquivos de uma série vêm numerados, ou onde uma parte dela começa de verdade.
    pub fn choose_numbering(&self, series: u32, chosen: Chosen) -> Result<(), ApiError> {
        if chosen.start.as_ref().is_some_and(|s| s.first == 0) { return Err(ApiError(StatusCode::BAD_REQUEST, "o primeiro episódio é o 1".into())); }
        Ok(self.anime.choose(series, chosen)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specials_are_told_by_the_day_they_came_out() {
        assert_eq!((day(1970, 1, 1), day(2000, 3, 1), day(2024, 2, 29)), (0, 11_017, 19_782));
        let all = [(1, 100), (2, 100), (7, 200), (8, 201), (9, 300)];
        assert_eq!(special_of(&all, 300, Some(1)), Some(9));
        assert_eq!(special_of(&all, 301, None), Some(9), "o fuso muda o dia");
        assert_eq!(special_of(&all, 200, Some(2)), Some(7));
        assert_eq!(special_of(&all, 100, Some(1)), None, "dois no mesmo dia");
        assert_eq!(special_of(&all, 250, Some(1)), None);
        assert_eq!(in_a_row(&all, 7, Some(3), Some(300)), 3);
        assert_eq!(in_a_row(&all, 7, Some(3), Some(400)), 1, "há outra coisa no meio");
        assert_eq!((in_a_row(&all, 7, None, Some(200)), in_a_row(&all, 7, Some(0), None)), (1, 1));
    }
}
