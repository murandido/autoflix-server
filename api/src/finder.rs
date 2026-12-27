//! Procura legendas em português do Brasil no OpenSubtitles.com e, como reserva, no SubDL.
use crate::{ApiError, convert_queue::VersionStatus, jobs::{Job, Queue, Status}, media::{Audio, Media}, net, subtitles::{self, Tags}, versions::Kind};
use anyhow::{Context, Result, ensure};
use axum::http::StatusCode;
use futures_util::StreamExt;
use reqwest::{RequestBuilder, Response, header::USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, io::{Read, Seek, SeekFrom}, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{Duration, Instant}};
use url::Url;

pub const LANGUAGE: &str = "pt-BR";
/// As duas APIs pedem que o programa se identifique; o nome não precisa dizer quem usa.
const AGENT: &str = "subtitle-client v1.0";
const MAX_FILE: u64 = 8 << 20;
/// Cada tentativa gasta um dos poucos downloads do dia.
const TRIES: usize = 3;
/// Quando o serviço não diz até quando vale o limite.
const PAUSE: Duration = Duration::from_secs(3 * 3600);
/// Depois disso, uma busca que nunca deu certo não vai dar mais.
const GIVE_UP: u64 = 7 * 24 * 3600 * 1000;

/// Endereços e chaves; sem chave nenhuma, não há busca.
#[derive(Clone, Default)]
pub struct Access {
    pub opensubtitles: String,
    pub opensubtitles_key: Option<String>,
    /// Usuário e senha: com a conta, o limite diário é maior.
    pub opensubtitles_login: Option<(String, String)>,
    pub subdl: String,
    pub subdl_files: String,
    pub subdl_key: Option<String>,
}

/// Como está a busca automática de uma importação.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lookup {
    Waiting,
    /// O limite de downloads do dia acabou; tenta de novo depois.
    Limited,
    Added,
    /// O vídeo já traz português, no áudio ou na legenda.
    Unneeded,
    Missing,
}
impl Lookup { fn pending(self) -> bool { matches!(self, Self::Waiting | Self::Limited) } }

/// O que se sabe do vídeo que precisa de legenda.
#[derive(Default)]
struct Wanted { tmdb: Option<u32>, title: String, year: Option<u16>, episode: Option<(u16, u16)>, hash: Option<String>, release: Option<String> }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Source { #[serde(rename = "OpenSubtitles")] OpenSubtitles, #[serde(rename = "SubDL")] SubDl }

/// Uma legenda oferecida por um dos serviços.
#[derive(Clone, Debug, Serialize)]
pub struct Candidate {
    /// O que o serviço precisa para entregar esta.
    pub id: String,
    pub source: Source,
    pub release: String,
    pub downloads: Option<u64>,
    /// Feita para este arquivo exato.
    pub exact: bool,
    pub sdh: bool,
    /// O quanto o nome combina com o do arquivo.
    #[serde(skip)]
    kinship: i32,
}

#[derive(Debug)]
enum Trouble { Limit, Refused, Down, /** Veio, mas sem a legenda deste vídeo. */ Useless }
impl Trouble {
    fn told(self, source: Source) -> ApiError {
        let name = match source { Source::OpenSubtitles => "OpenSubtitles", Source::SubDl => "SubDL" };
        match self {
            Trouble::Limit => ApiError(StatusCode::TOO_MANY_REQUESTS, format!("o limite diário de legendas do {name} acabou; tente mais tarde")),
            Trouble::Refused => ApiError(StatusCode::BAD_GATEWAY, format!("o {name} recusou a chave ou a conta deste servidor")),
            Trouble::Useless => ApiError(StatusCode::BAD_GATEWAY, "esta opção não traz a legenda deste vídeo; escolha outra".into()),
            Trouble::Down => ApiError(StatusCode::BAD_GATEWAY, format!("o {name} não respondeu; tente daqui a pouco")),
        }
    }
}
/// O endereço pode levar a chave, e não vai para o log.
fn down(e: reqwest::Error) -> Trouble { tracing::warn!("busca de legendas: {:?}", e.without_url()); Trouble::Down }

struct Session { token: String, base: String }

pub struct Finder {
    access: Access,
    /// Para as APIs: não segue desvios, que levariam a chave a outro endereço.
    api: reqwest::Client,
    /// Para os arquivos: só endereços públicos.
    files: reqwest::Client,
    allow_private: bool,
    session: tokio::sync::Mutex<Option<Session>>,
    /// Até quando o OpenSubtitles não entrega mais nada.
    paused: Mutex<Option<Instant>>,
}

impl Finder {
    pub fn new(access: Access, allow_private: bool) -> Result<Self> {
        let api = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(30)).build()?;
        Ok(Self { access, api, files: net::download_client(allow_private)?, allow_private, session: Default::default(), paused: Mutex::default() })
    }

    pub fn on(&self) -> bool { self.access.opensubtitles_key.is_some() || self.access.subdl_key.is_some() }

    fn paused(&self) -> bool { self.paused.lock().unwrap().is_some_and(|until| until > Instant::now()) }

    async fn search(&self, source: Source, w: &Wanted) -> Result<Vec<Candidate>, Trouble> {
        let mut found = match source { Source::OpenSubtitles => self.search_opensubtitles(w).await?, Source::SubDl => self.search_subdl(w).await? };
        sort(&mut found, w.release.as_deref());
        Ok(found)
    }

    async fn search_opensubtitles(&self, w: &Wanted) -> Result<Vec<Candidate>, Trouble> {
        let Some(key) = &self.access.opensubtitles_key else { return Ok(vec![]) };
        let text = |n: u64| Some(n.to_string());
        let tmdb = w.tmdb.and_then(|n| text(n.into()));
        let (series, film) = if w.episode.is_some() { (tmdb, None) } else { (None, tmdb) };
        // Fora da ordem alfabética, o serviço responde com um desvio.
        let query: Vec<_> = [
            ("ai_translated", Some("exclude".into())),
            ("episode_number", w.episode.and_then(|(_, e)| text(e.into()))),
            ("foreign_parts_only", Some("exclude".into())),
            ("languages", Some(LANGUAGE.to_lowercase())),
            ("moviehash", w.hash.clone()),
            ("parent_tmdb_id", series),
            ("query", w.tmdb.is_none().then(|| w.title.to_lowercase())),
            ("season_number", w.episode.and_then(|(s, _)| text(s.into()))),
            ("tmdb_id", film),
            ("year", w.year.filter(|_| w.tmdb.is_none() && w.episode.is_none()).and_then(|y| text(y.into()))),
        ].into_iter().filter_map(|(k, v)| Some((k, v?))).collect();
        let res = self.api.get(format!("{}/subtitles", self.access.opensubtitles)).query(&query).header("Api-Key", key).header(USER_AGENT, AGENT).send().await.map_err(down)?;
        let answer: Value = checked(res)?.json().await.map_err(down)?;
        Ok(answer["data"].as_array().into_iter().flatten().filter_map(|d| read_opensubtitles(&d["attributes"], w)).collect())
    }

    async fn search_subdl(&self, w: &Wanted) -> Result<Vec<Candidate>, Trouble> {
        let Some(key) = &self.access.subdl_key else { return Ok(vec![]) };
        let mut query = vec![("api_key", key.clone()), ("languages", "BR_PT".into()), ("subs_per_page", "30".into()), ("releases", "1".into()),
            ("type", if w.episode.is_some() { "tv" } else { "movie" }.into())];
        query.push(match w.tmdb { Some(id) => ("tmdb_id", id.to_string()), None => ("film_name", plain(&w.title)) });
        if let Some((s, e)) = w.episode { query.extend([("season_number", s.to_string()), ("episode_number", e.to_string())]); }
        let res = self.api.get(format!("{}/subtitles", self.access.subdl)).query(&query).header(USER_AGENT, AGENT).send().await.map_err(down)?;
        // Um título que ele não conhece também vem como erro.
        if res.status() == StatusCode::NOT_FOUND { return Ok(vec![]); }
        let answer: Value = checked(res)?.json().await.map_err(down)?;
        Ok(answer["subtitles"].as_array().into_iter().flatten().filter_map(|s| read_subdl(s, w)).collect())
    }

    /// O formato e o conteúdo de uma legenda encontrada.
    async fn fetch(&self, id: &str, episode: Option<(u16, u16)>) -> Result<(String, Vec<u8>), (Source, Trouble)> {
        match id.split_once(':') {
            Some(("os", file)) => self.fetch_opensubtitles(file).await.map(|b| ("srt".into(), b)).map_err(|e| (Source::OpenSubtitles, e)),
            Some(("subdl", path)) => self.fetch_subdl(path, episode).await.map_err(|e| (Source::SubDl, e)),
            _ => Err((Source::OpenSubtitles, Trouble::Down)),
        }
    }

    async fn fetch_opensubtitles(&self, file: &str) -> Result<Vec<u8>, Trouble> {
        let key = self.access.opensubtitles_key.as_ref().ok_or(Trouble::Refused)?;
        let file: u64 = file.parse().map_err(|_| Trouble::Down)?;
        if self.paused() { return Err(Trouble::Limit); }
        let mut session = self.session.lock().await;
        for fresh in [false, true] {
            if (fresh || session.is_none()) && let Some(login) = &self.access.opensubtitles_login { *session = Some(self.log_in(key, login).await?); }
            let base = session.as_ref().map_or(&self.access.opensubtitles, |s| &s.base);
            let mut req = self.api.post(format!("{base}/download")).header("Api-Key", key).header(USER_AGENT, AGENT).header("Accept", "application/json");
            if let Some(s) = &*session { req = req.bearer_auth(&s.token); }
            let res = req.json(&json!({ "file_id": file, "sub_format": "srt" })).send().await.map_err(down)?;
            // A sessão venceu: entra de novo, uma vez.
            if res.status() == StatusCode::UNAUTHORIZED && !fresh && session.is_some() { continue; }
            if res.status() == StatusCode::NOT_ACCEPTABLE {
                *self.paused.lock().unwrap() = Some(Instant::now() + PAUSE);
                return Err(Trouble::Limit);
            }
            let answer: Value = checked(res)?.json().await.map_err(down)?;
            let link = Url::parse(answer["link"].as_str().ok_or(Trouble::Down)?).map_err(|_| Trouble::Down)?;
            return self.take(&link).await;
        }
        Err(Trouble::Refused)
    }

    async fn log_in(&self, key: &str, (username, password): &(String, String)) -> Result<Session, Trouble> {
        let res = self.api.post(format!("{}/login", self.access.opensubtitles)).header("Api-Key", key).header(USER_AGENT, AGENT)
            .json(&json!({ "username": username, "password": password })).send().await.map_err(down)?;
        let answer: Value = checked(res)?.json().await.map_err(down)?;
        // Contas pagas usam outro endereço; a senha e o token só vão para os do próprio serviço.
        let own = answer["base_url"].as_str().filter(|h| h.ends_with(".opensubtitles.com") && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'));
        Ok(Session { token: answer["token"].as_str().ok_or(Trouble::Refused)?.into(), base: own.map_or(self.access.opensubtitles.clone(), |h| format!("https://{h}/api/v1")) })
    }

    async fn fetch_subdl(&self, path: &str, episode: Option<(u16, u16)>) -> Result<(String, Vec<u8>), Trouble> {
        let key = self.access.subdl_key.as_ref().ok_or(Trouble::Refused)?;
        if !is_subdl_path(path) { return Err(Trouble::Down); }
        let url = format!("{}{path}", self.access.subdl_files);
        let res = self.api.get(&url).header("x-api-key", key).header(USER_AGENT, AGENT).send().await.map_err(down)?;
        let bytes = match res.headers().get("location").and_then(|l| l.to_str().ok()).filter(|_| res.status().is_redirection()) {
            Some(to) => self.take(&res.url().join(to).map_err(|_| Trouble::Down)?).await?,
            None => body(checked(res)?).await?,
        };
        tokio::task::spawn_blocking(move || unpack(bytes, episode)).await.ok().flatten().ok_or(Trouble::Useless)
    }

    async fn take(&self, link: &Url) -> Result<Vec<u8>, Trouble> {
        net::check_url(link, self.allow_private).map_err(|_| Trouble::Down)?;
        let req: RequestBuilder = self.files.get(link.clone()).header(USER_AGENT, AGENT).timeout(Duration::from_secs(60));
        body(checked(req.send().await.map_err(down)?)?).await
    }
}

fn checked(res: Response) -> Result<Response, Trouble> {
    match res.status() {
        s if s.is_success() => Ok(res),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::PAYMENT_REQUIRED => Err(Trouble::Refused),
        StatusCode::NOT_ACCEPTABLE => Err(Trouble::Limit),
        s => { tracing::warn!("busca de legendas: resposta {s}"); Err(Trouble::Down) }
    }
}

async fn body(res: Response) -> Result<Vec<u8>, Trouble> {
    let (mut all, mut stream) = (vec![], res.bytes_stream());
    while let Some(piece) = stream.next().await {
        all.extend_from_slice(&piece.map_err(down)?);
        if all.len() as u64 > MAX_FILE { return Err(Trouble::Down); }
    }
    Ok(all)
}

fn read_opensubtitles(a: &Value, w: &Wanted) -> Option<Candidate> {
    let yes = |k: &str| a[k] == true;
    if yes("ai_translated") || yes("machine_translated") || yes("foreign_parts_only") { return None; }
    // Um filme em dois CDs não serve para um arquivo só.
    let [file] = a["files"].as_array()?.as_slice() else { return None };
    let (exact, about) = (yes("moviehash_match"), &a["feature_details"]);
    let other = |k: &str, mine: u16| about[k].as_u64().is_some_and(|n| n != u64::from(mine));
    if !exact && w.episode.is_some_and(|(s, e)| other("season_number", s) || other("episode_number", e)) { return None; }
    Some(Candidate {
        id: format!("os:{}", file["file_id"].as_u64()?), source: Source::OpenSubtitles, exact, sdh: yes("hearing_impaired"), kinship: 0,
        release: a["release"].as_str().filter(|r| !r.trim().is_empty()).or(file["file_name"].as_str()).unwrap_or_default().trim().into(),
        downloads: a["download_count"].as_u64(),
    })
}

fn read_subdl(s: &Value, w: &Wanted) -> Option<Candidate> {
    if s["ai_translated"] == true { return None; }
    // O endereço vem com a chave deste servidor, que não pode chegar ao app.
    let path = s["url"].as_str()?.split('?').next().filter(|p| is_subdl_path(p))?;
    if let Some((season, episode)) = w.episode {
        let number = |k: &str| s[k].as_u64().filter(|n| *n > 0);
        let episode = u64::from(episode);
        if number("season").is_some_and(|n| n != u64::from(season)) { return None; }
        let inside = match (number("episode_from"), number("episode_end")) { (Some(a), Some(b)) if b > a => Some((a..=b).contains(&episode)), _ => None };
        if !inside.unwrap_or_else(|| number("episode").is_none_or(|n| n == episode)) { return None; }
        // Alguns se dizem da temporada inteira, mas o nome conta de qual episódio são.
        if inside.is_none() && s["name"].as_str().and_then(numbered).is_some_and(|(_, n)| u64::from(n) != episode) { return None; }
    }
    let release = s["release_name"].as_str().or(s["name"].as_str()).unwrap_or_default().trim().to_string();
    if release.to_lowercase().contains("forced") { return None; }
    Some(Candidate { id: format!("subdl:{path}"), source: Source::SubDl, release, downloads: None, exact: false, sdh: s["hi"] == true || s["hi"] == 1, kinship: 0 })
}

/// O caminho volta do app: só vale o que tem a cara dos que o serviço dá.
fn is_subdl_path(p: &str) -> bool {
    p.starts_with("/subtitle/") && !p.contains("..") && p.chars().all(|c| c.is_ascii_alphanumeric() || "/-_.".contains(c))
}

/// O título sem os caracteres que o SubDL recusa.
fn plain(title: &str) -> String {
    title.split(|c: char| "<>{}[]'\"\\`´’;/".contains(c)).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ")
}

/// A legenda de dentro do zip; num pacote de temporada, a do episódio.
fn unpack(bytes: Vec<u8>, episode: Option<(u16, u16)>) -> Option<(String, Vec<u8>)> {
    if !bytes.starts_with(b"PK") { return Some(("srt".into(), bytes)); }
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).ok()?;
    let mut all: Vec<(String, usize)> = (0..zip.len()).filter_map(|i| Some((zip.by_index_raw(i).ok()?.name().ok()?.to_string(), i))).collect();
    all.retain(|(n, _)| extension(n).is_some_and(|e| ["srt", "ass", "ssa", "vtt"].contains(&&*e)));
    all.sort();
    let (name, at) = match episode {
        Some(wanted) => all.iter().find(|(n, _)| numbered(n) == Some(wanted)).or(all.first().filter(|(n, _)| all.len() == 1 && numbered(n).is_none()))?,
        None => all.first()?,
    };
    let mut out = vec![];
    zip.by_index(*at).ok()?.take(MAX_FILE).read_to_end(&mut out).ok()?;
    Some((extension(name)?, out))
}
fn extension(name: &str) -> Option<String> { Some(name.rsplit_once('.')?.1.to_ascii_lowercase()) }

/// O `S01E02` ou `1x02` de um nome.
fn numbered(name: &str) -> Option<(u16, u16)> {
    words(name).find_map(|w| {
        let (s, e) = w.strip_prefix('s').and_then(|w| w.split_once('e')).or_else(|| w.split_once('x'))?;
        Some((s.parse().ok()?, e.split('e').next()?.parse().ok()?))
    })
}

fn words(name: &str) -> impl Iterator<Item = String> + '_ { name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase) }

/// O que muda os tempos de uma legenda: de onde o vídeo saiu, o corte e quem o lançou.
fn kinship(a: &str, b: &str) -> i32 {
    let (a, b): (Vec<_>, Vec<_>) = (words(a).collect(), words(b).collect());
    let source = |w: &[String]| w.iter().find_map(|w| Some(match w.as_str() {
        "bluray" | "bdrip" | "brrip" | "bdremux" | "blu" => 1,
        "web" | "webrip" | "webdl" | "amzn" | "nf" | "dsnp" | "hmax" => 2,
        "hdtv" | "hdtvrip" => 3,
        "dvdrip" | "dvd" => 4,
        "cam" | "hdcam" | "telesync" | "hdts" => 5,
        _ => return None,
    }));
    let origin = match (source(&a), source(&b)) { (Some(x), Some(y)) if x == y => 3, (Some(_), Some(_)) => -3, _ => 0 };
    let cuts = ["extended", "imax", "remastered", "unrated", "theatrical", "directors", "redux"];
    let cut = -4 * cuts.iter().filter(|c| a.iter().any(|w| w == *c) != b.iter().any(|w| w == *c)).count() as i32;
    let group = |w: &[String]| w.iter().rev().find(|w| !["mkv", "mp4", "srt"].contains(&w.as_str())).cloned();
    origin + cut + if group(&a) == group(&b) { 4 } else { 0 }
}

fn sort(found: &mut [Candidate], release: Option<&str>) {
    if let Some(r) = release { for c in found.iter_mut() { c.kinship = kinship(r, &c.release); } }
    found.sort_by_key(|c| std::cmp::Reverse((c.exact, c.kinship, !c.sdh, c.downloads)));
}

/// O código que os sites de legenda usam para reconhecer um arquivo: o tamanho somado ao começo e ao fim.
fn hash(file: &Path) -> std::io::Result<Option<String>> {
    const EDGE: u64 = 64 << 10;
    let mut f = std::fs::File::open(file)?;
    let size = f.metadata()?.len();
    if size < EDGE * 2 { return Ok(None); }
    let (mut sum, mut edge) = (size, vec![0; EDGE as usize]);
    for at in [0, size - EDGE] {
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut edge)?;
        for n in edge.chunks_exact(8) { sum = sum.wrapping_add(u64::from_le_bytes(n.try_into().unwrap())); }
    }
    Ok(Some(format!("{sum:016x}")))
}

/// Uma legenda de outro corte acaba longe do fim do vídeo.
fn fits(text: &str, duration: Option<f64>) -> bool {
    let seconds = |t: &str| t.split_whitespace().next()?.replace(',', ".").split(':').try_fold(0.0, |all, n| Some(all * 60.0 + n.parse::<f64>().ok()?));
    let last = text.lines().filter_map(|l| seconds(l.split_once("-->")?.1)).fold(0.0, f64::max);
    duration.is_none_or(|d| last == 0.0 || (d * 0.5..d + 120.0).contains(&last))
}

pub fn is_portuguese(language: &str) -> bool {
    let l = language.to_ascii_lowercase();
    ["por", "pt", "pob", "ptb", "pt-br"].contains(&l.as_str())
}

/// Uma legenda completa em português, já ao lado do vídeo.
fn has_portuguese(video: &Path) -> bool {
    let names = video.parent().map(subtitles::names_in).unwrap_or_default();
    subtitles::sidecars(&names, video).iter().any(|s| !s.forced && s.language.as_deref().is_some_and(is_portuguese))
}

impl Job {
    /// O nome com que o vídeo foi lançado, que o da biblioteca não guarda.
    fn released_as(&self) -> Option<String> {
        let link = || Some(self.url.as_ref()?.path_segments()?.next_back()?.replace("%20", " "));
        let file = |t: &crate::torrents::Torrent| t.name.rsplit('/').next().unwrap_or_default().to_string();
        self.release.clone().or_else(|| self.torrent.as_ref().map(file)).or_else(link)
    }
}

impl Queue {
    /// Se uma importação que acabou de chegar precisa de legenda.
    pub fn lookup_for(&self, job: &Job, dest: &Path) -> Option<Lookup> {
        let (Media::Movie { audio, .. } | Media::Episode { audio, .. }) = &job.media;
        (self.finder.on() && *audio != Some(Audio::Dubbed) && !has_portuguese(&self.cfg.library.join(dest))).then_some(Lookup::Waiting)
    }

    pub async fn run_lookups(self: Arc<Self>) {
        if !self.finder.on() { return; }
        // Quando tentar de novo as que não deram certo.
        let mut later: HashMap<String, Instant> = HashMap::new();
        loop {
            let next = {
                let jobs = self.jobs.lock().unwrap();
                later.retain(|id, at| jobs.contains_key(id) && *at > Instant::now());
                jobs.values().map(|e| &e.job).filter(|j| j.status == Status::Done && j.lookup.is_some_and(Lookup::pending) && !later.contains_key(&j.id))
                    .min_by_key(|j| j.created_at).cloned()
            };
            let Some(job) = next else {
                tokio::select! { _ = self.wake_lookups.notified() => {} _ = tokio::time::sleep(self.cfg.retry * 2) => {} }
                continue;
            };
            self.library_mounted().await;
            let end = match self.look_up(&job).await {
                Ok(end) => end,
                Err(e) => { tracing::warn!(id = job.id, "legenda não procurada: {e:#}"); Lookup::Waiting }
            };
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
            let end = if end.pending() && now.saturating_sub(job.created_at) > GIVE_UP { Lookup::Missing } else { end };
            if end.pending() { later.insert(job.id.clone(), Instant::now() + self.cfg.retry * 120); }
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(e) = jobs.get_mut(&job.id) { e.job.lookup = Some(end); }
            if let Err(e) = self.save(&jobs) { tracing::error!("não salvei a fila: {e:#}"); }
        }
    }

    async fn look_up(self: &Arc<Self>, job: &Job) -> Result<Lookup> {
        let video = self.cfg.library.join(job.path.as_deref().context("sem arquivo")?);
        let probe = match &self.cfg.converter { Some(base) => self.probe(base, &video).await?, None => None };
        if let Some(p) = &probe {
            let spoken = !p.audio_languages.is_empty() && p.audio_languages.iter().all(|l| is_portuguese(l));
            if spoken || p.subtitle_languages.iter().any(|l| is_portuguese(l)) { return Ok(Lookup::Unneeded); }
        }
        let duration = probe.map(|p| p.duration);
        let wanted = wanted(&job.media, job.ids.as_ref().and_then(|i| i.tmdb), job.released_as(), &video).await;
        let (mut end, mut tries) = (Lookup::Missing, 0);
        for source in [Source::OpenSubtitles, Source::SubDl] {
            let found = match self.finder.search(source, &wanted).await {
                Ok(found) => found,
                Err(e) => { tracing::warn!("{source:?} não procurou: {e:?}"); end = Lookup::Waiting; continue }
            };
            // Achada só pelo nome, poderia ser de outro título.
            for c in found.iter().filter(|c| c.exact || wanted.tmdb.is_some()) {
                if tries == TRIES { break; }
                match self.finder.fetch(&c.id, wanted.episode).await {
                    Ok((format, bytes)) => {
                        tries += 1;
                        let tags = Tags { language: LANGUAGE.into(), forced: false, sdh: false, format };
                        let Some(text) = subtitles::text(&bytes, &tags).filter(|t| fits(t, duration)) else { continue };
                        return self.shelve_found(&job.id, &tags, &text).await;
                    }
                    Err((_, Trouble::Useless)) => tries += 1,
                    Err((_, Trouble::Limit)) => { end = Lookup::Limited; break }
                    Err((_, e)) => { tracing::warn!("{source:?} não entregou: {e:?}"); end = Lookup::Waiting; break }
                }
            }
        }
        Ok(end)
    }

    async fn shelve_found(self: &Arc<Self>, id: &str, tags: &Tags, text: &str) -> Result<Lookup> {
        // O arquivo pode ter mudado de nome, ou ganhado uma legenda, durante a busca.
        let Some(job) = self.get(id) else { return Ok(Lookup::Missing) };
        let path = job.path.context("sem arquivo")?;
        let video = self.cfg.library.join(&path);
        ensure!(video.exists(), "o vídeo não está mais na biblioteca");
        if has_portuguese(&video) { return Ok(Lookup::Unneeded); }
        let own = |k: &Kind| job.versions.iter().any(|v| v.kind == *k && v.status != VersionStatus::Skipped);
        // Primeiro o original: uma cópia que ficar pronta agora leva a legenda dele.
        let copies = Kind::ALL.iter().filter(|k| own(k)).map(|k| self.cfg.library.join(job.media.version_path(&path, *k)));
        self.write_subtitle(std::iter::once(video).chain(copies).collect(), tags, text).await?;
        tracing::info!(id, "legenda encontrada");
        Ok(Lookup::Added)
    }

    /// O vídeo pedido, se é mesmo do item, com o que ajuda a achar a legenda dele.
    async fn wanted_by(&self, item: &str, file: &Path) -> Result<Wanted, ApiError> {
        if !self.finder.on() { return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "falta a chave do OpenSubtitles ou do SubDL neste servidor".into())); }
        let (media, mut tmdb, series) = self.known_as(item, file).await?.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "o servidor não achou este vídeo na biblioteca".into()))?;
        if let Some(series) = series { tmdb = self.jellyfin.items(&[("ids", &series)]).await?.first().and_then(crate::library::tmdb_of); }
        let release = self.jobs.lock().unwrap().values().find(|e| e.job.path.as_deref() == Some(file)).and_then(|e| e.job.released_as());
        Ok(wanted(&media, tmdb, release, &self.cfg.library.join(file)).await)
    }

    /// Tudo o que há para um vídeo, o mais provável primeiro.
    pub async fn find_subtitles(&self, item: &str, file: &Path) -> Result<Vec<Candidate>, ApiError> {
        let w = self.wanted_by(item, file).await?;
        let (a, b) = tokio::join!(self.finder.search(Source::OpenSubtitles, &w), self.finder.search(Source::SubDl, &w));
        let mut all = match (a, b) {
            (Ok(a), Ok(b)) => [a, b].concat(),
            // Um fora do ar não esconde o que o outro achou.
            (Ok(a), Err(e)) => if a.is_empty() { return Err(e.told(Source::SubDl)) } else { a },
            (Err(e), Ok(b)) => if b.is_empty() { return Err(e.told(Source::OpenSubtitles)) } else { b },
            (Err(e), Err(_)) => return Err(e.told(Source::OpenSubtitles)),
        };
        sort(&mut all, w.release.as_deref());
        Ok(all)
    }

    pub async fn take_subtitle(self: &Arc<Self>, item: &str, file: &Path, id: &str) -> Result<(), ApiError> {
        let (media, ..) = self.known_as(item, file).await?.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "o servidor não achou este vídeo na biblioteca".into()))?;
        let (format, bytes) = self.finder.fetch(id, episode_of(&media)).await.map_err(|(source, e)| e.told(source))?;
        self.add_subtitle(item, file, &Tags { language: LANGUAGE.into(), forced: false, sdh: false, format }, &bytes).await?;
        // Quem escolheu à mão não espera mais pela busca automática.
        let mut jobs = self.jobs.lock().unwrap();
        for e in jobs.values_mut().filter(|e| e.job.path.as_deref() == Some(file) && e.job.lookup.is_some()) { e.job.lookup = Some(Lookup::Added); }
        Ok(self.save(&jobs)?)
    }
}

fn episode_of(media: &Media) -> Option<(u16, u16)> { match media { Media::Episode { season, episode, .. } => Some((*season, *episode)), _ => None } }

async fn wanted(media: &Media, tmdb: Option<u32>, release: Option<String>, video: &Path) -> Wanted {
    let (Media::Movie { title, year, .. } | Media::Episode { title, year, .. }) = media;
    let video: PathBuf = video.into();
    let hash = tokio::task::spawn_blocking(move || hash(&video)).await.ok().and_then(Result::ok).flatten();
    Wanted { tmdb, title: title.clone(), year: *year, episode: episode_of(media), hash, release }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_adds_the_size_and_both_ends() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("v");
        let mut bytes = vec![0u8; 200_000];
        bytes[0] = 5; bytes[199_992] = 7; bytes[100_000] = 9;
        std::fs::write(&f, &bytes).unwrap();
        assert_eq!(hash(&f).unwrap().unwrap(), format!("{:016x}", 200_000 + 5 + 7), "o meio não conta");
        std::fs::write(&f, b"pequeno").unwrap();
        assert_eq!(hash(&f).unwrap(), None);
    }

    #[test]
    fn the_same_release_comes_first() {
        let mine = "Filme.2010.1080p.BluRay.x264-SPARKS.mkv";
        let c = |release: &str, exact, sdh, downloads| Candidate { id: String::new(), source: Source::OpenSubtitles, release: release.into(), downloads: Some(downloads), exact, sdh, kinship: 0 };
        let mut all = [c("Filme.2010.WEB-DL.H264-NTb", false, false, 9000), c("Filme.2010.Extended.BluRay.x264-SPARKS", false, false, 800), c("Filme.2010.720p.BluRay.x264-SPARKS", false, false, 10),
            c("Filme.BRRip-Outro", false, true, 70), c("Filme.BRRip-Outro", false, false, 60), c("qualquer", true, false, 1)];
        sort(&mut all, Some(mine));
        assert_eq!(all.iter().map(|c| c.downloads.unwrap()).collect::<Vec<_>>(), [1, 10, 800, 60, 70, 9000]);
    }

    #[test]
    fn season_packs_give_the_right_episode() {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
        for (n, t) in [("Dark.S01E01.srt", "um"), ("Dark.S01E02.ass", "dois"), ("leia.txt", "x")] {
            zip.start_file(n, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(t.as_bytes()).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        assert_eq!(unpack(bytes.clone(), Some((1, 2))).unwrap(), ("ass".into(), b"dois".to_vec()));
        assert_eq!(unpack(bytes, Some((1, 3))), None);
        assert_eq!(unpack(b"1\n".to_vec(), None).unwrap().0, "srt");
        assert_eq!((numbered("dark 1x03 web"), numbered("Dark.2160p.x265")), (Some((1, 3)), None));
    }

    #[test]
    fn a_subtitle_of_another_cut_is_refused() {
        let ends = |t: &str| format!("1\n00:00:01,000 --> {t}\nOi\n");
        assert!(fits(&ends("01:55:00,000"), Some(7200.0)) && fits(&ends("00:10:00,000"), None));
        assert!(!fits(&ends("00:50:00,000"), Some(7200.0)) && !fits(&ends("02:10:00,000"), Some(7200.0)));
    }

    #[test]
    fn only_paths_of_the_service_are_asked_for() {
        assert!(is_subdl_path("/subtitle/3197651-3213944.zip"));
        for p in ["//outro.com/x", "/subtitle/../x", "/subtitle/a?b", "/subtitle/@h"] { assert!(!is_subdl_path(p), "{p}"); }
    }
}
