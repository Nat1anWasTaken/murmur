//! OpenRouter has no streaming recognition, so speech is cut at pauses
//! and each utterance is sent to the transcription endpoint.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};

use super::chunked::{self, Clip, ReqError, Transcribe, send_json};
use super::languages::ISO;
use super::schema::{Choice, Field, Kind, get_str};
use super::{AudioRx, EventSink, Mode, Provider, Settings, api_key, http, http_error, key_from};

pub struct OpenRouter;

const ENV: &str = "OPENROUTER_API_KEY";
const BASE: &str = "https://openrouter.ai/api/v1";

#[async_trait]
impl Provider for OpenRouter {
    fn id(&self) -> &'static str {
        "openrouter"
    }

    fn name(&self) -> &'static str {
        "OpenRouter"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn schema(&self, _s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(ENV),
            Field::new(
                "model",
                "Model",
                "Any OpenRouter transcription model. Open the list to fetch the current catalog.",
                Kind::Select {
                    default: "openai/gpt-4o-transcribe",
                    options: Choice::list(&[
                        ("openai/gpt-4o-transcribe", "OpenAI: GPT-4o Transcribe"),
                        ("openai/gpt-4o-mini-transcribe", "OpenAI: GPT-4o mini Transcribe"),
                    ]),
                    custom: true,
                    dynamic: Some("openrouter_models"),
                },
            ),
            Field::new(
                "language",
                "Language",
                "Setting the spoken language improves accuracy.",
                Kind::Select { default: "", options: Choice::list(ISO), custom: true, dynamic: None },
            ),
            Field::new(
                "prompt",
                "Prompt",
                "Optional context or vocabulary for the model.",
                Kind::Text { default: "", placeholder: "e.g. Names: Nathan, Kubernetes" },
            ),
        ];
        f.extend(chunked::fields());
        f
    }

    fn mode(&self) -> Mode {
        Mode::Chunked
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        format!("{} · {}", get_str(s, "model"), if lang.is_empty() { "auto" } else { &lang })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "OpenRouter")?;
        let resp = http().get(format!("{BASE}/key")).bearer_auth(&key).send().await?;
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            bail!("{}", http_error(status, &body));
        }
        let v: Value = serde_json::from_str(&body).unwrap_or_default();
        Ok(match v["data"]["label"].as_str() {
            Some(l) if !l.is_empty() => format!("Key works ({l})"),
            _ => "Key works".into(),
        })
    }

    async fn fetch_options(&self, key: &str, s: &Settings) -> Result<Vec<Choice>> {
        if key != "openrouter_models" {
            bail!("unknown list");
        }
        let mut req = http().get(format!("{BASE}/models?output_modalities=transcription"));
        if let Some(k) = key_from(s, ENV) {
            req = req.bearer_auth(k);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let body = resp.text().await?;
        if !(200..300).contains(&status) {
            bail!("{}", http_error(status, &body));
        }
        let v: Value = serde_json::from_str(&body)?;
        let list = v["data"].as_array().or(v.as_array()).ok_or_else(|| anyhow!("unexpected response"))?;
        let mut out: Vec<Choice> = list
            .iter()
            .filter_map(|m| {
                let id = m["id"].as_str()?;
                let name = m["name"].as_str().unwrap_or(id);
                Some(Choice::new(id, name))
            })
            .collect();
        out.sort_by(|a, b| a.label.cmp(&b.label));
        Ok(out)
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "OpenRouter")?;
        let t = Request {
            client: http(),
            key,
            model: get_str(s, "model"),
            language: get_str(s, "language"),
            prompt: get_str(s, "prompt").trim().to_string(),
        };
        chunked::run(self.name(), s, audio, sink, Arc::new(t)).await
    }
}

struct Request {
    client: reqwest::Client,
    key: String,
    model: String,
    language: String,
    prompt: String,
}

#[async_trait]
impl Transcribe for Request {
    async fn transcribe(&self, clip: Clip) -> Result<String, ReqError> {
        let data = base64::engine::general_purpose::STANDARD.encode(clip.wav());
        let mut body = json!({"model": self.model, "input_audio": {"data": data, "format": "wav"}});
        if !self.language.is_empty() {
            body["language"] = self.language.clone().into();
        }
        if !self.prompt.is_empty() {
            body["prompt"] = self.prompt.clone().into();
        }
        let v = send_json(self.client.post(format!("{BASE}/audio/transcriptions")).bearer_auth(&self.key).json(&body)).await?;
        Ok(v["text"].as_str().unwrap_or_default().to_string())
    }
}
