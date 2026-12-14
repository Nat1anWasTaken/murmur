//! Azure AI Speech fast transcription. Batch only through REST, so speech
//! is cut at pauses (see `chunked`).

use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};

use super::chunked::{self, Clip, ReqError, Transcribe, send_json};
use super::schema::{Field, get_list, get_str};
use super::{AudioRx, EventSink, Mode, Provider, Settings, api_key, check, http};

pub struct Azure;

const ENV: &str = "AZURE_SPEECH_KEY";
const API_VERSION: &str = "2025-10-15";

pub const LOCALES: &[(&str, &str)] = &[
    ("", "Detect (multilingual model)"),
    ("en-US", "English (US)"),
    ("en-GB", "English (UK)"),
    ("en-IN", "English (India)"),
    ("zh-CN", "Chinese (Mandarin, Simplified)"),
    ("zh-TW", "Chinese (Taiwanese Mandarin)"),
    ("zh-HK", "Chinese (Cantonese)"),
    ("ja-JP", "Japanese"),
    ("ko-KR", "Korean"),
    ("es-ES", "Spanish (Spain)"),
    ("es-MX", "Spanish (Mexico)"),
    ("fr-FR", "French"),
    ("de-DE", "German"),
    ("it-IT", "Italian"),
    ("pt-BR", "Portuguese (Brazil)"),
    ("pt-PT", "Portuguese (Portugal)"),
    ("nl-NL", "Dutch"),
    ("ru-RU", "Russian"),
    ("pl-PL", "Polish"),
    ("tr-TR", "Turkish"),
    ("ar-SA", "Arabic"),
    ("hi-IN", "Hindi"),
    ("vi-VN", "Vietnamese"),
    ("th-TH", "Thai"),
    ("id-ID", "Indonesian"),
];

fn endpoint(s: &Settings) -> Result<String> {
    let custom = get_str(s, "endpoint");
    let custom = custom.trim().trim_end_matches('/');
    if !custom.is_empty() {
        return Ok(custom.to_string());
    }
    let region = get_str(s, "region");
    let region = region.trim();
    if region.is_empty() {
        bail!("Set the Azure region (or endpoint) in Settings (,).");
    }
    Ok(format!("https://{region}.api.cognitive.microsoft.com"))
}

#[async_trait]
impl Provider for Azure {
    fn id(&self) -> &'static str {
        "azure"
    }

    fn name(&self) -> &'static str {
        "Azure Speech"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn mode(&self) -> Mode {
        Mode::Chunked
    }

    fn schema(&self, _s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(ENV),
            Field::text("region", "Region", "Your Speech resource's region, e.g. eastus or westeurope.", "", "e.g. eastus"),
            Field::text(
                "endpoint",
                "Endpoint",
                "Optional. Your resource's endpoint, used instead of the region, e.g. https://name.cognitiveservices.azure.com",
                "",
                "https://<resource>.cognitiveservices.azure.com",
            ),
            Field::select("locale", "Language", "Leave on detect to let the multilingual model choose.", "", LOCALES).custom(),
            Field::tags("phrases", "Phrase list", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
            Field::select(
                "profanity",
                "Profanity",
                "How profanity is shown.",
                "Masked",
                &[("Masked", "Masked"), ("Removed", "Removed"), ("Tags", "Tagged"), ("None", "As spoken")],
            ),
        ];
        f.extend(chunked::fields());
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let l = get_str(s, "locale");
        format!("fast transcription · {}", if l.is_empty() { "auto" } else { &l })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "Azure Speech")?;
        let resp = http()
            .post(format!("{}/sts/v1.0/issueToken", endpoint(s)?))
            .header("Ocp-Apim-Subscription-Key", key)
            .header("Content-Length", "0")
            .send()
            .await?;
        check(resp).await?;
        Ok("Key works".into())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let t = Request {
            client: http(),
            url: format!("{}/speechtotext/transcriptions:transcribe?api-version={API_VERSION}", endpoint(s)?),
            key: api_key(s, ENV, "Azure Speech")?,
            definition: definition(s).to_string(),
        };
        chunked::run(self.name(), s, audio, sink, Arc::new(t)).await
    }
}

fn definition(s: &Settings) -> Value {
    let mut d = json!({"profanityFilterMode": get_str(s, "profanity")});
    let l = get_str(s, "locale");
    if !l.is_empty() {
        d["locales"] = json!([l]);
    }
    let phrases = get_list(s, "phrases");
    if !phrases.is_empty() {
        d["phraseList"] = json!({"phrases": phrases});
    }
    d
}

struct Request {
    client: reqwest::Client,
    url: String,
    key: String,
    definition: String,
}

#[async_trait]
impl Transcribe for Request {
    async fn transcribe(&self, clip: Clip) -> Result<String, ReqError> {
        let audio = Part::bytes(clip.wav()).file_name("audio.wav").mime_str("audio/wav").expect("valid mime");
        let form = Form::new().part("audio", audio).text("definition", self.definition.clone());
        let v = send_json(self.client.post(&self.url).header("Ocp-Apim-Subscription-Key", &self.key).multipart(form)).await?;
        Ok(text(&v))
    }
}

fn text(v: &Value) -> String {
    v["combinedPhrases"].as_array().into_iter().flatten().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_response() {
        let mut s = Settings::new();
        crate::providers::fill(&Azure, &mut s);
        assert!(endpoint(&s).is_err());
        s.insert("region".into(), "eastus".into());
        assert_eq!(endpoint(&s).unwrap(), "https://eastus.api.cognitive.microsoft.com");
        s.insert("phrases".into(), crate::providers::schema::parse_tags("Contoso"));
        let d = definition(&s);
        assert!(d.get("locales").is_none());
        assert_eq!(d["phraseList"]["phrases"][0], "Contoso");
        let v: Value = serde_json::from_str(r#"{"durationMilliseconds":1200,"combinedPhrases":[{"text":"Hello world."}],"phrases":[]}"#).unwrap();
        assert_eq!(text(&v), "Hello world.");
    }
}
