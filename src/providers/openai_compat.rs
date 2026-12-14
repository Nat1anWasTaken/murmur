//! Services with an OpenAI-style `POST {base}/audio/transcriptions` endpoint
//! (multipart upload, `{"text": …}` back). They have no streaming API, so
//! they run through [`chunked`]. Each service is a [`Spec`]: adding one is a
//! table entry, and anything it does differently goes in `extra_fields` and
//! `extra_form`.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use super::chunked::{self, Clip, ReqError, Transcribe, send_json};
use super::languages::ISO;
use super::schema::{Choice, Field, get_str};
use super::{AudioRx, EventSink, Mode, Provider, Settings, check, http, key_from};

pub struct Spec {
    pub id: &'static str,
    pub name: &'static str,
    pub env: &'static str,
    /// Fixed API base, e.g. `https://api.groq.com/openai/v1`. Empty means the
    /// user sets it (a self-hosted server), and the key becomes optional.
    pub base: &'static str,
    pub models: &'static [(&'static str, &'static str)],
    /// Help text for the model field.
    pub model_help: &'static str,
    /// Which ids from `GET {base}/models` are speech-to-text models. `None`
    /// means the service can't list them.
    pub model_filter: Option<fn(&Value) -> bool>,
    /// Whether the service takes a `prompt` field.
    pub prompt: bool,
    /// URL that answers 2xx only for a valid key, if `{base}/models` doesn't
    /// need one.
    pub key_check: Option<&'static str>,
    /// Fields of this service only, shown after the common ones.
    pub extra_fields: fn(&Settings) -> Vec<Field>,
    /// Add this service's own form fields to a request.
    pub extra_form: fn(&Settings, Form) -> Form,
}

fn no_fields(_: &Settings) -> Vec<Field> {
    vec![]
}

fn no_form(_: &Settings, f: Form) -> Form {
    f
}

impl Spec {
    pub const fn new(id: &'static str, name: &'static str, env: &'static str, base: &'static str) -> Self {
        Self {
            id,
            name,
            env,
            base,
            models: &[],
            model_help: "Transcription model. Open the list to fetch the current ones.",
            model_filter: None,
            prompt: true,
            key_check: None,
            extra_fields: no_fields,
            extra_form: no_form,
        }
    }

    fn self_hosted(&self) -> bool {
        self.base.is_empty()
    }
}

pub struct Compat(pub Spec);

const MODELS: &str = "models";

impl Compat {
    fn base(&self, s: &Settings) -> String {
        let b = if self.0.self_hosted() { get_str(s, "base_url") } else { self.0.base.to_string() };
        b.trim().trim_end_matches('/').to_string()
    }

    fn key(&self, s: &Settings) -> Result<Option<String>> {
        match key_from(s, self.0.env) {
            Some(k) => Ok(Some(k)),
            None if self.0.self_hosted() => Ok(None),
            None => bail!("No {} API key. Open Settings (,) to add one, or set {}.", self.0.name, self.0.env),
        }
    }

    fn get(&self, s: &Settings, path: &str) -> Result<reqwest::RequestBuilder> {
        let base = self.base(s);
        if base.is_empty() {
            bail!("Set the server URL in Settings (,) first.");
        }
        let mut req = http().get(format!("{base}{path}"));
        if let Some(k) = self.key(s)? {
            req = req.bearer_auth(k);
        }
        Ok(req)
    }
}

#[async_trait]
impl Provider for Compat {
    fn id(&self) -> &'static str {
        self.0.id
    }

    fn name(&self) -> &'static str {
        self.0.name
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(self.0.env)
    }

    fn key_required(&self) -> bool {
        !self.0.self_hosted()
    }

    fn mode(&self) -> Mode {
        Mode::Chunked
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let spec = &self.0;
        let mut f = vec![];
        if spec.self_hosted() {
            f.push(Field::text(
                "base_url",
                "Server URL",
                "Any OpenAI-compatible server: speaches, LocalAI, vLLM, or whisper.cpp run with --request-path /v1/audio --inference-path /transcriptions.",
                "http://localhost:8000/v1",
                "http://localhost:8000/v1",
            ));
        }
        let mut key = Field::secret(spec.env);
        if spec.self_hosted() {
            key.help = "Only if the server asks for one. Leave empty to use the environment variable, or none.";
        }
        f.push(key);
        let default = spec.models.first().map(|m| m.0).unwrap_or("");
        let mut model = Field::select("model", "Model", spec.model_help, default, spec.models).custom();
        if spec.model_filter.is_some() {
            model = model.dynamic(MODELS);
        }
        f.push(model);
        f.push(Field::select_from("language", "Language", "Setting the spoken language improves accuracy.", "", Choice::list(ISO)).custom());
        if spec.prompt {
            f.push(Field::text("prompt", "Prompt", "Optional context or vocabulary for the model.", "", "e.g. Names: Nathan, Kubernetes"));
        }
        f.extend((spec.extra_fields)(s));
        f.extend(chunked::fields());
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        let model = get_str(s, "model");
        let model = if model.is_empty() { "default model".to_string() } else { model };
        format!("{model} · {}", if lang.is_empty() { "auto" } else { &lang })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let resp = match self.0.key_check {
            Some(url) => http().get(url).bearer_auth(self.key(s)?.unwrap_or_default()),
            None => self.get(s, "/models")?,
        };
        let resp = resp.send().await?;
        check(resp).await?;
        Ok(if self.0.self_hosted() { "Server responds".into() } else { "Key works".into() })
    }

    async fn fetch_options(&self, source: &str, s: &Settings) -> Result<Vec<Choice>> {
        let Some(filter) = self.0.model_filter.filter(|_| source == MODELS) else { bail!("This list can't be refreshed") };
        let v: Value = check(self.get(s, "/models")?.send().await?).await?.json().await?;
        let list = v["data"].as_array().or(v.as_array()).ok_or_else(|| anyhow!("unexpected response"))?;
        let mut out: Vec<Choice> = list
            .iter()
            .filter(|m| filter(m))
            .filter_map(|m| {
                let id = m["id"].as_str()?;
                Some(Choice::new(id, m["name"].as_str().or(m["display_name"].as_str()).unwrap_or(id)))
            })
            .collect();
        out.sort_by(|a, b| a.label.cmp(&b.label));
        Ok(out)
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let base = self.base(s);
        if base.is_empty() {
            bail!("Set the server URL in Settings (,) first.");
        }
        let t = Request {
            client: http(),
            url: format!("{base}/audio/transcriptions"),
            key: self.key(s)?,
            settings: s.clone(),
            prompt: self.0.prompt,
            extra_form: self.0.extra_form,
        };
        chunked::run(self.0.name, s, audio, sink, Arc::new(t)).await
    }
}

struct Request {
    client: reqwest::Client,
    url: String,
    key: Option<String>,
    settings: Settings,
    prompt: bool,
    extra_form: fn(&Settings, Form) -> Form,
}

impl Request {
    fn form(&self, clip: &Clip) -> Form {
        let s = &self.settings;
        let file = Part::bytes(clip.wav()).file_name("audio.wav").mime_str("audio/wav").expect("valid mime");
        let mut form = Form::new().part("file", file).text("response_format", "json");
        for key in ["model", "language"] {
            let v = get_str(s, key);
            if !v.trim().is_empty() {
                form = form.text(key, v.trim().to_string());
            }
        }
        let prompt = get_str(s, "prompt");
        if self.prompt && !prompt.trim().is_empty() {
            form = form.text("prompt", prompt.trim().to_string());
        }
        (self.extra_form)(s, form)
    }
}

#[async_trait]
impl Transcribe for Request {
    async fn transcribe(&self, clip: Clip) -> Result<String, ReqError> {
        let mut req = self.client.post(&self.url).multipart(self.form(&clip));
        if let Some(k) = &self.key {
            req = req.bearer_auth(k);
        }
        let v = send_json(req).await?;
        Ok(v["text"].as_str().unwrap_or_default().to_string())
    }
}

fn id_has(m: &Value, words: &[&str]) -> bool {
    let id = m["id"].as_str().unwrap_or_default().to_lowercase();
    words.iter().any(|w| id.contains(w))
}

/// Together defaults `language` to English, so ask it to detect instead.
fn auto_language(s: &Settings, f: Form) -> Form {
    if get_str(s, "language").trim().is_empty() { f.text("language", "auto") } else { f }
}

/// The services this module covers.
pub fn specs() -> Vec<Spec> {
    vec![
        Spec {
            models: &[("whisper-large-v3-turbo", "Whisper Large v3 Turbo"), ("whisper-large-v3", "Whisper Large v3")],
            model_help: "Turbo is faster and cheaper; Large v3 is more accurate. Groq bills each request as at least 10 seconds.",
            model_filter: Some(|m| id_has(m, &["whisper"])),
            ..Spec::new("groq", "Groq", "GROQ_API_KEY", "https://api.groq.com/openai/v1")
        },
        Spec {
            models: &[("openai/whisper-large-v3", "Whisper Large v3"), ("nvidia/parakeet-tdt-0.6b-v3", "Parakeet TDT 0.6B v3")],
            model_help: "Serverless transcription models. Parakeet ignores the prompt.",
            extra_form: auto_language,
            ..Spec::new("together", "Together AI", "TOGETHER_API_KEY", "https://api.together.ai/v1")
        },
        Spec {
            models: &[
                ("openai/whisper-large-v3-turbo", "Whisper Large v3 Turbo"),
                ("openai/whisper-large-v3", "Whisper Large v3"),
                ("Qwen/Qwen3-ASR-1.7B", "Qwen3 ASR 1.7B"),
                ("mistralai/Voxtral-Small-24B-2507", "Voxtral Small 24B"),
            ],
            model_filter: Some(|m| m["metadata"]["tags"].as_array().is_some_and(|t| t.iter().any(|x| x == "stt"))),
            key_check: Some("https://api.deepinfra.com/v1/me"),
            ..Spec::new("deepinfra", "DeepInfra", "DEEPINFRA_API_KEY", "https://api.deepinfra.com/v1/openai")
        },
        Spec {
            model_help: "Model name the server knows. Open the list to ask the server. whisper.cpp ignores it.",
            model_filter: Some(|_| true),
            ..Spec::new("selfhosted", "Self-hosted", "STT_SERVER_API_KEY", "")
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str) -> Compat {
        Compat(specs().into_iter().find(|s| s.id == id).unwrap())
    }

    #[test]
    fn self_hosted_needs_no_key() {
        let p = provider("selfhosted");
        assert!(!p.key_required());
        let mut s = Settings::new();
        crate::providers::fill(&p, &mut s);
        assert_eq!(get_str(&s, "base_url"), "http://localhost:8000/v1");
        assert_eq!(p.key(&s).unwrap(), None);
        s.insert("base_url".into(), "http://box:9000/v1/".into());
        assert_eq!(p.base(&s), "http://box:9000/v1");
        assert_eq!(p.summary(&s), "default model · auto");
    }

    #[test]
    fn hosted_needs_a_key() {
        let p = provider("groq");
        let mut s = Settings::new();
        crate::providers::fill(&p, &mut s);
        if std::env::var_os("GROQ_API_KEY").is_none() {
            assert!(p.key(&s).is_err());
        }
        assert!(p.schema(&s).iter().all(|f| f.key != "base_url"));
        assert_eq!(get_str(&s, "model"), "whisper-large-v3-turbo");
    }

    #[test]
    fn filters_models() {
        let groq = provider("groq").0.model_filter.unwrap();
        assert!(groq(&serde_json::json!({"id": "whisper-large-v3"})));
        assert!(!groq(&serde_json::json!({"id": "llama-3.3-70b"})));
        let di = provider("deepinfra").0.model_filter.unwrap();
        assert!(di(&serde_json::json!({"id": "x", "metadata": {"tags": ["stt"]}})));
        assert!(!di(&serde_json::json!({"id": "x", "metadata": {"tags": ["llm"]}})));
    }
}
