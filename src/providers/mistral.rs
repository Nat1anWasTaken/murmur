//! Mistral Voxtral realtime. Text arrives as append-only deltas that are
//! final at once (or as speaker segments with speaker labels on), so they're
//! held in [`Phrases`] until a sentence ends.

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::languages::ISO;
use super::phrases::Phrases;
use super::schema::{Choice, Field, get_bool, get_int, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, api_key, check, http, pcm_bytes};

pub struct Mistral;

const ENV: &str = "MISTRAL_API_KEY";
const BASE: &str = "https://api.mistral.ai/v1";

#[async_trait]
impl Provider for Mistral {
    fn id(&self) -> &'static str {
        "mistral"
    }

    fn name(&self) -> &'static str {
        "Mistral"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn speaker_labels_key(&self) -> Option<&'static str> {
        Some("diarize")
    }

    fn schema(&self, _s: &Settings) -> Vec<Field> {
        vec![
            Field::secret(ENV),
            Field::select(
                "model",
                "Model",
                "Voxtral realtime model. Open the list to fetch the current ones.",
                "voxtral-mini-transcribe-realtime-3",
                &[("voxtral-mini-transcribe-realtime-3", "Voxtral Mini Transcribe Realtime 3")],
            )
            .custom()
            .dynamic("models"),
            Field::select_from("language", "Language", "Leave on auto-detect unless the model guesses wrong.", "", Choice::list(ISO)).custom(),
            Field::toggle("diarize", "Speaker labels", "Detect who is speaking (diarization).", true),
            Field::tags("context_bias", "Key terms", "Words and phrases to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
            Field::int(
                "delay_ms",
                "Delay (ms)",
                "How far behind the audio the text runs. Longer is more accurate. Multiples of 80, up to 1200.",
                480,
                (80, 1200, 80),
            ),
        ]
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        let model = get_str(s, "model");
        format!("{} · {}", model.strip_prefix("voxtral-").unwrap_or(&model), if lang.is_empty() { "auto" } else { &lang })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "Mistral")?;
        check(http().get(format!("{BASE}/models")).bearer_auth(&key).send().await?).await?;
        Ok("Key works".into())
    }

    async fn fetch_options(&self, source: &str, s: &Settings) -> Result<Vec<Choice>> {
        if source != "models" {
            bail!("unknown list");
        }
        let key = api_key(s, ENV, "Mistral")?;
        let v: Value = check(http().get(format!("{BASE}/models")).bearer_auth(&key).send().await?).await?.json().await?;
        let list = v["data"].as_array().ok_or_else(|| anyhow!("unexpected response"))?;
        let mut out: Vec<Choice> = list
            .iter()
            .filter(|m| m["capabilities"]["audio_transcription_realtime"].as_bool() == Some(true) && m["deprecation"].is_null())
            .filter_map(|m| m["id"].as_str().map(Choice::same))
            .collect();
        out.sort_by(|a, b| a.value.cmp(&b.value));
        out.dedup_by(|a, b| a.value == b.value);
        Ok(out)
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Mistral")?;
        let mut u = url::Url::parse("wss://api.mistral.ai/v1/audio/transcriptions/realtime").unwrap();
        u.query_pairs_mut().append_pair("model", &get_str(s, "model"));
        let mut ws = ws::connect(u.as_str(), &[("Authorization", format!("Bearer {key}"))]).await?;
        ws::wait_for(&mut ws, ready).await?;
        use futures::SinkExt;
        ws.send(json_msg(session_update(s))).await?;
        // Settings lock with the first audio, so make sure they took.
        ws::wait_for(&mut ws, |v| Ok(v["type"] == "session.updated" || ready(v)?)).await?;
        sink.connected();
        let mut h = Handler { diarize: get_bool(s, "diarize"), phrases: Phrases::default(), done: false };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn ready(v: &Value) -> Result<bool> {
    match v["type"].as_str() {
        Some("session.created") => Ok(true),
        Some("error") => bail!("{}", error_message(v)),
        _ => Ok(false),
    }
}

fn error_message(v: &Value) -> String {
    v["error"]["message"].as_str().or(v["error"].as_str()).or(v["message"].as_str()).unwrap_or("error").to_string()
}

fn session_update(s: &Settings) -> Value {
    // A multiple of 80 between 80 and 1200.
    let delay = (get_int(s, "delay_ms").clamp(80, 1200) / 80) * 80;
    let mut session = json!({
        "audio_format": {"encoding": "pcm_s16le", "sample_rate": 16000},
        "target_streaming_delay_ms": delay,
    });
    let lang = get_str(s, "language");
    if !lang.is_empty() {
        session["language"] = lang.into();
    }
    let bias = get_list(s, "context_bias");
    if !bias.is_empty() {
        session["context_bias"] = json!(bias);
    }
    if get_bool(s, "diarize") {
        session["diarize"] = true.into();
    }
    json!({"type": "session.update", "session": session})
}

struct Handler {
    diarize: bool,
    phrases: Phrases,
    done: bool,
}

impl Handler {
    fn piece(&mut self, sink: &EventSink, speaker: Option<String>, text: &str) {
        let now = sink.stream_secs();
        self.phrases.push(sink, speaker, text, now, now);
        sink.interim(self.phrases.with(vec![]));
    }
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(pcm_bytes(pcm));
        vec![json_msg(json!({"type": "input_audio.append", "audio": b64}))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        vec![json_msg(json!({"type": "input_audio.end"}))]
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        match v["type"].as_str().unwrap_or_default() {
            "transcription.text.delta" => self.piece(sink, None, v["text"].as_str().unwrap_or_default()),
            "transcription.segment" => {
                let spk = if self.diarize { v["speaker_id"].as_str().map(|s| s.strip_prefix("speaker_").unwrap_or(s).to_string()) } else { None };
                self.piece(sink, spk, v["text"].as_str().unwrap_or_default());
            }
            "transcription.done" => {
                self.phrases.flush(sink);
                sink.interim(vec![]);
                self.done = true;
                return Ok(Flow::Done);
            }
            "error" => bail!("{}", error_message(&v)),
            _ => {}
        }
        Ok(Flow::Continue)
    }

    fn on_finish(&mut self, sink: &EventSink) {
        self.phrases.flush(sink);
        sink.interim(vec![]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderEvent;

    #[test]
    fn deltas_become_sentences() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler { diarize: true, phrases: Phrases::default(), done: false };
        for t in [" Hi", ",", " there."] {
            h.on_text(&json!({"type": "transcription.segment", "text": t, "speaker_id": "speaker_1"}).to_string(), &sink).unwrap();
        }
        h.on_text(&json!({"type": "transcription.segment", "text": " Hello", "speaker_id": "speaker_2"}).to_string(), &sink).unwrap();
        assert!(matches!(h.on_text(r#"{"type":"transcription.done","text":""}"#, &sink).unwrap(), Flow::Done));
        let mut finals = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let ProviderEvent::Final(u) = e {
                finals.extend(u);
            }
        }
        assert_eq!(finals.len(), 2);
        assert_eq!(finals[0].text, " Hi, there.");
        assert_eq!(finals[0].speaker.as_deref(), Some("1"));
        assert_eq!(finals[1].speaker.as_deref(), Some("2"));
        let e = h.on_text(r#"{"type":"error","error":{"message":"Session fields cannot be changed","code":3051}}"#, &sink);
        assert!(e.unwrap_err().to_string().contains("cannot be changed"));
    }

    #[test]
    fn session_shape() {
        let mut s = Settings::new();
        crate::providers::fill(&Mistral, &mut s);
        s.insert("delay_ms".into(), 500.into());
        let m = session_update(&s);
        assert_eq!(m["session"]["target_streaming_delay_ms"], 480);
        assert_eq!(m["session"]["diarize"], true);
        assert!(m["session"].get("language").is_none());
    }
}
