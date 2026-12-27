//! Séries acompanhadas: vê o que já foi ao ar e falta na biblioteca, procura, escolhe e importa sozinho.
//! A escolha é do `release.rs`; o download e a importação são os mesmos de quando alguém escolhe à mão.
use crate::{ApiError, NewImport, anime::Part, jobs::{Job, Queue, Status}, media::{self, Audio, Media}, release::{Aired, Target, Voice, Wish}, tmdb::{Ids, TitleKind, day_of, number}, torrents::{Pick, Release, Wanted, plain}, versions::Kind};
use anyhow::{Context, Result};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, HashMap, HashSet}, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{Instant, SystemTime, UNIX_EPOCH}};
use tokio::sync::Notify;

/// Em voltas do laço (`follow_every`): quanto um download pode ficar parado, sem nada ou já com um
/// pedaço, e por quanto tempo uma opção que não serviu fica de lado.
const DEAD: u32 = 36;
const STUCK: u32 = 144;
const ASIDE: u32 = 432;
const FAILED: u32 = 4320;
/// Quantas buscas por volta, e quantas opções abrir em cada uma. Os sites não são nossos.
const SEARCHES: usize = 6;
const OPTIONS: usize = 4;
/// Em voltas do vigia dos torrents, quanto esperar para saber o que há dentro de um.
const LOOK: u32 = 45;

/// De onde começar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Start { /** Só o que ainda vai ao ar. */ Next, /** Da temporada atual em diante. */ Season, /** Tudo que falta. */ All }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Choice {
    pub voice: Voice,
    #[serde(default = "full")] pub quality: u16,
    pub start: Start,
    #[serde(default)] pub versions: Vec<Kind>,
    #[serde(default)] pub prefer_pc: bool,
}
fn full() -> u16 { 1080 }

/// Por que um episódio ainda não veio.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why { /** Ninguém tem ainda. */ Missing, /** Só com o outro áudio. */ OtherAudio, /** O que há não abriu ou não presta. */ Unusable, /** Os sites não responderam. */ Silent }

/// O que já se fez por um episódio.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Attempt {
    season: u16, episode: u16,
    /// Já esteve na biblioteca: se sair de lá, foi porque alguém quis.
    got: bool,
    /// Alguém cancelou o download: não insistir.
    skip: bool,
    searches: u32,
    /// Quando procurar de novo, em milissegundos.
    next: u64,
    why: Option<Why>,
    job: Option<String>,
    /// De qual opção veio a importação em curso.
    from: String,
    /// As opções que não serviram, e até quando.
    refused: HashMap<String, u64>,
}

/// Um episódio que se quer, já lançado ou não.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Planned { season: u16, episode: u16, name: String, date: Option<String> }

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Follow {
    series: u32, title: String, poster: Option<String>, choice: Choice, since: u64,
    /// O que o `start` quis dizer no dia em que foi escolhido: a primeira temporada e o primeiro dia.
    from_season: u16, from_day: i64,
    #[serde(default)] attempts: Vec<Attempt>,
    /// O que faltava na última conferida.
    #[serde(default)] planned: Vec<Planned>,
    #[serde(default)] ended: bool,
    #[serde(default)] checked: Option<u64>,
}

impl Follow {
    fn attempt(&mut self, season: u16, episode: u16) -> &mut Attempt {
        let at = self.attempts.iter().position(|a| (a.season, a.episode) == (season, episode)).unwrap_or_else(|| {
            self.attempts.push(Attempt { season, episode, ..Default::default() });
            self.attempts.len() - 1
        });
        &mut self.attempts[at]
    }
}

pub struct Follows { all: Mutex<BTreeMap<u32, Follow>>, file: PathBuf, pub wake: Notify, /** Quanto cada download tinha, e desde quando. */ progress: Mutex<HashMap<String, (u64, Instant)>> }

impl Follows {
    pub fn open(data: &Path) -> Result<Self> {
        let file = data.join("follows.json");
        let all: Vec<Follow> = match std::fs::read(&file) {
            Ok(b) => serde_json::from_slice(&b).context("follows.json ilegível")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        Ok(Self { all: Mutex::new(all.into_iter().map(|f| (f.series, f)).collect()), file, wake: Notify::new(), progress: Default::default() })
    }

    /// Muda e guarda em disco; se o disco recusar, nada muda.
    fn change<T>(&self, f: impl FnOnce(&mut BTreeMap<u32, Follow>) -> T) -> Result<T> {
        let mut all = self.all.lock().unwrap();
        let mut new = all.clone();
        let out = f(&mut new);
        let tmp = self.file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&new.values().collect::<Vec<_>>())?)?;
        std::fs::rename(tmp, &self.file)?;
        *all = new;
        Ok(out)
    }

    /// Muda uma série, se ela ainda é acompanhada.
    fn edit(&self, series: u32, f: impl FnOnce(&mut Follow)) -> bool {
        self.change(|all| all.get_mut(&series).map(f).is_some()).unwrap_or_else(|e| { tracing::error!("não salvei as séries acompanhadas: {e:#}"); false })
    }

    fn get(&self, series: u32) -> Option<Follow> { self.all.lock().unwrap().get(&series).cloned() }

    /// Alguém tirou uma importação da lista. Uma em andamento foi recusada por quem assiste.
    pub fn removed(&self, job: &Job) {
        let mine = |f: &Follow| f.attempts.iter().any(|a| a.job.as_ref() == Some(&job.id));
        if !self.all.lock().unwrap().values().any(mine) { return; }
        let done = self.change(|all| for a in all.values_mut().flat_map(|f| &mut f.attempts).filter(|a| a.job.as_ref() == Some(&job.id)) {
            a.job = None;
            match job.status {
                Status::Done => a.got = true,
                Status::Failed => { let from = std::mem::take(&mut a.from); a.refused.insert(from, u64::MAX); }
                _ => a.skip = true,
            }
        });
        if let Err(e) = done { tracing::error!("não salvei as séries acompanhadas: {e:#}"); }
    }
}

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64 }
fn today() -> i64 { (now() / 86_400_000) as i64 }

/// Em voltas do laço, quanto esperar até procurar de novo. Um episódio recém-lançado aparece a qualquer hora.
fn patience(days: i64) -> u32 { match days { ..=2 => 6, 3..=14 => 18, 15..=60 => 72, _ => 144 } }

/// Uma opção, reconhecível numa próxima busca.
fn key(r: &Release) -> String { format!("{} {}", plain(&r.title), r.size) }

/// O episódio e tudo que é preciso para reconhecê-lo num site.
#[derive(Clone)]
struct Due { target: Target, minutes: u16, days: i64 }

/// O que uma conferida descobriu.
struct Seen { original: String, folder: (String, Option<u16>), ids: Ids, due: Vec<Due> }

#[derive(Serialize)]
pub struct View { series: u32, title: String, poster: Option<String>, #[serde(flatten)] choice: Choice, ended: bool, checked: Option<u64>, /** Quantos vieram por aqui ou já estavam na biblioteca. */ have: usize, episodes: Vec<Shown> }
#[derive(Serialize)]
struct Shown { season: u16, episode: u16, name: String, date: Option<String>, state: State, why: Option<Why>, job: Option<String>, next: Option<u64> }
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum State { /** Ainda não foi ao ar. */ Upcoming, Searching, OnTheWay, Skipped }

/// O episódio nas temporadas em que o anime foi lançado.
fn aired(parts: &[Part], season: u16, episode: u16) -> (Option<Aired>, bool) {
    let holds = |p: &&Part| p.season == season && episode >= p.first && p.episodes.is_none_or(|n| episode < p.first + n);
    let part = parts.iter().rev().find(holds);
    let mine = part.map(|p| {
        let within = episode - p.first + 1;
        let mut names: Vec<String> = [&p.romaji, &p.name].into_iter().flatten().cloned().collect();
        names.dedup();
        Aired { names, season: p.aired, episode: within + p.aired_before, within }
    });
    // "S02E05" pode ser a segunda temporada lançada, que o TMDB chama de outra coisa.
    let taken = parts.iter().filter(|p| part.is_none_or(|m| m.anilist != p.anilist)).any(|p| p.aired == Some(season) && episode > p.aired_before && p.episodes.is_none_or(|n| episode <= p.aired_before + n));
    let differs = mine.as_ref().is_some_and(|a| a.season.is_some_and(|s| (s, a.episode) != (season, episode)));
    (mine, taken && differs)
}

impl Queue {
    fn can_follow(&self) -> bool { self.torrents.is_some() && self.prowlarr.is_some() }

    pub fn followed(&self) -> Vec<View> {
        let all: Vec<Follow> = self.follows.all.lock().unwrap().values().cloned().collect();
        let today = today();
        all.into_iter().map(|f| {
            let episodes = f.planned.iter().filter_map(|p| {
                let a = f.attempts.iter().find(|a| (a.season, a.episode) == (p.season, p.episode)).cloned().unwrap_or_default();
                if a.got { return None; }
                let job = self.coming(&f, p.season, p.episode);
                let out = p.date.as_deref().and_then(day_of).is_some_and(|d| d <= today);
                let state = if job.is_some() { State::OnTheWay } else if a.skip { State::Skipped } else if out { State::Searching } else { State::Upcoming };
                let searching = matches!(state, State::Searching);
                Some(Shown { season: p.season, episode: p.episode, name: p.name.clone(), date: p.date.clone(), state, why: a.why.filter(|_| searching), job: job.map(|j| j.id), next: Some(a.next).filter(|n| searching && *n > 0) })
            }).collect();
            View { series: f.series, title: f.title, poster: f.poster, choice: f.choice, ended: f.ended, checked: f.checked, have: f.attempts.iter().filter(|a| a.got).count(), episodes }
        }).collect()
    }

    /// A importação deste episódio que ainda não terminou, venha de onde vier.
    fn coming(&self, f: &Follow, season: u16, episode: u16) -> Option<Job> {
        self.jobs.lock().unwrap().values().map(|e| &e.job).filter(|j| !j.status.finished()).find(|j| match &j.media {
            Media::Episode { title, season: s, episode: e, .. } => (*s, *e) == (season, episode) && (j.ids.as_ref().is_some_and(|i| i.tmdb == Some(f.series)) || plain(title) == plain(&f.title)),
            Media::Movie { .. } => false,
        }).cloned()
    }

    pub async fn follow(&self, series: u32, choice: Choice) -> Result<(), ApiError> {
        let bad = |why: &str| ApiError(StatusCode::BAD_REQUEST, why.into());
        if !self.can_follow() { return Err(bad("a busca está desligada neste servidor")); }
        if ![720, 1080].contains(&choice.quality) { return Err(bad("a qualidade é 720 ou 1080")); }
        if !choice.versions.is_empty() && self.cfg.converter.is_none() { return Err(bad("este servidor não faz versões menores")); }
        let raw = self.tmdb.series(series).await?;
        let current = number(&raw["last_episode_to_air"]["season_number"]).unwrap_or(1);
        let (from_season, from_day) = match choice.start { Start::Next => (1, today()), Start::Season => (current, i64::MIN), Start::All => (1, i64::MIN) };
        let title = raw["name"].as_str().filter(|t| !t.is_empty()).context("o TMDB respondeu sem título")?.to_string();
        let poster = crate::tmdb::poster(&raw);
        self.follows.change(|all| match all.get_mut(&series) {
            Some(f) => {
                if f.choice.start != choice.start { (f.from_season, f.from_day) = (from_season, from_day); }
                // O que não servia antes pode servir agora.
                if (f.choice.voice, f.choice.quality) != (choice.voice, choice.quality) { for a in &mut f.attempts { a.refused.clear(); a.next = 0; a.why = None; } }
                (f.choice, f.title, f.poster) = (choice, title, poster);
            }
            None => { all.insert(series, Follow { series, title, poster, choice, since: now(), from_season, from_day, attempts: vec![], planned: vec![], ended: false, checked: None }); }
        })?;
        self.follows.wake.notify_one();
        Ok(())
    }

    /// O que já está baixando continua.
    pub fn unfollow(&self, series: u32) -> Result<(), ApiError> { Ok(self.follows.change(|all| { all.remove(&series); })?) }

    /// Procura já, também o que alguém tinha cancelado.
    pub fn search_now(&self, series: u32) -> Result<(), ApiError> {
        let known = self.follows.change(|all| all.get_mut(&series).map(|f| for a in &mut f.attempts { (a.next, a.skip) = (0, false); a.refused.retain(|_, until| *until == u64::MAX); }).is_some())?;
        if !known { return Err(ApiError(StatusCode::NOT_FOUND, "esta série não é acompanhada".into())); }
        self.follows.wake.notify_one();
        Ok(())
    }

    pub async fn run_follows(self: Arc<Self>) {
        if !self.can_follow() { return; }
        loop {
            let mut left = SEARCHES;
            let all: Vec<u32> = self.follows.all.lock().unwrap().keys().copied().collect();
            for series in all {
                if let Err(e) = self.look_for(series, &mut left).await { tracing::warn!(series, "não conferi a série acompanhada: {}", e.1); }
            }
            // Com buscas a fazer, a próxima volta vem logo, mas não em seguida.
            let wait = if left == 0 { self.cfg.follow_every / 10 } else { self.cfg.follow_every };
            tokio::select! { _ = self.follows.wake.notified() => {}, _ = tokio::time::sleep(wait) => {} }
        }
    }

    fn later(&self, laps: u32) -> u64 { now().saturating_add((self.cfg.follow_every * laps).as_millis() as u64) }

    async fn look_for(&self, series: u32, left: &mut usize) -> Result<(), ApiError> {
        self.settle_attempts(series);
        let seen = self.see(series).await?;
        let mut waiting = seen.due.clone();
        while *left > 0 && !waiting.is_empty() {
            let Some(f) = self.follows.get(series) else { return Ok(()) };
            waiting.retain(|d| {
                let a = f.attempts.iter().find(|a| (a.season, a.episode) == (d.target.season, d.target.episode));
                a.is_none_or(|a| !a.got && !a.skip && a.job.is_none() && a.next <= now()) && self.coming(&f, d.target.season, d.target.episode).is_none()
            });
            let Some(first) = waiting.first().cloned() else { break };
            *left -= 1;
            let together: Vec<Due> = waiting.iter().filter(|d| d.target.season == first.target.season).cloned().collect();
            let why = self.hunt(&f, &seen, &together).await?;
            self.follows.edit(series, |f| {
                let a = f.attempt(first.target.season, first.target.episode);
                a.why = why;
                // Site fora do ar não conta como busca feita.
                let laps = match why { Some(Why::Silent) => 2, _ => patience(first.days) };
                if why.is_some() { (a.searches, a.next) = (a.searches + 1, self.later(laps)); }
                // Já a caminho: só volta a procurar se a importação sumir.
                else if a.job.is_none() { a.next = self.later(1); }
            });
        }
        Ok(())
    }

    /// Acerta o que as importações em curso viraram, e larga as que não andam.
    fn settle_attempts(&self, series: u32) {
        let Some(f) = self.follows.get(series) else { return };
        for a in f.attempts.iter().filter(|a| a.job.is_some()) {
            let Some(id) = &a.job else { continue };
            let job = self.get(id);
            let (status, laps) = match &job { Some(j) => (Some(j.status), if j.downloaded == 0 { DEAD } else { STUCK }), None => (None, 0) };
            let refuse = |until: u64| self.follows.edit(series, |f| {
                let a = f.attempt(a.season, a.episode);
                let from = std::mem::take(&mut a.from);
                a.refused.insert(from, until);
                (a.job, a.next) = (None, 0);
            });
            match status {
                None | Some(Status::Done) => { self.follows.edit(series, |f| { let a = f.attempt(a.season, a.episode); a.got |= status.is_some(); a.job = None; }); }
                Some(Status::Cancelled) => { self.follows.edit(series, |f| { let a = f.attempt(a.season, a.episode); (a.skip, a.job) = (true, None); }); }
                Some(Status::Failed) => if refuse(self.later(FAILED)) { let _ = self.remove(id); },
                Some(Status::Downloading) => {
                    let job = job.as_ref().filter(|j| j.torrent.is_some());
                    let Some(job) = job else { continue };
                    let still = {
                        let mut all = self.follows.progress.lock().unwrap();
                        let seen = all.entry(id.clone()).or_insert_with(|| (job.downloaded, Instant::now()));
                        // Num pacote, o que está parado pode só estar atrás dos outros.
                        if seen.0 != job.downloaded || job.torrent.as_ref().is_some_and(|t| t.speed > 0) { *seen = (job.downloaded, Instant::now()); }
                        seen.1.elapsed()
                    };
                    if still > self.cfg.follow_every * laps && refuse(self.later(ASIDE)) {
                        tracing::info!(id, "{} não anda; procuro outra opção", job.media.label());
                        // Cancela e, em seguida, tira da lista: outra importação toma o lugar.
                        for _ in 0..2 { let _ = self.remove(id); }
                    }
                }
                Some(_) => { self.follows.progress.lock().unwrap().remove(id); }
            }
        }
        let known: HashSet<String> = self.jobs.lock().unwrap().keys().cloned().collect();
        self.follows.progress.lock().unwrap().retain(|id, _| known.contains(id));
    }

    /// Compara o TMDB com a biblioteca. Sem o Jellyfin, tudo pareceria faltar, então a volta para aqui.
    async fn see(&self, series: u32) -> Result<Seen, ApiError> {
        let gone = || ApiError(StatusCode::NOT_FOUND, "a série deixou de ser acompanhada".into());
        let f = self.follows.get(series).ok_or_else(gone)?;
        let shelf = self.shelf_of(series).await.map_err(|e| { tracing::warn!("o Jellyfin falhou: {e:#}"); ApiError(StatusCode::BAD_GATEWAY, "o Jellyfin não respondeu".into()) })?;
        let raw = self.tmdb.series(series).await?;
        let d = self.title(TitleKind::Series, series, &Default::default()).await?;
        let year: Option<u16> = d.found.year;
        let mut names = vec![d.found.title.clone(), d.found.original_title.clone()];
        names.extend(d.english_title.clone());
        names.extend(d.parts.first().and_then(|p| p.romaji.clone()));
        let mut said = HashSet::new();
        names.retain(|n| !plain(n).is_empty() && said.insert(plain(n)));
        let typical = number(&raw["episode_run_time"][0]).unwrap_or(if d.anime { 24 } else { 45 });
        let (mut due, mut planned, mut before) = (vec![], vec![], 0u16);
        for s in d.seasons.iter().filter(|s| s.number > 0) {
            let counted = before;
            before = before.saturating_add(s.episodes);
            if s.number < f.from_season { continue; }
            let read = self.tmdb.season(series, s.number).await?;
            for e in read["episodes"].as_array().into_iter().flatten() {
                let Some(episode) = number::<u16>(&e["episode_number"]) else { continue };
                let date = e["air_date"].as_str().filter(|d| !d.is_empty());
                let day = date.and_then(day_of);
                if day.is_some_and(|d| d < f.from_day) || shelf.have.contains(&(s.number, episode)) { continue; }
                planned.push(Planned { season: s.number, episode, name: e["name"].as_str().unwrap_or_default().trim().into(), date: date.map(Into::into) });
                let Some(days) = day.map(|d| today() - d).filter(|d| *d >= 0) else { continue };
                let (aired, shadowed) = aired(&d.parts, s.number, episode);
                let years = year.into_iter().chain(date.and_then(|d| d.get(..4)?.parse().ok())).collect();
                let running = if s.first > 1 { episode } else { counted + episode };
                due.push(Due { days, minutes: number(&e["runtime"]).unwrap_or(typical), target: Target { names: names.clone(), years, season: s.number, episode, anime: d.anime, aired, shadowed, running: Some(running) } });
            }
        }
        // Numa série em exibição, os recém-lançados não esperam uma temporada antiga inteira.
        due.sort_by_key(|d| (d.days > 14, d.target.season, d.target.episode));
        let ended = matches!(raw["status"].as_str(), Some("Ended" | "Canceled"));
        self.follows.edit(series, |f| {
            for (season, episode) in &shelf.have { let a = f.attempt(*season, *episode); (a.got, a.why) = (true, None); }
            (f.planned, f.ended, f.checked) = (planned, ended, Some(now()));
        });
        Ok(Seen { original: raw["original_language"].as_str().unwrap_or_default().into(), folder: shelf.folder.unwrap_or((d.found.title, year)), ids: d.found.ids, due })
    }

    /// Procura para o primeiro de `due`, e aproveita o que o mesmo download tiver dos outros. Diz por que não deu.
    async fn hunt(&self, f: &Follow, seen: &Seen, due: &[Due]) -> Result<Option<Why>, ApiError> {
        let (first, anime) = (&due[0], due[0].target.anime);
        let found = self.find_releases(Wanted { queries: first.target.queries(), series: true }).await?;
        if found.found.is_empty() && !found.silent.is_empty() && found.silent.len() == found.sites { return Ok(Some(Why::Silent)); }
        let wish = Wish { voice: f.choice.voice, quality: f.choice.quality, original: seen.original.clone(), minutes: first.minutes };
        let other = Wish { voice: if wish.voice == Voice::Portuguese { Voice::Original } else { Voice::Portuguese }, ..wish.clone() };
        let refused = f.attempts.iter().find(|a| (a.season, a.episode) == (first.target.season, first.target.episode)).map(|a| a.refused.clone()).unwrap_or_default();
        let (mut options, mut why) = (vec![], Why::Missing);
        for r in &found.found {
            let Some(n) = first.target.found_in(&r.title) else { continue };
            // O tamanho de um pacote não diz nada de cada episódio.
            let alone = n.episodes.is_some_and(|(a, b)| a == b);
            let size = Some(r.size).filter(|s| alone && *s > 0);
            match wish.judge(&r.title, r.seeds, size, anime) {
                Some(_) if refused.get(&key(r)).is_some_and(|until| *until > now()) => why = Why::Unusable,
                Some((score, tag)) => {
                    let along = due.iter().filter(|d| d.target.found_in(&r.title).is_some()).count() as i32 - 1;
                    options.push((score + (along * 3).min(15) - if alone || along > 0 { 0 } else { 4 }, r, n, tag));
                }
                None if why == Why::Missing && other.judge(&r.title, r.seeds, size, anime).is_some() => why = Why::OtherAudio,
                None => {}
            }
        }
        options.sort_by_key(|(score, ..)| std::cmp::Reverse(*score));
        for (_, r, n, tag) in options.into_iter().take(OPTIONS) {
            match self.try_release(f, seen, due, r, &n, tag).await {
                Ok(true) => return Ok(None),
                Ok(false) => {}
                Err(e) => tracing::info!("{}: {}", r.title, e.1),
            }
            why = Why::Unusable;
            self.follows.edit(f.series, |f| { f.attempt(first.target.season, first.target.episode).refused.insert(key(r), self.later(ASIDE)); });
        }
        Ok(Some(why))
    }

    /// Abre uma opção e importa dela o que se quer. Falso se o primeiro episódio não está lá.
    async fn try_release(&self, f: &Follow, seen: &Seen, due: &[Due], r: &Release, of: &crate::release::Numbers, tag: Option<Audio>) -> Result<bool, ApiError> {
        let id = self.open_torrent(self.release_source(&r.id).await?).await?;
        let mut opened = self.opened(&id).await?;
        for _ in 0..LOOK {
            if opened.ready { break; }
            tokio::time::sleep(self.cfg.torrent_poll).await;
            opened = self.opened(&id).await?;
        }
        let alone = opened.videos.len() == 1;
        let mut picks = vec![];
        for d in due.iter().filter(|d| d.target.found_in(&r.title).is_some()) {
            let wish = Wish { voice: f.choice.voice, quality: f.choice.quality, original: seen.original.clone(), minutes: d.minutes };
            let mut fitting = opened.videos.iter().filter(|v| d.target.is_file(&v.name, of, alone) && wish.fits(v.size)).peekable();
            if let Some(v) = fitting.next() { picks.push((d, v)); }
        }
        // Sem o primeiro, este não é o que o nome dizia.
        if !picks.first().is_some_and(|(d, _)| (d.target.season, d.target.episode) == (due[0].target.season, due[0].target.episode)) {
            self.close_torrent(&id).await?;
            return Ok(false);
        }
        let spoken = seen.original != "pt";
        let audio = match (f.choice.voice, tag) { _ if !spoken => None, (Voice::Portuguese, t) => t, (Voice::Original, Some(Audio::Dual)) => Some(Audio::Dual), (Voice::Original, _) => Some(Audio::Subtitled) };
        let mut taken = 0;
        for (i, (d, v)) in picks.iter().enumerate() {
            let (season, episode) = (d.target.season, d.target.episode);
            let new = NewImport {
                url: String::new(), torrent: None, ids: Some(seen.ids.clone()), versions: f.choice.versions.clone(), prefer_pc: f.choice.prefer_pc, voice: spoken.then_some(f.choice.voice),
                media: Media::Episode { title: seen.folder.0.clone(), year: seen.folder.1, season, episode, audio },
            };
            // Deixou de ser acompanhada enquanto se procurava.
            if self.follows.get(f.series).is_none() { break; }
            match self.add_from_torrent(Pick { id: id.clone(), file: v.file }, new).await {
                Ok(job) => {
                    tracing::info!(id = job.id, "{} achado sozinho: {}", job.media.label(), r.title);
                    self.follows.edit(f.series, |f| { let a = f.attempt(season, episode); (a.job, a.from, a.why) = (Some(job.id.clone()), key(r), None); });
                    taken += 1;
                }
                // Já está na biblioteca, e o Jellyfin só não viu ainda.
                Err(e) if e.0 == StatusCode::CONFLICT => {
                    if self.coming(f, season, episode).is_none() { self.follows.edit(f.series, |f| f.attempt(season, episode).got = true); }
                    taken += 1;
                }
                Err(e) if i == 0 => { self.close_torrent(&id).await?; return Err(e); }
                Err(e) => tracing::info!("{}: {}", v.name, e.1),
            }
        }
        if taken == 0 { self.close_torrent(&id).await?; }
        Ok(true)
    }

    /// O número no TMDB da série de um item da biblioteca.
    pub async fn series_of(&self, item: &str) -> Result<u32, ApiError> {
        let unknown = || ApiError(StatusCode::NOT_FOUND, "não sei qual é esta série no TMDB; identifique-a no Jellyfin".into());
        if item.is_empty() || !item.chars().all(|c| c.is_ascii_hexdigit() || c == '-') { return Err(unknown()); }
        let i = self.jellyfin.items(&[("ids", item)]).await?.into_iter().next().ok_or_else(unknown)?;
        let series = match i["SeriesId"].as_str() { Some(id) => self.jellyfin.items(&[("ids", id)]).await?.into_iter().next().ok_or_else(unknown)?, None => i };
        if series["Type"] != "Series" { return Err(unknown()); }
        crate::library::tmdb_of(&series).ok_or_else(unknown)
    }

    /// O que a biblioteca tem da série, e a pasta em que os episódios novos precisam cair.
    async fn shelf_of(&self, series: u32) -> Result<Shelf> {
        let all = self.jellyfin.items(&[("recursive", "true"), ("includeItemTypes", "Movie,Series")]).await?;
        let here = all.iter().filter(|i| i["Type"] == "Series" && crate::library::tmdb_of(i) == Some(series)).find_map(|i| {
            let path = Path::new(i["Path"].as_str()?).strip_prefix(&self.cfg.jellyfin_library).ok()?;
            let folder = path.strip_prefix("series").ok()?.file_name()?.to_str()?;
            Some((i["Id"].as_str()?, media::undated(folder)))
        });
        let Some((id, folder)) = here else { return Ok(Shelf::default()) };
        Ok(Shelf { have: self.episodes_of(id).await?, folder: Some(folder) })
    }
}

#[derive(Default)]
struct Shelf { have: Vec<(u16, u16)>, folder: Option<(String, Option<u16>)> }

/// O áudio que o arquivo tem mesmo, quando ele diz. O nome do lançamento pode mentir.
pub fn wrong_voice(voice: Voice, languages: &[String]) -> Option<&'static str> {
    let portuguese = |l: &String| crate::finder::is_portuguese(l);
    if languages.is_empty() || languages.iter().any(|l| l == "und") { return None; }
    match voice {
        Voice::Portuguese => (!languages.iter().any(portuguese)).then_some("o vídeo não tem áudio em português"),
        Voice::Original => languages.iter().all(portuguese).then_some("o vídeo só tem o áudio dublado"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_heard_before_it_is_kept() {
        let of = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(wrong_voice(Voice::Portuguese, &of(&["eng", "hin"])).is_some() && wrong_voice(Voice::Original, &of(&["por"])).is_some());
        for (voice, l) in [(Voice::Portuguese, &["eng", "por"][..]), (Voice::Original, &["eng", "por"]), (Voice::Portuguese, &["und"]), (Voice::Portuguese, &[]), (Voice::Original, &["jpn"])] { assert_eq!(wrong_voice(voice, &of(l)), None, "{l:?}"); }
    }

    #[test]
    fn an_anime_episode_has_its_place_among_what_aired() {
        let part = |anilist, first, episodes, season, before| Part { anilist, name: None, romaji: Some(format!("P{anilist}")), episodes, season: 1, first, aired: Some(season), aired_before: before };
        let parts = [part(1, 1, Some(28), 1, 0), part(2, 29, Some(10), 2, 0)];
        let (a, shadowed) = aired(&parts, 1, 33);
        let a = a.unwrap();
        assert_eq!((a.season, a.episode, a.within, a.names, shadowed), (Some(2), 5, 5, vec!["P2".to_string()], false));
        // Uma segunda parte continua a contagem da temporada dela.
        let parts = [part(1, 1, Some(12), 1, 0), part(2, 13, Some(12), 1, 12)];
        assert_eq!(aired(&parts, 1, 14).0.map(|a| (a.episode, a.within)), Some((14, 2)));
        assert!(aired(&[], 1, 3).0.is_none());
    }
}
