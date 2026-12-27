//! O conversor: um processo à parte, em contêiner com processador limitado e sem internet.
//! Só recebe pedidos da fila e trabalha num arquivo por vez.
use crate::{ApiError, versions::{Kind, Probe}};
use anyhow::{Context, Result, bail, ensure};
use axum::{Json, Router, body::Body, extract::State, http::StatusCode, response::Response, routing::{get, post}};
use serde::{Deserialize, Serialize};
use std::{path::{Path, PathBuf}, process::Stdio, sync::Arc, time::Duration};
use tokio::{io::{AsyncBufReadExt, BufReader}, process::Command, sync::{Semaphore, mpsc}};

/// Só formatos de vídeo comuns: uma lista de reprodução disfarçada poderia abrir outros arquivos.
const FORMATS: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,avi,mpegts";
const SILENCE_LIMIT: Duration = Duration::from_secs(600);

#[derive(Clone)]
pub struct Converter { pub library: PathBuf, pub staging: PathBuf, pub bin: PathBuf, pub preset: String, one: Arc<Semaphore> }

#[derive(Serialize, Deserialize)]
pub struct ProbeRequest { pub input: PathBuf }
#[derive(Serialize, Deserialize)]
pub struct ConvertRequest { pub input: PathBuf, pub output: PathBuf, pub kind: Kind }

/// Uma linha da resposta de `/convert`. Sem `Done` nem `Failed`, o conversor caiu no meio.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event { Progress(f32), Done, Failed(String) }

impl Converter {
    pub fn new(library: PathBuf, staging: PathBuf, bin: PathBuf, preset: String) -> Self {
        Self { library, staging, bin, preset, one: Arc::new(Semaphore::new(1)) }
    }

    pub fn router(self) -> Router {
        Router::new().route("/health", get(|| async { "ok" })).route("/probe", post(probe)).route("/convert", post(convert)).with_state(self)
    }

    fn readable(&self, path: &Path) -> Result<PathBuf> {
        let real = path.canonicalize().context("arquivo não encontrado")?;
        ensure!(real.starts_with(self.library.canonicalize()?) || real.starts_with(self.staging.canonicalize()?), "fora da biblioteca");
        Ok(real)
    }

    pub async fn probe(&self, input: &Path) -> Result<Probe> {
        let input = self.readable(input)?;
        let run = Command::new(self.bin.join("ffprobe"))
            .args(["-v", "error", "-protocol_whitelist", "file", "-format_whitelist", FORMATS, "-of", "json", "-show_format", "-show_streams"])
            .arg(&input).stdin(Stdio::null()).kill_on_drop(true).output();
        let out = tokio::time::timeout(Duration::from_secs(60), run).await.context("a leitura demorou demais")??;
        if !out.status.success() { bail!("{}", String::from_utf8_lossy(&out.stderr).trim()); }
        let mut probe = read_probe(&serde_json::from_slice(&out.stdout)?)?;
        // Nem todo arquivo declara o HDR no cabeçalho; o primeiro quadro sempre diz.
        probe.hdr = probe.hdr || is_hdr(&self.show(&input, &["-select_streams", "V:0", "-read_intervals", "%+#1", "-show_entries", "frame=color_transfer"]).await?);
        Ok(probe)
    }

    /// Um valor só, lido com o ffprobe.
    async fn show(&self, file: &Path, what: &[&str]) -> Result<String> {
        let run = Command::new(self.bin.join("ffprobe"))
            .args(["-v", "error", "-protocol_whitelist", "file", "-format_whitelist", FORMATS, "-of", "default=nk=1:nw=1"]).args(what)
            .arg(file).stdin(Stdio::null()).kill_on_drop(true).output();
        let out = tokio::time::timeout(Duration::from_secs(60), run).await.context("a leitura demorou demais")??;
        Ok(String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default().trim().into())
    }

    /// Até onde vai a imagem, sem contar áudio nem legenda.
    async fn video_duration(&self, file: &Path) -> Result<f64> {
        self.show(file, &["-select_streams", "v:0", "-show_entries", "stream=duration"]).await?.parse().context("não consegui medir a versão pronta")
    }

    async fn convert(&self, req: ConvertRequest, events: &mpsc::Sender<Event>) -> Result<()> {
        let _turn = self.one.acquire().await?;
        let input = self.readable(&req.input)?;
        let dir = req.output.parent().context("saída inválida")?.canonicalize()?;
        ensure!(dir == self.staging.canonicalize()? && req.output.extension().is_some_and(|e| e == "part"), "saída inválida");
        let src = self.probe(&input).await?;
        let mut child = Command::new(self.bin.join("ffmpeg"))
            .args(arguments(&input, &req.output, req.kind, &src, &self.preset))
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()?;
        let mut progress = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut errors = BufReader::new(child.stderr.take().unwrap()).lines();
        let last_error = tokio::spawn(async move {
            let mut last = String::new();
            while let Ok(Some(l)) = errors.next_line().await { last = l; }
            last
        });
        let frames = src.fps * src.duration;
        loop {
            let line = tokio::select! {
                // Quem pediu desistiu: sair daqui encerra o ffmpeg.
                _ = events.closed() => bail!("cancelado"),
                l = tokio::time::timeout(SILENCE_LIMIT, progress.next_line()) => l.context("a conversão travou")??,
            };
            let Some(line) = line else { break };
            // Pelos quadros: o tempo que o ffmpeg informa para na última legenda.
            if let Some(n) = line.strip_prefix("frame=").and_then(|v| v.trim().parse::<f64>().ok()) {
                let done = if frames > 0.0 { (n / frames).clamp(0.0, 1.0) as f32 } else { 0.0 };
                let _ = events.send(Event::Progress(done)).await;
            }
        }
        let status = child.wait().await?;
        let last_error = last_error.await.unwrap_or_default();
        if !status.success() { bail!("ffmpeg saiu com {status}: {last_error}"); }
        // Um original cortado termina "bem", só que antes da hora.
        let made = self.video_duration(&req.output).await?;
        ensure!(made >= src.duration * 0.95, "parou em {made:.0} s de {:.0} s: {last_error}", src.duration);
        Ok(())
    }
}

async fn probe(State(c): State<Converter>, Json(req): Json<ProbeRequest>) -> Result<Json<Probe>, ApiError> {
    c.probe(&req.input).await.map(Json).map_err(|e| {
        tracing::warn!("não li {}: {e:#}", req.input.display());
        ApiError(StatusCode::UNPROCESSABLE_ENTITY, "não foi possível ler o vídeo".into())
    })
}

async fn convert(State(c): State<Converter>, Json(req): Json<ConvertRequest>) -> Response {
    let (tx, rx) = mpsc::channel(4);
    tokio::spawn(async move {
        let name = req.input.display().to_string();
        let end = match c.convert(req, &tx).await {
            Ok(()) => Event::Done,
            Err(e) => {
                tracing::warn!("conversão de {name}: {e:#}");
                Event::Failed("a conversão falhou; o arquivo original pode estar com defeito".into())
            }
        };
        let _ = tx.send(end).await;
    });
    let lines = futures_util::stream::unfold(rx, |mut rx| async move {
        let mut line = serde_json::to_vec(&rx.recv().await?).ok()?;
        line.push(b'\n');
        Some((Ok::<_, std::io::Error>(line), rx))
    });
    Response::new(Body::from_stream(lines))
}

fn arguments(input: &Path, output: &Path, kind: Kind, src: &Probe, preset: &str) -> Vec<std::ffi::OsString> {
    let (w, h) = kind.size();
    let mut filters = vec![];
    if src.interlaced { filters.push("bwdif=mode=send_frame:deint=interlaced".to_string()); }
    filters.push(format!("scale=w='min({w},iw)':h='min({h},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2"));
    if src.hdr { filters.push("format=p010le,tonemapx=tonemap=bt2390:desat=0:peak=100:t=bt709:m=bt709:p=bt709".into()); }
    filters.push("format=yuv420p,setsar=1".into());
    let text = |s: &str| s.split(' ').map(Into::into).collect::<Vec<std::ffi::OsString>>();

    // Acompanha o teto do contêiner: mais threads que núcleos só gastam memória.
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut a = text(&format!("-nostdin -hide_banner -v error -y -filter_threads {threads} -threads {threads} -protocol_whitelist file,pipe -format_whitelist"));
    a.extend([FORMATS.into(), "-i".into(), input.into()]);
    // `V` deixa de fora a capa que alguns arquivos trazem como se fosse vídeo.
    a.extend(text("-map 0:V:0 -map 0:a?"));
    for i in &src.text_subtitles { a.extend(["-map".into(), format!("0:{i}").into()]); }
    a.extend(["-vf".into(), filters.join(",").into(), "-preset".into(), preset.into()]);
    a.extend(text(&format!(
        "-c:v libx264 -threads {threads} -crf 21 -maxrate {max} -bufsize {buf} -profile:v high -force_key_frames expr:gte(t,n_forced*4) \
         -c:a aac -ac 2 -b:a 160k -c:s mov_text -map_metadata 0 -map_chapters 0 -movflags +faststart \
         -progress pipe:1 -stats_period 1 -f mp4",
        max = kind.max_bitrate(), buf = kind.max_bitrate() * 2,
    )));
    a.push(output.into());
    a
}

fn is_hdr(transfer: &str) -> bool { matches!(transfer, "smpte2084" | "arib-std-b67") }

fn read_probe(v: &serde_json::Value) -> Result<Probe> {
    let number = |v: &serde_json::Value| v.as_str().and_then(|s| s.parse::<f64>().ok());
    let streams = v["streams"].as_array().context("sem faixas")?;
    let of = |t: &'static str| streams.iter().filter(move |s| s["codec_type"] == t);
    let video = of("video").find(|s| s["disposition"]["attached_pic"] != 1).context("sem vídeo")?;
    let is_text = |s: &&serde_json::Value| matches!(s["codec_name"].as_str(), Some("subrip" | "ass" | "ssa" | "mov_text" | "webvtt" | "text"));
    let side = |k: &str| video["side_data_list"].as_array().into_iter().flatten().find_map(|d| d[k].as_u64());
    let duration = number(&v["format"]["duration"]).filter(|d| *d > 0.0).context("sem duração")?;
    let fps = video["avg_frame_rate"].as_str().and_then(|r| r.split_once('/'))
        .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?)).filter(|f| f.is_finite()).unwrap_or(0.0);
    let tag = |s: &serde_json::Value, k: &str| s["tags"][k].as_str().unwrap_or_default().to_lowercase();
    let language = |s: &serde_json::Value| {
        let european = ["portugal", "europ", "ibér", "iber"].iter().any(|w| tag(s, "title").contains(w));
        match tag(s, "language") { l if l == "por" && european => "pt-pt".into(), l if l.is_empty() => "und".into(), l => l }
    };
    let whole = |s: &&serde_json::Value| s["disposition"]["forced"] != 1 && !["forced", "forçad", "forcad"].iter().any(|w| tag(s, "title").contains(w));
    Ok(Probe {
        audio_languages: of("audio").map(language).collect(),
        subtitle_languages: of("subtitle").filter(whole).map(language).collect(),
        duration, fps,
        width: video["width"].as_u64().context("sem largura")? as u32,
        height: video["height"].as_u64().context("sem altura")? as u32,
        bitrate: number(&v["format"]["bit_rate"]).map(|b| b as u64),
        audio_tracks: of("audio").count() as u32,
        text_subtitles: of("subtitle").filter(is_text).filter_map(|s| s["index"].as_u64()).map(|i| i as u32).collect(),
        image_subtitles: of("subtitle").filter(|s| !is_text(s)).count() as u32,
        hdr: video["color_transfer"].as_str().is_some_and(is_hdr),
        // Perfil 5: sem uma imagem HDR10 comum por baixo.
        dolby_vision_only: side("dv_profile") == Some(5),
        interlaced: matches!(video["field_order"].as_str(), Some("tt" | "bb" | "tb" | "bt")),
        codec: video["codec_name"].as_str().unwrap_or_default().into(),
        pixel_format: video["pix_fmt"].as_str().unwrap_or_default().into(),
        video_duration: number(&video["duration"]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn probe_reads_what_matters_and_skips_cover_art() {
        let p = read_probe(&json!({
            "format": {"duration": "60.5", "bit_rate": "8000000"},
            "streams": [
                {"index": 0, "codec_type": "video", "width": 600, "height": 900, "disposition": {"attached_pic": 1}},
                {"index": 1, "codec_type": "video", "codec_name": "hevc", "pix_fmt": "yuv420p10le", "duration": "60.4", "width": 3840, "height": 1600, "color_transfer": "smpte2084", "avg_frame_rate": "24/1", "field_order": "progressive",
                 "side_data_list": [{"dv_profile": 8}]},
                {"index": 2, "codec_type": "audio", "tags": {"language": "eng"}}, {"index": 3, "codec_type": "audio"},
                {"index": 4, "codec_type": "subtitle", "codec_name": "subrip", "disposition": {"forced": 1}, "tags": {"language": "por"}},
                {"index": 5, "codec_type": "subtitle", "codec_name": "hdmv_pgs_subtitle", "tags": {"language": "por", "title": "European"}},
            ]
        })).unwrap();
        assert_eq!(p, Probe { duration: 60.5, fps: 24.0, width: 3840, height: 1600, bitrate: Some(8_000_000), audio_tracks: 2,
            text_subtitles: vec![4], image_subtitles: 1, audio_languages: vec!["eng".into(), "und".into()], subtitle_languages: vec!["pt-pt".into()], hdr: true, dolby_vision_only: false, interlaced: false,
            codec: "hevc".into(), pixel_format: "yuv420p10le".into(), video_duration: Some(60.4) });
        assert!(read_probe(&json!({"format": {}, "streams": []})).is_err());
    }

    #[test]
    fn events_survive_the_trip() {
        for e in [Event::Progress(0.5), Event::Done, Event::Failed("x".into())] {
            assert_eq!(serde_json::from_slice::<Event>(&serde_json::to_vec(&e).unwrap()).unwrap(), e);
        }
    }
}
