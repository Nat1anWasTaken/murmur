//! OpenRouter has no streaming recognition, so speech is cut at pauses
//! and each utterance is sent to the transcription endpoint.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::languages::ISO;
use super::schema::{Choice, Field, Kind, get_float, get_int, get_str};
use super::vad::{Chunker, wav};
use super::{AudioRx, Diarization, EventSink, Provider, Settings, Utt, api_key, http, http_error, key_from};

pub struct OpenRouter;

const ENV: &str = "OPENROUTER_API_KEY";
const RATE: u32 = 16_000;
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
        vec![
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
            Field::new("prompt", "Prompt", "Optional context or vocabulary for the model.", Kind::Text {
                default: "",
                placeholder: "e.g. Names: Nathan, Kubernetes",
            }),
            Field::new(
                "threshold_db",
                "Speech threshold (dB)",
                "Audio louder than this counts as speech. Raise it in noisy rooms.",
                Kind::Int { default: -45, min: -70, max: -10, step: 5 },
            ),
            Field::new(
                "silence_ms",
                "Pause to split (ms)",
                "A pause this long ends an utterance and sends it for transcription.",
                Kind::Int { default: 700, min: 200, max: 3000, step: 100 },
            ),
            Field::new(
                "max_secs",
                "Max chunk (s)",
                "Long speech without pauses is sent in pieces of at most this length.",
                Kind::Float { default: 15.0, min: 3.0, max: 60.0, step: 1.0 },
            ),
        ]
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        format!("{} · {}", get_str(s, "model"), if lang.is_empty() { "auto" } else { &lang })
    }

    fn diarization(&self, _s: &Settings) -> Diarization {
        Diarization::Unsupported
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
        let cfg = Request {
            key,
            model: get_str(s, "model"),
            language: get_str(s, "language"),
            prompt: get_str(s, "prompt").trim().to_string(),
        };
        let mut chunker = Chunker::new(RATE, get_int(s, "threshold_db") as f64, get_int(s, "silence_ms").max(200) as u64, get_float(s, "max_secs"));
        let client = http();
        sink.connected();

        let (res_tx, mut res_rx) = mpsc::unbounded_channel::<(u64, f64, f64, Result<String, ReqError>)>();
        let mut next_seq = 0u64;
        let mut next_emit = 0u64;
        let mut done: BTreeMap<u64, (f64, f64, Result<String, ReqError>)> = BTreeMap::new();
        let mut inflight = 0usize;
        let mut audio_done = false;
        let mut listening = false;

        let mut send = |seg: super::vad::Segment, inflight: &mut usize| {
            let seq = next_seq;
            next_seq += 1;
            *inflight += 1;
            let (client, cfg, tx) = (client.clone(), cfg.clone(), res_tx.clone());
            tokio::spawn(async move {
                let r = transcribe(&client, &cfg, &seg.samples).await;
                let _ = tx.send((seq, seg.start, seg.end, r));
            });
        };

        loop {
            tokio::select! {
                chunk = audio.recv(), if !audio_done => match chunk {
                    Some(c) => {
                        sink.count(c.len());
                        if let Some(seg) = chunker.push(&c) {
                            send(seg, &mut inflight);
                        }
                    }
                    None => {
                        audio_done = true;
                        if let Some(seg) = chunker.flush() {
                            send(seg, &mut inflight);
                        }
                    }
                },
                Some((seq, start, end, r)) = res_rx.recv() => {
                    inflight -= 1;
                    done.insert(seq, (start, end, r));
                    while let Some((start, end, r)) = done.remove(&next_emit) {
                        next_emit += 1;
                        match r {
                            Ok(t) => sink.final_(vec![Utt::new(None, t, start, end)]),
                            Err(ReqError::Fatal(e)) => bail!("{e}"),
                            Err(ReqError::Retryable(e)) => sink.error(format!("OpenRouter: {e}")),
                        }
                    }
                },
            }
            let now_listening = chunker.in_speech() || inflight > 0;
            if now_listening != listening || inflight > 0 {
                listening = now_listening;
                let secs = sink.stream_secs();
                let label = if inflight > 0 { "transcribing…" } else { "listening…" };
                sink.interim(if listening { vec![Utt::new(None, label, secs, secs)] } else { vec![] });
            }
            if audio_done && inflight == 0 {
                break;
            }
        }
        sink.interim(vec![]);
        Ok(())
    }
}

#[derive(Clone)]
struct Request {
    key: String,
    model: String,
    language: String,
    prompt: String,
}

enum ReqError {
    Fatal(String),
    Retryable(String),
}

async fn transcribe(client: &reqwest::Client, cfg: &Request, samples: &[i16]) -> Result<String, ReqError> {
    let data = base64::engine::general_purpose::STANDARD.encode(wav(samples, RATE));
    let mut body = json!({"model": cfg.model, "input_audio": {"data": data, "format": "wav"}});
    if !cfg.language.is_empty() {
        body["language"] = cfg.language.clone().into();
    }
    if !cfg.prompt.is_empty() {
        body["prompt"] = cfg.prompt.clone().into();
    }
    let resp = client
        .post(format!("{BASE}/audio/transcriptions"))
        .bearer_auth(&cfg.key)
        .json(&body)
        .send()
        .await
        .map_err(|e| ReqError::Retryable(e.to_string()))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|e| ReqError::Retryable(e.to_string()))?;
    if !(200..300).contains(&status) {
        let msg = http_error(status, &text);
        return Err(if matches!(status, 400..=404) { ReqError::Fatal(msg) } else { ReqError::Retryable(msg) });
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| ReqError::Retryable(e.to_string()))?;
    Ok(v["text"].as_str().unwrap_or_default().trim().to_string())
}
