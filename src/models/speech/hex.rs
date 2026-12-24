//! Native client for Hex's authenticated local transcription API.
//! Discovery is refreshed per request so restarting Hex needs no reconfiguration.
use std::{path::PathBuf, time::Duration};

use serde::Deserialize;
use super::{Ctx, ModelError};
use tokio::time::timeout;

pub(crate) const DOWNLOADS: &str = "https://anoma.ly/hex";

const MAX_DISCOVERY: usize = 8192;
const MAX_REPLY: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(40);

#[derive(Deserialize)]
struct Discovery {
    port: u16,
    token: String,
    #[serde(rename = "apiVersion")]
    api_version: serde_json::Value,
}

impl Discovery {
    fn load(path: &std::path::Path) -> Result<Self, ModelError> {
        use std::io::Read;
        let file = std::fs::File::open(path).map_err(|_| missing())?;
        let mut bytes = Vec::new();
        file.take(MAX_DISCOVERY as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| missing())?;
        if bytes.len() > MAX_DISCOVERY {
            return Err(missing());
        }
        let discovery: Self = serde_json::from_slice(&bytes).map_err(|_| missing())?;
        if discovery.port == 0 || discovery.token.is_empty() || discovery.token.len() > 4096
            || !(discovery.api_version.as_str() == Some("2") || discovery.api_version.as_u64() == Some(2))
        {
            return Err(missing());
        }
        Ok(discovery)
    }

    fn url(&self, route: &str) -> String {
        format!("http://127.0.0.1:{}{route}", self.port)
    }
}

fn discovery_path() -> Result<PathBuf, ModelError> {
    let root = if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    };
    root.map(|p| p.join("hex/local-api.json")).ok_or_else(missing)
}

fn missing() -> ModelError {
    ModelError::Unavailable(format!("Hex local API is unavailable. Install or open Hex and finish speech model setup: {DOWNLOADS}"))
}

#[derive(Clone)]
pub(super) struct Client {
    http: reqwest::Client,
    path: PathBuf,
}

impl Client {
    pub(super) fn new() -> Result<Self, ModelError> {
        Self::at(discovery_path()?)
    }

    fn at(path: PathBuf) -> Result<Self, ModelError> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(DEADLINE)
            .build()
            .map_err(|_| missing())?;
        Ok(Self { http, path })
    }

    async fn request(&self, wav: Vec<u8>, model: &str, language: &str) -> Result<String, ModelError> {
        let d = Discovery::load(&self.path)?;
        let response = self.http.post(d.url("/transcriptions"))
            .bearer_auth(&d.token)
            .query(&[("model", model), ("language", language)])
            .header("Content-Type", "audio/wav")
            .body(wav)
            .send().await.map_err(|_| ModelError::Transport("Hex local connection failed".into()))?;
        let payload = bounded_json(response).await?;
        payload["transcript"].as_str().map(str::to_owned)
            .ok_or_else(|| ModelError::Protocol("Hex did not return a transcript".into()))
    }

    pub(super) async fn transcribe(&self, ctx: &Ctx, wav: Vec<u8>, model: &str, language: &str) -> Result<String, ModelError> {
        ctx.check_budget()?;
        // One bounded retry only before committing any transcript. No desktop
        // actions are retried. Cancellation never commits a stale utterance.
        tokio::select! {
            biased;
            _ = ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled),
            result = timeout(DEADLINE, async {
                match self.request(wav.clone(), model, language).await {
                    Err(ModelError::Transport(ref msg)) if matches!(msg.as_str(), "HTTP 502" | "HTTP 503" | "HTTP 504" | "Hex local connection failed") => {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        self.request(wav, model, language).await
                    }
                    result => result,
                }
            }) => result.map_err(|_| ModelError::DeadlineExceeded)?,
        }
    }
}

async fn bounded_json(mut response: reqwest::Response) -> Result<serde_json::Value, ModelError> {
    if !response.status().is_success() {
        return Err(ModelError::Transport(format!("HTTP {}", response.status().as_u16())));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ModelError::Transport("Hex response interrupted".into()))? {
        if data.len() + chunk.len() > MAX_REPLY {
            return Err(ModelError::Protocol("Hex response exceeds size limit".into()));
        }
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data).map_err(|_| ModelError::Protocol("Invalid Hex response".into()))
}

/// Authenticated readiness check; no recording, transcription, or exposed token.
pub(crate) async fn probe() -> Result<(), crate::diagnostics::ProbeFailure> {
    use crate::diagnostics::ProbeFailure;
    let client = Client::new().map_err(|_| ProbeFailure::Endpoint)?;
    let d = Discovery::load(&client.path).map_err(|_| ProbeFailure::Endpoint)?;
    let response = client.http.get(d.url("/health"))
        .bearer_auth(&d.token).timeout(Duration::from_secs(4))
        .send().await.map_err(|_| ProbeFailure::Http)?;
    if !response.status().is_success() {
        return Err(ProbeFailure::Status(response.status().as_u16()));
    }
    let health = bounded_json(response).await.map_err(|_| ProbeFailure::Http)?;
    if health["apiVersion"].as_str() == Some("2") || health["apiVersion"].as_u64() == Some(2) {
        Ok(())
    } else {
        Err(ProbeFailure::Http)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::{AsyncReadExt, AsyncWriteExt, AsyncBufReadExt, BufReader}, net::TcpListener};

    fn write_discovery(path: &std::path::Path, port: u16) {
        std::fs::write(path, serde_json::json!({"port":port,"token":"fake-test-token","apiVersion":"2"}).to_string()).unwrap();
    }

    async fn serve(listener: TcpListener, status: &str, body: &str) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
        }
        let h = headers.to_ascii_lowercase();
        assert!(h.starts_with("post /transcriptions?model=parakeet_unified_en&language=en "));
        assert!(h.contains("authorization: bearer fake-test-token\r\n"));
        assert!(h.contains("content-type: audio/wav\r\n"));
        let length = h.lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap().parse::<usize>().unwrap();
        let mut input = vec![0; length];
        socket.read_exact(&mut input).await.unwrap();
        assert_eq!(input, b"RIFF-test-WAVE");
        let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        socket.get_mut().write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn raw_hex_discovery_refresh_and_authentication() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local-api.json");
        let client = Client::at(path.clone()).unwrap();
        assert!(client.request(b"RIFF-test-WAVE".to_vec(), "parakeet_unified_en", "en").await.is_err());
        for text in ["first", "second"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            write_discovery(&path, listener.local_addr().unwrap().port());
            let body = serde_json::json!({"transcript":text}).to_string();
            let ((), result) = tokio::join!(serve(listener, "200 OK", &body), client.request(b"RIFF-test-WAVE".to_vec(), "parakeet_unified_en", "en"));
            assert_eq!(result.unwrap(), text);
        }
        std::fs::write(path.clone(), r#"{"port":0,"token":"fake-test-token","apiVersion":"2"}"#).unwrap();
        assert!(Discovery::load(&path).is_err());
    }

    #[test]
    fn native_provider_is_local_and_speech_only() {
        use crate::{config::ProviderConfig, models::{CapabilityRole, Catalog, DisclosureTier, WireProtocol}};
        let catalog = Catalog::builtin();
        let provider = ProviderConfig { kind: "hex-local".into(), ..Default::default() };
        let route = catalog.resolve_provider("hex-test", &provider, CapabilityRole::Speech).unwrap();
        assert_eq!(route.protocol, WireProtocol::HexTranscribe);
        assert_eq!(route.disclosure, DisclosureTier::Local);
        assert_eq!(route.model.as_deref(), Some("parakeet_unified_en"));
        assert!(!catalog.supports_role(&provider, CapabilityRole::Brain));
        let remote = ProviderConfig { endpoint: Some("https://example.org".into()), ..provider };
        assert!(catalog.resolve_provider("hex-test", &remote, CapabilityRole::Speech).is_err());
    }
}
