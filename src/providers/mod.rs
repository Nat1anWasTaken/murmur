//! Speech-to-text providers.

pub mod alibaba;
pub mod assemblyai;
pub mod azure;
pub mod cartesia;
pub mod chunked;
pub mod deepgram;
pub mod demo;
pub mod elevenlabs;
pub mod gladia;
pub mod google;
pub mod inworld;
pub mod languages;
pub mod meta;
pub mod mistral;
pub mod openai;
pub mod openai_compat;
pub mod openrouter;
pub mod phrases;
pub mod revai;
pub mod schema;
pub mod soniox;
pub mod speechmatics;
pub mod vad;
pub mod ws;
pub mod xai;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use tokio::sync::mpsc;

pub use schema::{Choice, Field};

pub type Settings = toml::Table;
pub type AudioRx = mpsc::Receiver<Vec<i16>>;
pub type EventTx = mpsc::UnboundedSender<(u64, ProviderEvent)>;

/// A piece of recognized speech. Times are seconds on the transcript timeline.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Utt {
    pub speaker: Option<String>,
    pub text: String,
    pub start: f64,
    pub end: f64,
}

impl Utt {
    pub fn new(speaker: Option<String>, text: impl Into<String>, start: f64, end: f64) -> Self {
        Self { speaker, text: text.into(), start, end }
    }
}

#[derive(Debug)]
pub enum ProviderEvent {
    Connected,
    /// Replaces the current in-progress text.
    Interim(Vec<Utt>),
    /// Appended to the transcript; clears in-progress text.
    Final(Vec<Utt>),
    Info(String),
    Error(String),
    /// The session task finished.
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Diarization {
    On,
    Off,
    Unsupported,
}

/// How a provider turns audio into text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Audio streams to the service, which returns text as you speak.
    Streaming,
    /// The service has no streaming API: speech is cut at pauses on this
    /// device and each utterance is uploaded once it ends (see `chunked`).
    Chunked,
    /// Runs without a service (the demo).
    Local,
}

impl Mode {
    pub fn describe(self) -> &'static str {
        match self {
            Mode::Streaming => "Streaming speech to text",
            Mode::Chunked => "Transcribed at each pause",
            Mode::Local => "Runs locally",
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Key of the provider's table in the config file.
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn schema(&self, s: &Settings) -> Vec<Field>;
    /// Fix up values that are invalid after another field changed.
    fn normalize(&self, _s: &mut Settings) {}
    /// Short description for the header, e.g. "nova-3 · multi".
    fn summary(&self, s: &Settings) -> String;
    fn mode(&self) -> Mode {
        Mode::Streaming
    }
    /// The Bool field that turns speaker labels on, if the provider can
    /// label speakers. The `l` key and the MCP status use it.
    fn speaker_labels_key(&self) -> Option<&'static str> {
        None
    }
    fn diarization(&self, s: &Settings) -> Diarization {
        match self.speaker_labels_key() {
            Some(k) if schema::get_bool(s, k) => Diarization::On,
            Some(_) => Diarization::Off,
            None => Diarization::Unsupported,
        }
    }
    fn sample_rate(&self) -> u32 {
        16_000
    }
    fn needs_audio(&self) -> bool {
        true
    }
    /// Environment variable used when the API key field is empty.
    fn env_var(&self) -> Option<&'static str>;
    /// False for services that work without a key (a local server).
    fn key_required(&self) -> bool {
        self.env_var().is_some()
    }
    async fn test_key(&self, s: &Settings) -> Result<String>;
    async fn fetch_options(&self, _key: &str, _s: &Settings) -> Result<Vec<Choice>> {
        bail!("This list can't be refreshed")
    }
    /// Stream audio until `audio` closes, then flush and return.
    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()>;
}

pub fn registry(demo: bool) -> Vec<Arc<dyn Provider>> {
    let mut v: Vec<Arc<dyn Provider>> = vec![
        Arc::new(deepgram::Deepgram),
        Arc::new(assemblyai::AssemblyAi),
        Arc::new(speechmatics::Speechmatics),
        Arc::new(soniox::Soniox),
        Arc::new(elevenlabs::ElevenLabs),
        Arc::new(gladia::Gladia),
        Arc::new(revai::RevAi),
        Arc::new(xai::Xai),
        Arc::new(mistral::Mistral),
        Arc::new(cartesia::Cartesia),
        Arc::new(inworld::Inworld),
        Arc::new(meta::Meta),
        Arc::new(alibaba::Alibaba),
        Arc::new(openai::OpenAi),
        Arc::new(openrouter::OpenRouter),
        Arc::new(google::Gemini),
        Arc::new(google::GoogleCloud),
        Arc::new(azure::Azure),
    ];
    v.extend(openai_compat::specs().into_iter().map(|s| Arc::new(openai_compat::Compat(s)) as Arc<dyn Provider>));
    if demo {
        v.insert(0, Arc::new(demo::Demo));
    }
    v
}

/// Channel from a running session back to the app. Shifts provider-relative
/// timestamps onto the transcript timeline and tracks reconnect offsets.
pub struct EventSink {
    tx: EventTx,
    session: u64,
    base: f64,
    rate: u32,
    offset: Mutex<f64>,
    connected: AtomicBool,
    samples: AtomicU64,
}

impl EventSink {
    pub fn new(tx: EventTx, session: u64, base: f64, rate: u32) -> Self {
        Self { tx, session, base, rate, offset: Mutex::new(base), connected: AtomicBool::new(false), samples: AtomicU64::new(0) }
    }

    fn send(&self, e: ProviderEvent) {
        let _ = self.tx.send((self.session, e));
    }

    fn shift(&self, mut u: Vec<Utt>) -> Vec<Utt> {
        let off = *self.offset.lock().unwrap();
        for x in &mut u {
            x.start += off;
            x.end += off;
        }
        u
    }

    pub fn connected(&self) {
        self.connected.store(true, Ordering::SeqCst);
        self.send(ProviderEvent::Connected);
    }

    pub fn was_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn interim(&self, u: Vec<Utt>) {
        let u = self.shift(u);
        self.send(ProviderEvent::Interim(u));
    }

    pub fn final_(&self, u: Vec<Utt>) {
        let u: Vec<Utt> = self.shift(u).into_iter().filter(|u| !u.text.trim().is_empty()).collect();
        if !u.is_empty() {
            self.send(ProviderEvent::Final(u));
        }
    }

    pub fn info(&self, s: impl Into<String>) {
        self.send(ProviderEvent::Info(s.into()));
    }

    pub fn error(&self, s: impl Into<String>) {
        self.send(ProviderEvent::Error(s.into()));
    }

    pub fn ended(&self) {
        self.send(ProviderEvent::Ended);
    }

    /// Count samples sent to the provider, for reconnect offsets.
    pub fn count(&self, n: usize) {
        self.samples.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Seconds of audio sent so far in this stream connection.
    pub fn stream_secs(&self) -> f64 {
        let off = *self.offset.lock().unwrap();
        self.base + self.samples.load(Ordering::Relaxed) as f64 / self.rate as f64 - off
    }

    /// Called before reconnecting: the new stream's time 0 is "now".
    pub fn mark_reconnect(&self) {
        let secs = self.samples.load(Ordering::Relaxed) as f64 / self.rate as f64;
        *self.offset.lock().unwrap() = self.base + secs;
        self.connected.store(false, Ordering::SeqCst);
    }
}

/// Run a provider with reconnects on dropped connections.
pub async fn run_session(provider: Arc<dyn Provider>, settings: Settings, mut audio: AudioRx, sink: EventSink) {
    let mut attempts = 0;
    loop {
        match provider.run(&settings, &mut audio, &sink).await {
            Ok(()) => break,
            Err(e) => {
                let audio_open = !audio.is_closed();
                if sink.was_connected() && audio_open && attempts < 3 {
                    attempts += 1;
                    tracing::warn!("{} connection lost: {e:#}", provider.name());
                    sink.info(format!("Connection lost, reconnecting ({attempts}/3)…"));
                    tokio::time::sleep(Duration::from_millis(800 * attempts)).await;
                    sink.mark_reconnect();
                    continue;
                }
                tracing::error!("{} failed: {e:#}", provider.name());
                sink.error(format!("{}: {e:#}", provider.name()));
                break;
            }
        }
    }
    sink.ended();
}

/// Fill defaults (the schema can depend on values, so repeat until stable)
/// and fix up values that don't fit the current model.
pub fn fill(p: &dyn Provider, s: &mut Settings) {
    for _ in 0..3 {
        schema::fill_defaults(&p.schema(s), s);
    }
    p.normalize(s);
    schema::fill_defaults(&p.schema(s), s);
}

// ---------- helpers shared by providers ----------

pub fn key_from(s: &Settings, env: &str) -> Option<String> {
    let k = schema::get_str(s, "api_key");
    let k = k.trim();
    if !k.is_empty() {
        return Some(k.to_string());
    }
    std::env::var(env).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub fn api_key(s: &Settings, env: &str, name: &str) -> Result<String> {
    key_from(s, env).ok_or_else(|| anyhow!("No {name} API key. Open Settings (,) to add one, or set {env}."))
}

pub fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    let mut v = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

pub fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent(concat!("murmur/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client")
}

/// Turn a non-2xx response into an error with the server's message.
pub async fn check(resp: reqwest::Response) -> Result<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    bail!("{}", http_error(status.as_u16(), &body))
}

pub fn http_error(status: u16, body: &str) -> String {
    let msg = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            let candidates = [
                v.pointer("/error/message"),
                v.pointer("/err_msg"),
                v.pointer("/error"),
                v.pointer("/message"),
                v.pointer("/detail"),
                v.pointer("/reason"),
            ];
            candidates.into_iter().flatten().find_map(|x| x.as_str().map(String::from))
        })
        .unwrap_or_else(|| body.chars().take(200).collect());
    let hint = match status {
        401 | 403 => " (check the API key)",
        402 => " (out of credits?)",
        429 => " (rate limited)",
        _ => "",
    };
    let msg = msg.trim();
    if msg.is_empty() { format!("HTTP {status}{hint}") } else { format!("HTTP {status}{hint}: {msg}") }
}

/// Split words into runs of the same speaker.
pub fn group_by_speaker<I>(words: I, delim: &str) -> Vec<Utt>
where
    I: IntoIterator<Item = (Option<String>, String, f64, f64)>,
{
    let mut out: Vec<Utt> = vec![];
    for (spk, text, start, end) in words {
        match out.last_mut() {
            Some(u) if u.speaker == spk => {
                if !u.text.is_empty() && !text.is_empty() {
                    u.text.push_str(delim);
                }
                u.text.push_str(&text);
                u.end = end;
            }
            _ => out.push(Utt::new(spk, text, start, end)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_runs() {
        let w = vec![
            (Some("0".into()), "Hi".into(), 0.0, 0.5),
            (Some("0".into()), "there.".into(), 0.5, 1.0),
            (Some("1".into()), "Hello!".into(), 1.2, 1.8),
        ];
        let g = group_by_speaker(w, " ");
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].text, "Hi there.");
        assert_eq!(g[0].end, 1.0);
        assert_eq!(g[1].speaker.as_deref(), Some("1"));
    }

    /// Checks every provider's schema, so a new provider can't ship with a
    /// broken settings page.
    #[test]
    fn providers_are_well_formed() {
        use schema::Kind;
        let reg = registry(true);
        let mut ids = std::collections::HashSet::new();
        for p in &reg {
            assert!(ids.insert(p.id()), "duplicate id {}", p.id());
            assert!(!p.id().contains(['.', ' ']), "{}: id is a config table key", p.id());
            assert!(p.name().chars().count() <= 13, "{}: name too long for the sidebar", p.name());
            let mut s = Settings::new();
            fill(p.as_ref(), &mut s);
            let fields = p.schema(&s);
            let mut keys = std::collections::HashSet::new();
            for f in &fields {
                assert!(keys.insert(f.key), "{}: duplicate field {}", p.id(), f.key);
                match &f.kind {
                    Kind::Select { default, options, custom, .. } => {
                        assert!(*custom || options.iter().any(|c| c.value == *default), "{}.{}: default not in options", p.id(), f.key);
                    }
                    Kind::Int { default, min, max, .. } => assert!((min..=max).contains(&default), "{}.{}", p.id(), f.key),
                    Kind::Float { default, min, max, .. } => assert!((min..=max).contains(&default), "{}.{}", p.id(), f.key),
                    Kind::Secret { env } => assert_eq!(Some(*env), p.env_var(), "{}: key field and env_var differ", p.id()),
                    _ => {}
                }
            }
            if let Some(k) = p.speaker_labels_key() {
                assert!(
                    fields.iter().any(|f| f.key == k && matches!(f.kind, Kind::Bool { .. })),
                    "{}: speaker_labels_key {k} isn't a Bool field",
                    p.id()
                );
            }
            if p.mode() != Mode::Local {
                assert!(p.env_var().is_some(), "{}: needs an env var for its key", p.id());
            }
            let _ = p.summary(&s);
        }
    }

    /// Network check: every provider's key test rejects a fake key with an
    /// auth error, so none of the check URLs is stale. `cargo test -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn key_checks_reject_fake_keys() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut bad = vec![];
        for p in registry(false) {
            if !p.key_required() {
                continue;
            }
            let mut s = Settings::new();
            fill(p.as_ref(), &mut s);
            s.insert("api_key".into(), "invalid-key-for-testing".into());
            s.insert("region".into(), if p.id() == "azure" { "eastus" } else { "" }.into());
            let r = p.test_key(&s).await;
            let msg = match &r {
                Ok(m) => format!("OK?! {m}"),
                Err(e) => format!("{e:#}"),
            };
            println!("{:<14} {msg:.110}", p.id());
            // AssemblyAI's token endpoint answers a bad key with 404 "Invalid API key".
            let stale = msg.contains("HTTP 404") && !msg.to_lowercase().contains("key");
            if r.is_ok() || stale || msg.contains("error sending request") {
                bad.push(format!("{}: {msg}", p.id()));
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }

    #[test]
    fn http_error_extracts_message() {
        let m = http_error(401, r#"{"error":{"message":"bad key"}}"#);
        assert_eq!(m, "HTTP 401 (check the API key): bad key");
    }
}
