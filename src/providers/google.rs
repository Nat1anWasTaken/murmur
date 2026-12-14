//! Google Cloud Speech-to-Text v1 `speech:recognize` with an API key, and
//! the Gemini API's transcription models. Neither streams over plain HTTP
//! with a key, so speech is cut at pauses (see `chunked`).

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};

use super::azure::LOCALES;
use super::chunked::{self, Clip, ReqError, Transcribe, send_json};
use super::schema::{Choice, Field, get_bool, get_list, get_str};
use super::{AudioRx, EventSink, Mode, Provider, Settings, api_key, check, http, pcm_bytes};

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

// ---------- Google Cloud Speech-to-Text ----------

pub struct GoogleCloud;

const GC_ENV: &str = "GOOGLE_CLOUD_API_KEY";
const GC_URL: &str = "https://speech.googleapis.com/v1/speech:recognize";

#[async_trait]
impl Provider for GoogleCloud {
    fn id(&self) -> &'static str {
        "google"
    }

    fn name(&self) -> &'static str {
        "Google Cloud"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(GC_ENV)
    }

    fn mode(&self) -> Mode {
        Mode::Chunked
    }

    fn schema(&self, _s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(GC_ENV),
            Field::select(
                "model",
                "Model",
                "Speech-to-Text v1 model. The key's project needs the Speech-to-Text API enabled. Chirp needs OAuth, so it isn't offered.",
                "latest_long",
                &[
                    ("latest_long", "Latest long"),
                    ("latest_short", "Latest short"),
                    ("default", "Default"),
                    ("video", "Video"),
                    ("phone_call", "Phone call"),
                    ("medical_conversation", "Medical conversation"),
                    ("medical_dictation", "Medical dictation"),
                ],
            )
            .custom(),
            Field::select_from(
                "language",
                "Language",
                "The spoken language (required by Google).",
                "en-US",
                LOCALES[1..].iter().map(|(v, l)| Choice::new(*v, *l)).collect(),
            )
            .custom(),
            Field::tags("alternative_languages", "Other languages", "Up to 3 more languages the speech may be in.", "e.g. zh-TW, ja-JP"),
            Field::tags("phrases", "Phrase hints", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
            Field::toggle("punctuation", "Punctuation", "Add punctuation.", true),
            Field::toggle("profanity_filter", "Profanity filter", "Mask profanity.", false),
        ];
        f.extend(chunked::fields());
        f
    }

    fn summary(&self, s: &Settings) -> String {
        format!("{} · {}", get_str(s, "model"), get_str(s, "language"))
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        // No cheap read-only call takes an API key, so recognize a moment of silence.
        let t = GcRequest::new(s)?;
        match t.transcribe(Clip { samples: vec![0; 1600], rate: chunked::RATE }).await {
            Ok(_) => Ok("Key works".into()),
            Err(ReqError::Fatal(e) | ReqError::Retryable(e)) => bail!("{e}"),
        }
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        chunked::run(self.name(), s, audio, sink, Arc::new(GcRequest::new(s)?)).await
    }
}

struct GcRequest {
    client: reqwest::Client,
    key: String,
    config: Value,
}

impl GcRequest {
    fn new(s: &Settings) -> Result<Self> {
        Ok(Self { client: http(), key: api_key(s, GC_ENV, "Google Cloud")?, config: gc_config(s) })
    }
}

fn gc_config(s: &Settings) -> Value {
    let mut c = json!({
        "encoding": "LINEAR16",
        "sampleRateHertz": chunked::RATE,
        "languageCode": get_str(s, "language"),
        "model": get_str(s, "model"),
        "enableAutomaticPunctuation": get_bool(s, "punctuation"),
        "profanityFilter": get_bool(s, "profanity_filter"),
    });
    let alt: Vec<String> = get_list(s, "alternative_languages").into_iter().take(3).collect();
    if !alt.is_empty() {
        c["alternativeLanguageCodes"] = json!(alt);
    }
    let phrases = get_list(s, "phrases");
    if !phrases.is_empty() {
        c["speechContexts"] = json!([{"phrases": phrases}]);
    }
    c
}

/// Join the results' top alternatives.
fn gc_text(v: &Value) -> String {
    let parts: Vec<&str> =
        v["results"].as_array().into_iter().flatten().filter_map(|r| r["alternatives"][0]["transcript"].as_str()).map(str::trim).collect();
    parts.join(" ")
}

#[async_trait]
impl Transcribe for GcRequest {
    async fn transcribe(&self, clip: Clip) -> Result<String, ReqError> {
        let body = json!({"config": self.config, "audio": {"content": b64(&pcm_bytes(&clip.samples))}});
        let v = send_json(self.client.post(GC_URL).header("x-goog-api-key", &self.key).json(&body)).await?;
        Ok(gc_text(&v))
    }
}

// ---------- Gemini ----------

pub struct Gemini;

const GEMINI_ENV: &str = "GEMINI_API_KEY";
const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const PROMPT: &str =
    "Transcribe the speech in this audio verbatim, in the language spoken. Output only the transcript, or nothing if there is no speech.";

/// Dedicated transcription models take a transcription config; general
/// models are prompted instead.
fn is_transcribe_model(model: &str) -> bool {
    model.contains("transcribe")
}

#[async_trait]
impl Provider for Gemini {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn name(&self) -> &'static str {
        "Gemini"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(GEMINI_ENV)
    }

    fn mode(&self) -> Mode {
        Mode::Chunked
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(GEMINI_ENV),
            Field::select(
                "model",
                "Model",
                "Gemini Transcribe is made for speech to text. General models are asked to transcribe with a prompt.",
                "gemini-transcribe-1",
                &[
                    ("gemini-transcribe-1", "Gemini Transcribe 1"),
                    ("gemini-3.5-transcribe", "Gemini 3.5 Transcribe"),
                    ("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite (prompted)"),
                ],
            )
            .custom()
            .dynamic("models"),
        ];
        if is_transcribe_model(&get_str(s, "model")) {
            f.extend([
                Field::tags("languages", "Languages", "Optional language codes to expect, e.g. en-US, zh-TW. Empty detects them.", "automatic"),
                Field::tags("vocabulary", "Key terms", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
                Field::select(
                    "mode",
                    "Style",
                    "Verbatim keeps every word; clean drops fillers and formats the text.",
                    "VERBATIM",
                    &[("VERBATIM", "Verbatim"), ("SMART", "Clean")],
                ),
            ]);
        } else {
            f.push(Field::text("prompt", "Prompt", "Instructions sent with each clip.", PROMPT, PROMPT));
        }
        f.extend(chunked::fields());
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let langs = get_list(s, "languages");
        format!("{} · {}", get_str(s, "model"), if langs.is_empty() { "auto".into() } else { langs.join(",") })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, GEMINI_ENV, "Gemini")?;
        check(http().get(format!("{GEMINI_BASE}/models?pageSize=1")).header("x-goog-api-key", key).send().await?).await?;
        Ok("Key works".into())
    }

    async fn fetch_options(&self, source: &str, s: &Settings) -> Result<Vec<Choice>> {
        if source != "models" {
            bail!("unknown list");
        }
        let key = api_key(s, GEMINI_ENV, "Gemini")?;
        let resp = http().get(format!("{GEMINI_BASE}/models?pageSize=1000")).header("x-goog-api-key", key).send().await?;
        let v: Value = check(resp).await?.json().await?;
        let list = v["models"].as_array().ok_or_else(|| anyhow!("unexpected response"))?;
        Ok(list
            .iter()
            .filter(|m| m["supportedGenerationMethods"].as_array().is_some_and(|a| a.iter().any(|x| x == "generateContent")))
            .filter_map(|m| {
                let id = m["name"].as_str()?.strip_prefix("models/")?;
                (is_transcribe_model(id) || id.contains("flash")).then(|| Choice::new(id, m["displayName"].as_str().unwrap_or(id)))
            })
            .collect())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let model = get_str(s, "model");
        let t = GeminiRequest {
            client: http(),
            key: api_key(s, GEMINI_ENV, "Gemini")?,
            url: format!("{GEMINI_BASE}/models/{model}:generateContent"),
            settings: s.clone(),
        };
        chunked::run(self.name(), s, audio, sink, Arc::new(t)).await
    }
}

struct GeminiRequest {
    client: reqwest::Client,
    key: String,
    url: String,
    settings: Settings,
}

fn gemini_body(s: &Settings, wav: &[u8]) -> Value {
    let audio = json!({"inlineData": {"mimeType": "audio/wav", "data": b64(wav)}});
    if is_transcribe_model(&get_str(s, "model")) {
        let mut cfg = json!({"mode": get_str(s, "mode")});
        let langs = get_list(s, "languages");
        if !langs.is_empty() {
            cfg["languageCodes"] = json!(langs);
        }
        let vocab = get_list(s, "vocabulary");
        if !vocab.is_empty() {
            cfg["customVocabulary"] = json!(vocab);
        }
        json!({"contents": [{"parts": [audio]}], "generationConfig": {"audioTranscriptionConfig": cfg}})
    } else {
        let prompt = get_str(s, "prompt");
        let prompt = if prompt.trim().is_empty() { PROMPT.to_string() } else { prompt };
        json!({"contents": [{"parts": [{"text": prompt}, audio]}], "generationConfig": {"temperature": 0}})
    }
}

/// Transcription parts carry `audioTranscription`; prompted models answer in `text`.
fn gemini_text(v: &Value) -> String {
    let parts = v["candidates"][0]["content"]["parts"].as_array().cloned().unwrap_or_default();
    let texts: Vec<&str> = parts
        .iter()
        .filter_map(|p| p["audioTranscription"]["text"].as_str().or(p["text"].as_str()))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    texts.join(" ")
}

#[async_trait]
impl Transcribe for GeminiRequest {
    async fn transcribe(&self, clip: Clip) -> Result<String, ReqError> {
        let body = gemini_body(&self.settings, &clip.wav());
        let v = send_json(self.client.post(&self.url).header("x-goog-api-key", &self.key).json(&body)).await?;
        Ok(gemini_text(&v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_cloud_shapes() {
        let mut s = Settings::new();
        crate::providers::fill(&GoogleCloud, &mut s);
        s.insert("alternative_languages".into(), crate::providers::schema::parse_tags("a, b, c, d"));
        let c = gc_config(&s);
        assert_eq!(c["languageCode"], "en-US");
        assert_eq!(c["sampleRateHertz"], 16000);
        assert_eq!(c["alternativeLanguageCodes"].as_array().unwrap().len(), 3);
        let v: Value =
            serde_json::from_str(r#"{"results":[{"alternatives":[{"transcript":"hello there"}]},{"alternatives":[{"transcript":" how are you"}]}]}"#)
                .unwrap();
        assert_eq!(gc_text(&v), "hello there how are you");
    }

    #[test]
    fn gemini_shapes() {
        let mut s = Settings::new();
        crate::providers::fill(&Gemini, &mut s);
        let b = gemini_body(&s, b"RIFF");
        assert_eq!(b["generationConfig"]["audioTranscriptionConfig"]["mode"], "VERBATIM");
        assert_eq!(b["contents"][0]["parts"][0]["inlineData"]["mimeType"], "audio/wav");
        s.insert("model".into(), "gemini-3.5-flash-lite".into());
        crate::providers::fill(&Gemini, &mut s);
        let b = gemini_body(&s, b"RIFF");
        assert!(b["contents"][0]["parts"][0]["text"].as_str().unwrap().contains("verbatim"));
        let v: Value = serde_json::from_str(
            r#"{"candidates":[{"content":{"parts":[{"audioTranscription":{"text":"Hello.","speakerLabel":"spk:0"}},{"audioTranscription":{"text":"Hi."}}]}}]}"#,
        )
        .unwrap();
        assert_eq!(gemini_text(&v), "Hello. Hi.");
    }
}
