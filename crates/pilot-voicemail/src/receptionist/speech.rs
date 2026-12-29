use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, Url, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

const MAX_WAV_BYTES: usize = 2_097_152;
const MAX_JSON_BYTES: usize = 65_536;

#[derive(Clone)]
pub(super) struct Speech {
    client: Client,
    endpoint: Url,
    token: Arc<str>,
    slots: Arc<Semaphore>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Voice {
    pub(super) id: String,
    pub(super) name: String,
}

impl Speech {
    pub(super) fn new(endpoint: &str, token: String, concurrency: usize) -> Result<Self> {
        let endpoint = Url::parse(endpoint).context("invalid receptionist speech endpoint")?;
        let internal = endpoint.host_str().is_some_and(|host| {
            host == "localhost"
                || host == "127.0.0.1"
                || host == "[::1]"
                || (host.starts_with("srv-captain--")
                    && host.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    }))
        });
        ensure!(
            internal
                && matches!(endpoint.scheme(), "http" | "https")
                && endpoint.path() == "/"
                && endpoint.query().is_none()
                && endpoint.fragment().is_none()
                && endpoint.username().is_empty()
                && endpoint.password().is_none(),
            "the speech endpoint must be a private CapRover service or loopback"
        );
        ensure!((1..=8).contains(&concurrency), "invalid speech concurrency");
        ensure!(
            token.len() >= 32 && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "a strong receptionist speech token is required"
        );
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(8))
            .build()?;
        Ok(Self {
            client,
            endpoint,
            token: token.into(),
            slots: Arc::new(Semaphore::new(concurrency)),
        })
    }

    async fn request(&self, request: RequestBuilder, limit: usize) -> Result<Vec<u8>> {
        let _slot = self
            .slots
            .try_acquire()
            .context("speech service at capacity")?;
        let Ok(response) = request.bearer_auth(&*self.token).send().await else {
            bail!("speech service unavailable");
        };
        ensure!(
            response.status() != reqwest::StatusCode::FAILED_DEPENDENCY,
            "Voice Studio rejected synthesis. Check the engine, model licence, and service key."
        );
        ensure!(
            response.status().is_success(),
            "speech service rejected the request"
        );
        let mut response = response;
        let mut output = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("speech response interrupted"))?;
            let Some(chunk) = chunk else { break };
            ensure!(
                output.len() + chunk.len() <= limit,
                "speech response exceeds its limit"
            );
            output.extend_from_slice(&chunk);
        }
        Ok(output)
    }

    pub(super) async fn voices(&self) -> Result<Vec<Voice>> {
        let request = self.client.get(self.endpoint.join("voices")?);
        let voices: Vec<Voice> =
            serde_json::from_slice(&self.request(request, MAX_JSON_BYTES).await?)
                .map_err(|_| anyhow::anyhow!("invalid voice list"))?;
        ensure!(voices.len() <= 256, "too many voice profiles");
        Ok(voices)
    }

    pub(super) async fn synthesize(&self, voice_id: &str, text: &str) -> Result<Vec<u8>> {
        ensure!(
            !text.trim().is_empty() && text.len() <= 2_000,
            "invalid prompt length"
        );
        let request = self
            .client
            .post(self.endpoint.join("synthesize")?)
            .json(&serde_json::json!({ "voice_id": voice_id, "text": text }));
        let wav = self.request(request, MAX_WAV_BYTES).await?;
        ensure!(
            wav.get(..4) == Some(b"RIFF") && wav.get(8..12) == Some(b"WAVE"),
            "invalid speech audio"
        );
        Ok(wav)
    }

    pub(super) async fn transcribe(&self, wav: Vec<u8>) -> Result<String> {
        #[derive(Deserialize)]
        struct Transcript {
            text: String,
        }
        ensure!(wav.len() <= MAX_WAV_BYTES, "utterance exceeds its limit");
        let request = self
            .client
            .post(self.endpoint.join("transcribe")?)
            .header(reqwest::header::CONTENT_TYPE, "audio/wav")
            .body(wav);
        let transcript: Transcript =
            serde_json::from_slice(&self.request(request, MAX_JSON_BYTES).await?)
                .map_err(|_| anyhow::anyhow!("invalid transcript response"))?;
        ensure!(
            transcript.text.len() <= 2_048,
            "transcript exceeds its limit"
        );
        Ok(transcript.text)
    }
}
