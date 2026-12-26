//! O que o serviço ajusta no Jellyfin, com a chave de API.
use crate::versions::Kind;
use anyhow::{Context, Result};
use base64::Engine;
use reqwest::{Client, Method, RequestBuilder};
use serde_json::{Value, json};
use std::{sync::{Arc, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant}};
use tokio::sync::Mutex;

/// Até uma varredura pedida aparecer como em andamento.
const STARTING: Duration = Duration::from_millis(if cfg!(test) { 60 } else { 3000 });
const TRIES: usize = 100;

/// Pedir uma varredura com outra em andamento cancela a primeira e perde a segunda: aqui elas esperam a vez.
#[derive(Default)]
pub struct Scans { asked: Mutex<Option<Instant>>, waiting: AtomicBool }

#[derive(Clone)]
pub struct Jellyfin { pub http: Client, pub base: String, pub key: Option<String>, /** A biblioteca, no caminho que o Jellyfin enxerga. */ pub library: String, pub scans: Arc<Scans> }

impl Jellyfin {
    fn call(&self, method: Method, path: &str) -> Result<RequestBuilder> {
        let key = self.key.as_deref().context("JELLYFIN_API_KEY não configurada")?;
        Ok(self.http.request(method, format!("{}{path}", self.base)).header("Authorization", format!("MediaBrowser Token=\"{key}\"")))
    }

    /// Itens da biblioteca, com os arquivos de cada um.
    pub async fn items(&self, query: &[(&str, &str)]) -> Result<Vec<Value>> {
        let res = self.call(Method::GET, "/Items")?.query(query).query(&[("fields", "Path,MediaSources,MediaStreams,ProviderIds")]).send().await?.error_for_status()?;
        let mut all: Value = res.json().await?;
        Ok(match all["Items"].take() { Value::Array(items) => items, _ => vec![] })
    }

    async fn read(&self, path: &str) -> Result<Value> { Ok(self.call(Method::GET, path)?.send().await?.error_for_status()?.json().await?) }

    /// Todos os filmes e episódios.
    pub async fn videos(&self) -> Result<Vec<Value>> { self.items(&[("recursive", "true"), ("includeItemTypes", "Movie,Episode"), ("isMissing", "false")]).await }

    pub async fn users(&self) -> Result<Vec<String>> {
        Ok(self.read("/Users").await?.as_array().into_iter().flatten().filter_map(|u| u["Id"].as_str().map(Into::into)).collect())
    }

    /// Progresso, assistido e favorito de um usuário.
    pub async fn marks(&self, item: &str, user: &str) -> Result<Value> { self.read(&format!("/UserItems/{item}/UserData?userId={user}")).await }

    pub async fn set_marks(&self, item: &str, user: &str, marks: &Value) -> Result<()> {
        let kept: serde_json::Map<_, _> = ["PlaybackPositionTicks", "PlayCount", "IsFavorite", "Played", "LastPlayedDate", "Likes", "Rating"].iter()
            .filter(|k| !marks[**k].is_null()).map(|k| (k.to_string(), marks[*k].clone())).collect();
        self.call(Method::POST, &format!("/UserItems/{item}/UserData?userId={user}"))?.json(&kept).send().await?.error_for_status()?;
        Ok(())
    }

    pub async fn details(&self, item: &str, user: &str) -> Result<Value> { self.read(&format!("/Items/{item}?userId={user}")).await }

    pub async fn set_details(&self, item: &str, details: &Value) -> Result<()> {
        let mut details = details.clone();
        details["Id"] = item.into();
        self.call(Method::POST, &format!("/Items/{item}"))?.json(&details).send().await?.error_for_status()?;
        Ok(())
    }

    /// O formato e o conteúdo, em base64, que é como ele recebe de volta.
    pub async fn image(&self, item: &str, kind: &str) -> Result<(String, String)> {
        let res = self.call(Method::GET, &format!("/Items/{item}/Images/{kind}"))?.send().await?.error_for_status()?;
        let format = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("image/jpeg").to_string();
        Ok((format, base64::engine::general_purpose::STANDARD.encode(res.bytes().await?)))
    }

    pub async fn set_image(&self, item: &str, kind: &str, format: &str, base64: &str) -> Result<()> {
        self.call(Method::POST, &format!("/Items/{item}/Images/{kind}"))?.header("Content-Type", format).body(base64.to_string()).send().await?.error_for_status()?;
        Ok(())
    }

    /// Se está varrendo a biblioteca.
    pub async fn scanning(&self) -> Result<bool> {
        let tasks = self.read("/ScheduledTasks").await?;
        Ok(tasks.as_array().into_iter().flatten().any(|t| t["Key"] == "RefreshLibrary" && t["State"] != "Idle"))
    }

    /// O que está tocando agora: os títulos e os arquivos deles.
    pub async fn playing(&self) -> Result<Vec<String>> {
        let sessions = self.read("/Sessions").await?;
        let on = sessions.as_array().into_iter().flatten().filter(|s| s["NowPlayingItem"].is_object());
        Ok(on.flat_map(|s| [&s["NowPlayingItem"]["Id"], &s["PlayState"]["MediaSourceId"]]).filter_map(|v| v.as_str().map(Into::into)).collect())
    }

    /// Pede para varrer a biblioteca. Com uma varredura em andamento, fica para quando ela acabar;
    /// os pedidos feitos nessa espera viram um só.
    pub async fn refresh(&self) -> Result<()> {
        {
            let mut asked = self.scans.asked.lock().await;
            if !self.busy(*asked).await { return self.scan(&mut asked).await; }
        }
        if self.scans.waiting.swap(true, Ordering::SeqCst) { return Ok(()); }
        let me = self.clone();
        tokio::spawn(async move {
            let mut failed = 0;
            loop {
                tokio::time::sleep(STARTING).await;
                let mut asked = me.scans.asked.lock().await;
                if me.busy(*asked).await { continue; }
                // Antes do pedido: o que chegar daqui em diante pode já não entrar nesta varredura.
                me.scans.waiting.store(false, Ordering::SeqCst);
                let Err(e) = me.scan(&mut asked).await else { return };
                failed += 1;
                if failed == TRIES { return tracing::warn!("o Jellyfin não foi avisado do que chegou: {e:#}"); }
                // Se outro pedido já assumiu a espera, ele leva este junto.
                if me.scans.waiting.swap(true, Ordering::SeqCst) { return; }
            }
        });
        Ok(())
    }

    async fn busy(&self, asked: Option<Instant>) -> bool {
        asked.is_some_and(|t| t.elapsed() < STARTING) || self.scanning().await.unwrap_or(false)
    }

    async fn scan(&self, asked: &mut Option<Instant>) -> Result<()> {
        self.call(Method::POST, "/Library/Refresh")?.send().await?.error_for_status()?;
        *asked = Some(Instant::now());
        Ok(())
    }

    /// Cria a biblioteca dos episódios nesta versão, se ainda não existe, com as opções da de séries.
    pub async fn ensure_series_library(&self, kind: Kind) -> Result<()> {
        let all: Vec<Value> = self.call(Method::GET, "/Library/VirtualFolders")?.send().await?.error_for_status()?.json().await?;
        let at = |folder: &str| {
            let path = format!("{}/{folder}", self.library);
            all.iter().find(|f| f["Locations"].as_array().is_some_and(|l| l.iter().any(|p| p.as_str().is_some_and(|p| p.trim_end_matches('/') == path))))
        };
        if at(kind.series_folder()).is_some() { return Ok(()); }
        let path = format!("{}/{}", self.library, kind.series_folder());
        let mut options = at("series").map(|f| f["LibraryOptions"].clone()).filter(Value::is_object).unwrap_or_else(|| json!({}));
        options["PathInfos"] = json!([{ "Path": path }]);
        // Trabalho pesado que já foi feito para o original.
        for off in ["EnableTrickplayImageExtraction", "ExtractTrickplayImagesDuringLibraryScan", "EnableChapterImageExtraction", "ExtractChapterImagesDuringLibraryScan"] {
            options[off] = json!(false);
        }
        self.call(Method::POST, "/Library/VirtualFolders")?
            .query(&[("name", kind.series_library()), ("collectionType", "tvshows"), ("refreshLibrary", "false")])
            .json(&json!({ "LibraryOptions": options })).send().await?.error_for_status()?;
        tracing::info!("biblioteca criada: {}", kind.series_library());
        Ok(())
    }

    /// Tira de todos os usuários a permissão de converter vídeo durante a reprodução.
    pub async fn forbid_live_conversion(&self) -> Result<usize> {
        let users: Vec<Value> = self.call(Method::GET, "/Users")?.send().await?.error_for_status()?.json().await?;
        let mut changed = 0;
        for user in users {
            let mut policy = user["Policy"].clone();
            if policy["EnableVideoPlaybackTranscoding"] != true { continue; }
            policy["EnableVideoPlaybackTranscoding"] = json!(false);
            let id = user["Id"].as_str().context("usuário sem id")?;
            self.call(Method::POST, &format!("/Users/{id}/Policy"))?.json(&policy).send().await?.error_for_status()?;
            changed += 1;
        }
        Ok(changed)
    }
}
