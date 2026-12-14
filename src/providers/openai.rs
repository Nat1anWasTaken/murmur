use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::languages::ISO;
use super::schema::{Choice, Field, Kind, get_int, get_list, get_str};
use super::vad::Chunker;
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct OpenAi;

const ENV: &str = "OPENAI_API_KEY";
const RATE: u32 = 24_000;

/// Models that reject server VAD in transcription sessions.
fn needs_client_commit(model: &str) -> bool {
    matches!(model, "gpt-live-transcribe" | "gpt-realtime-whisper" | "gpt-transcribe")
}

fn uses_languages_array(model: &str) -> bool {
    model == "gpt-live-transcribe"
}

fn takes_keywords(model: &str) -> bool {
    matches!(model, "gpt-live-transcribe" | "gpt-transcribe")
}

fn supports_prompt(model: &str) -> bool {
    model != "gpt-realtime-whisper"
}

fn resolved_turn_detection(s: &Settings) -> String {
    let td = get_str(s, "turn_detection");
    let model = get_str(s, "model");
    match td.as_str() {
        "" | "auto" => if needs_client_commit(&model) { "client" } else { "server_vad" }.into(),
        _ if needs_client_commit(&model) => "client".into(),
        other => other.into(),
    }
}

#[async_trait]
impl Provider for OpenAi {
    fn id(&self) -> &'static str {
        "openai"
    }

    fn name(&self) -> &'static str {
        "OpenAI"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn sample_rate(&self) -> u32 {
        RATE
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let model = get_str(s, "model");
        let mut f = vec![
            Field::secret(ENV),
            Field::new(
                "model",
                "Model",
                "Realtime transcription model. GPT Live Transcribe is recommended; the GPT-4o models and Whisper shut down in February 2027. OpenAI doesn't label speakers.",
                Kind::Select {
                    default: "gpt-live-transcribe",
                    options: Choice::list(&[
                        ("gpt-live-transcribe", "GPT Live Transcribe"),
                        ("gpt-transcribe", "GPT Transcribe"),
                        ("gpt-realtime-whisper", "GPT Realtime Whisper"),
                        ("gpt-4o-transcribe", "GPT-4o Transcribe (deprecated)"),
                        ("gpt-4o-mini-transcribe", "GPT-4o mini Transcribe (deprecated)"),
                        ("whisper-1", "Whisper (deprecated)"),
                    ]),
                    custom: true,
                    dynamic: None,
                },
            ),
            Field::new(
                "language",
                "Language",
                "Setting the spoken language improves accuracy and latency.",
                Kind::Select { default: "", options: Choice::list(ISO), custom: true, dynamic: None },
            ),
        ];
        if supports_prompt(&model) {
            f.push(Field::new(
                "prompt",
                "Prompt",
                "Optional context or vocabulary to guide the transcription.",
                Kind::Text { default: "", placeholder: "e.g. Names: Nathan, Kubernetes" },
            ));
        }
        if takes_keywords(&model) {
            f.push(Field::tags("keywords", "Key terms", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"));
        }
        if model == "gpt-live-transcribe" {
            f.push(Field::select(
                "delay",
                "Delay",
                "How far behind the audio the text runs. Longer gives the model more context and better accuracy.",
                "medium",
                &[("minimal", "Minimal"), ("low", "Low"), ("medium", "Medium"), ("high", "High"), ("xhigh", "Extra high")],
            ));
        }
        f.extend([
            Field::new(
                "turn_detection",
                "Turn detection",
                "How speech is split into segments. Some models only support local detection.",
                Kind::Select {
                    default: "auto",
                    options: Choice::list(&[
                        ("auto", "Automatic"),
                        ("server_vad", "Server VAD (silence)"),
                        ("semantic_vad", "Semantic VAD"),
                        ("client", "Local (silence on this device)"),
                    ]),
                    custom: false,
                    dynamic: None,
                },
            ),
            Field::new(
                "silence_ms",
                "Silence to split (ms)",
                "Pause length that ends a segment (server or local VAD).",
                Kind::Int { default: 500, min: 200, max: 3000, step: 100 },
            ),
            Field::new(
                "noise_reduction",
                "Noise reduction",
                "Near field suits headsets; far field suits laptop or room mics.",
                Kind::Select {
                    default: "off",
                    options: Choice::list(&[("off", "Off"), ("near_field", "Near field"), ("far_field", "Far field")]),
                    custom: false,
                    dynamic: None,
                },
            ),
        ]);
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        format!("{} · {}", get_str(s, "model"), if lang.is_empty() { "auto" } else { &lang })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "OpenAI")?;
        let resp = http().get("https://api.openai.com/v1/models").bearer_auth(&key).send().await?;
        check(resp).await?;
        Ok("Key works".into())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "OpenAI")?;
        let mut ws = ws::connect("wss://api.openai.com/v1/realtime?intent=transcription", &[("Authorization", format!("Bearer {key}"))]).await?;
        use futures::SinkExt;
        ws.send(json_msg(session_update(s))).await?;
        sink.connected();
        let client = resolved_turn_detection(s) == "client";
        let mut h = Handler {
            chunker: client.then(|| Chunker::new(RATE, -45.0, get_int(s, "silence_ms").max(200) as u64, 15.0)),
            pending_times: VecDeque::new(),
            items: vec![],
            texts: HashMap::new(),
            times: HashMap::new(),
            awaiting_commit: 0,
            closing: false,
            samples: 0,
        };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn session_update(s: &Settings) -> Value {
    let model = get_str(s, "model");
    let lang = get_str(s, "language");
    let mut tr = json!({"model": model});
    if !lang.is_empty() {
        if uses_languages_array(&model) {
            tr["languages"] = json!([lang]);
        } else {
            tr["language"] = lang.into();
        }
    }
    let prompt = get_str(s, "prompt");
    if supports_prompt(&model) && !prompt.trim().is_empty() {
        tr["prompt"] = prompt.trim().into();
    }
    let keywords = get_list(s, "keywords");
    if takes_keywords(&model) && !keywords.is_empty() {
        tr["keywords"] = json!(keywords);
    }
    if model == "gpt-live-transcribe" {
        let delay = get_str(s, "delay");
        if !delay.is_empty() {
            tr["delay"] = delay.into();
        }
    }
    let silence = get_int(s, "silence_ms").clamp(200, 3000);
    let td = match resolved_turn_detection(s).as_str() {
        "server_vad" => json!({"type": "server_vad", "threshold": 0.5, "prefix_padding_ms": 300, "silence_duration_ms": silence}),
        "semantic_vad" => json!({"type": "semantic_vad", "eagerness": "auto"}),
        _ => Value::Null,
    };
    let nr = match get_str(s, "noise_reduction").as_str() {
        n @ ("near_field" | "far_field") => json!({"type": n}),
        _ => Value::Null,
    };
    json!({
        "type": "session.update",
        "session": {
            "type": "transcription",
            "audio": {"input": {
                "format": {"type": "audio/pcm", "rate": RATE},
                "transcription": tr,
                "turn_detection": td,
                "noise_reduction": nr,
            }}
        }
    })
}

struct Handler {
    /// Local VAD when the server doesn't segment speech.
    chunker: Option<Chunker>,
    /// Segment times from the local VAD, waiting for their item ids.
    pending_times: VecDeque<(f64, f64)>,
    /// Items in order of appearance that haven't completed.
    items: Vec<String>,
    texts: HashMap<String, String>,
    times: HashMap<String, (f64, f64)>,
    awaiting_commit: usize,
    closing: bool,
    samples: u64,
}

impl Handler {
    fn commit(&mut self, start: f64, end: f64) -> Message {
        self.pending_times.push_back((start, end));
        self.awaiting_commit += 1;
        json_msg(json!({"type": "input_audio_buffer.commit"}))
    }

    fn now(&self) -> f64 {
        self.samples as f64 / RATE as f64
    }

    fn touch(&mut self, id: &str) {
        if !self.items.iter().any(|i| i == id) {
            self.items.push(id.to_string());
        }
    }

    fn interim(&self) -> Vec<Utt> {
        self.items
            .iter()
            .filter_map(|id| {
                let t = self.texts.get(id)?;
                if t.trim().is_empty() {
                    return None;
                }
                let (start, end) = self.times.get(id).copied().unwrap_or((self.now(), self.now()));
                Some(Utt::new(None, t.trim(), start, end))
            })
            .collect()
    }
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        self.samples += pcm.len() as u64;
        let b64 = base64::engine::general_purpose::STANDARD.encode(pcm_bytes(pcm));
        let mut v = vec![json_msg(json!({"type": "input_audio_buffer.append", "audio": b64}))];
        let seg = self.chunker.as_mut().and_then(|c| c.push(pcm));
        if let Some(seg) = seg {
            v.push(self.commit(seg.start, seg.end));
        }
        v
    }

    fn on_end(&mut self) -> Vec<Message> {
        self.closing = true;
        let mut v = vec![];
        match self.chunker.as_mut().map(|c| c.flush()) {
            Some(Some(seg)) => v.push(self.commit(seg.start, seg.end)),
            Some(None) => {}
            None => {
                // Server VAD: commit whatever is left so the last words come back.
                let now = self.now();
                v.push(self.commit(now, now));
            }
        }
        v
    }

    fn finished(&self) -> bool {
        self.closing && self.awaiting_commit == 0 && self.items.is_empty()
    }

    fn drain_timeout(&self) -> Duration {
        Duration::from_secs(10)
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        let id = v["item_id"].as_str().unwrap_or_default().to_string();
        match v["type"].as_str().unwrap_or_default() {
            "input_audio_buffer.speech_started" => {
                self.touch(&id);
                let t = v["audio_start_ms"].as_f64().unwrap_or(0.0) / 1000.0;
                self.times.insert(id, (t, t));
            }
            "input_audio_buffer.speech_stopped" => {
                let t = v["audio_end_ms"].as_f64().unwrap_or(0.0) / 1000.0;
                self.times.entry(id).and_modify(|x| x.1 = t).or_insert((t, t));
            }
            "input_audio_buffer.committed" => {
                self.touch(&id);
                if let Some(t) = self.pending_times.pop_front() {
                    self.awaiting_commit = self.awaiting_commit.saturating_sub(1);
                    if t.1 > t.0 || !self.times.contains_key(&id) {
                        self.times.insert(id.clone(), t);
                    }
                }
                self.texts.entry(id).or_default();
            }
            "conversation.item.input_audio_transcription.delta" => {
                self.touch(&id);
                self.texts.entry(id).or_default().push_str(v["delta"].as_str().unwrap_or_default());
                sink.interim(self.interim());
            }
            "conversation.item.input_audio_transcription.completed" => {
                let text = v["transcript"].as_str().unwrap_or_default().trim().to_string();
                let (start, end) = self.times.remove(&id).unwrap_or((self.now(), self.now()));
                self.texts.remove(&id);
                self.items.retain(|i| *i != id);
                sink.final_(vec![Utt::new(None, text, start, end)]);
                sink.interim(self.interim());
            }
            "conversation.item.input_audio_transcription.failed" => {
                self.texts.remove(&id);
                self.times.remove(&id);
                self.items.retain(|i| *i != id);
                sink.error(format!("OpenAI: {}", v["error"]["message"].as_str().unwrap_or("transcription failed")));
            }
            "error" => {
                let code = v["error"]["code"].as_str().unwrap_or_default();
                if code == "input_audio_buffer_commit_empty" {
                    self.pending_times.pop_front();
                    self.awaiting_commit = self.awaiting_commit.saturating_sub(1);
                } else {
                    let msg = v["error"]["message"].as_str().unwrap_or("unknown error").to_string();
                    // Errors about the session config can't be recovered from.
                    let fatal = matches!(code, "invalid_api_key" | "model_not_found" | "unsupported_model")
                        || v["error"]["param"].as_str().is_some_and(|p| p.starts_with("session"));
                    if fatal {
                        bail!("{msg}");
                    }
                    sink.error(format!("OpenAI: {msg}"));
                }
            }
            _ => {}
        }
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(model: &str) -> Settings {
        let mut s = Settings::new();
        s.insert("model".into(), model.into());
        for _ in 0..2 {
            super::super::schema::fill_defaults(&OpenAi.schema(&s), &mut s);
        }
        s
    }

    #[test]
    fn session_update_server_vad() {
        let mut s = settings("gpt-4o-transcribe");
        s.insert("language".into(), "zh".into());
        let v = session_update(&s);
        let input = &v["session"]["audio"]["input"];
        assert_eq!(v["session"]["type"], "transcription");
        assert_eq!(input["format"]["rate"], 24000);
        assert_eq!(input["transcription"]["language"], "zh");
        assert_eq!(input["turn_detection"]["type"], "server_vad");
        assert!(input["noise_reduction"].is_null());
    }

    #[test]
    fn live_model_uses_client_commits() {
        let mut s = settings("gpt-live-transcribe");
        s.insert("language".into(), "en".into());
        let v = session_update(&s);
        let input = &v["session"]["audio"]["input"];
        assert!(input["turn_detection"].is_null());
        assert_eq!(input["transcription"]["languages"][0], "en");
        assert_eq!(input["transcription"]["delay"], "medium");
        assert_eq!(resolved_turn_detection(&s), "client");
    }

    #[test]
    fn delta_then_completed() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 10.0, RATE);
        let mut h = Handler {
            chunker: None,
            pending_times: VecDeque::new(),
            items: vec![],
            texts: HashMap::new(),
            times: HashMap::new(),
            awaiting_commit: 0,
            closing: false,
            samples: 0,
        };
        h.on_text(r#"{"type":"input_audio_buffer.speech_started","item_id":"a","audio_start_ms":1000}"#, &sink).unwrap();
        h.on_text(r#"{"type":"conversation.item.input_audio_transcription.delta","item_id":"a","delta":"Hel"}"#, &sink).unwrap();
        h.on_text(r#"{"type":"input_audio_buffer.speech_stopped","item_id":"a","audio_end_ms":2500}"#, &sink).unwrap();
        h.on_text(r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"a","transcript":"Hello."}"#, &sink).unwrap();
        let mut finals = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let super::super::ProviderEvent::Final(u) = e {
                finals.extend(u);
            }
        }
        assert_eq!(finals.len(), 1);
        assert_eq!(finals[0].text, "Hello.");
        assert_eq!(finals[0].start, 11.0);
        assert_eq!(finals[0].end, 12.5);
        h.closing = true;
        assert!(h.finished());
    }
}
