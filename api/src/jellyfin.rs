//! O que o serviço ajusta no Jellyfin, com a chave de API.
use crate::versions::Kind;
use anyhow::{Context, Result};
use reqwest::{Client, Method, RequestBuilder};
use serde_json::{Value, json};

#[derive(Clone)]
pub struct Jellyfin { pub http: Client, pub base: String, pub key: Option<String>, /** A biblioteca, no caminho que o Jellyfin enxerga. */ pub library: String }

impl Jellyfin {
    fn call(&self, method: Method, path: &str) -> Result<RequestBuilder> {
        let key = self.key.as_deref().context("JELLYFIN_API_KEY não configurada")?;
        Ok(self.http.request(method, format!("{}{path}", self.base)).header("Authorization", format!("MediaBrowser Token=\"{key}\"")))
    }

    /// Itens da biblioteca, com os arquivos de cada um.
    pub async fn items(&self, query: &[(&str, &str)]) -> Result<Vec<Value>> {
        let res = self.call(Method::GET, "/Items")?.query(query).query(&[("fields", "Path,MediaSources,MediaStreams")]).send().await?.error_for_status()?;
        let mut all: Value = res.json().await?;
        Ok(match all["Items"].take() { Value::Array(items) => items, _ => vec![] })
    }

    pub async fn refresh(&self) -> Result<()> {
        self.call(Method::POST, "/Library/Refresh")?.send().await?.error_for_status()?;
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
