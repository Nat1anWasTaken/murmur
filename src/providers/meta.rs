//! Meta Muse Voice Transcribe. The key goes in the first JSON frame (the
//! HTTP header is ignored), then binary PCM at real-time pace. In speaker
//! mode, `speaker` events label the current turn and final transcripts end
//! it; otherwise the model ends turns and sends `speechComplete`.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::schema::{Field, get_bool, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, pcm_bytes};

pub struct Meta;

const ENV: &str = "META_API_KEY";
const URL: &str = "wss://api.meta.ai/v1/asr/realtime";

#[async_trait]
impl Provider for Meta {
    fn id(&self) -> &'static str {
        "meta"
    }

    fn name(&self) -> &'static str {
        "Meta"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn speaker_labels_key(&self) -> Option<&'static str> {
        Some("diarization")
    }

    fn schema(&self, _s: &Settings) -> Vec<Field> {
        vec![
            Field::secret(ENV),
            Field::select(
                "model",
                "Model",
                "Muse Voice Transcribe. Sessions last up to an hour; murmur reconnects after that.",
                "muse-voice-transcribe-1.0",
                &[("muse-voice-transcribe-1.0", "Muse Voice Transcribe 1.0")],
            )
            .custom(),
            Field::toggle("diarization", "Speaker labels", "Label each turn with its speaker.", true),
            Field::tags(
                "language_bias",
                "Languages",
                "Optional languages to expect, by English name, e.g. English, Mandarin Chinese. Empty detects them.",
                "e.g. English, Mandarin Chinese",
            ),
            Field::tags("keywords", "Key terms", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
        ]
    }

    fn summary(&self, s: &Settings) -> String {
        let langs = get_list(s, "language_bias");
        format!("muse-1.0 · {}", if langs.is_empty() { "auto".into() } else { langs.join(",") })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let mut ws = connect(s).await?;
        use futures::SinkExt;
        let _ = ws.send(json_msg(json!({"type": "endStream"}))).await;
        let _ = ws.close(None).await;
        Ok("Key works".into())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let ws = connect(s).await?;
        sink.connected();
        let mut h = Handler { diarize: get_bool(s, "diarization"), ..Default::default() };
        ws::run(ws, audio, &mut h, sink).await
    }
}

/// Open a session: the handshake frame carries the key and settings, and
/// the reply has a `sessionId` when they were accepted.
async fn connect(s: &Settings) -> Result<ws::Ws> {
    let key = api_key(s, ENV, "Meta")?;
    let mut ws = ws::connect(URL, &[]).await?;
    use futures::SinkExt;
    ws.send(json_msg(handshake(s, &key))).await?;
    ws::wait_for(&mut ws, accepted).await?;
    Ok(ws)
}

/// The handshake reply. A rejection carries a `sessionId` too, so check
/// for an error first.
fn accepted(v: &Value) -> Result<bool> {
    if v["type"] == "error" || v.get("sessionId").is_none() {
        bail!("Meta rejected the session: {}", v["message"].as_str().map(String::from).unwrap_or_else(|| v.to_string()));
    }
    Ok(true)
}

fn handshake(s: &Settings, key: &str) -> Value {
    let mut h = json!({
        "authorization": {"accessToken": format!("Bearer {key}")},
        "audioEncoding": "PCM_16KHZ",
        "model": get_str(s, "model"),
        "mode": if get_bool(s, "diarization") { "DIARIZATION" } else { "ENDPOINTING" },
        "partialMode": "CUMULATIVE",
    });
    let langs = get_list(s, "language_bias");
    if !langs.is_empty() {
        h["languageBias"] = json!(langs);
    }
    let kw = get_list(s, "keywords");
    if !kw.is_empty() {
        h["keywords"] = json!(kw);
    }
    h
}

#[derive(Default)]
struct Handler {
    diarize: bool,
    /// Speaker labels reported for the current turn.
    speakers: BTreeSet<String>,
    /// When the current turn began.
    turn_start: Option<f64>,
}

impl Handler {
    fn final_(&mut self, text: &str, sink: &EventSink) {
        let now = sink.stream_secs();
        // A turn with several labels can't be split, so leave it unlabelled.
        let spk = if self.speakers.len() == 1 { self.speakers.first().cloned() } else { None };
        sink.final_(vec![Utt::new(spk, text.trim(), self.turn_start.unwrap_or(now), now)]);
        sink.interim(vec![]);
        self.speakers.clear();
        self.turn_start = None;
    }
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        // The server finishes the last turn and closes the connection.
        vec![json_msg(json!({"type": "endStream"}))]
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        let transcript = v["transcript"].as_str().unwrap_or_default();
        match v["type"].as_str().unwrap_or_default() {
            "speechStart" => {
                self.turn_start.get_or_insert(sink.stream_secs());
            }
            "speaker" => {
                if let Some(l) = v["label"].as_str() {
                    self.speakers.insert(l.to_string());
                }
            }
            "transcript" if !transcript.trim().is_empty() => {
                let start = *self.turn_start.get_or_insert(sink.stream_secs());
                if self.diarize && v["final"].as_bool().unwrap_or(false) {
                    self.final_(transcript, sink);
                } else {
                    sink.interim(vec![Utt::new(None, transcript.trim(), start, sink.stream_secs())]);
                }
            }
            "speechComplete" if !self.diarize => self.final_(transcript, sink),
            "error" => sink.error(format!("Meta: {}", v["message"].as_str().unwrap_or("error"))),
            _ => {}
        }
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderEvent;

    fn finals(rx: &mut tokio::sync::mpsc::UnboundedReceiver<(u64, ProviderEvent)>) -> Vec<Utt> {
        let mut out = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let ProviderEvent::Final(u) = e {
                out.extend(u);
            }
        }
        out
    }

    #[test]
    fn speaker_turns() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler { diarize: true, ..Default::default() };
        for m in [
            r#"{"type":"speechStart","turnId":1}"#,
            r#"{"type":"transcript","transcript":" Hello ","final":false,"turnId":1}"#,
            r#"{"type":"speaker","label":"A"}"#,
            r#"{"type":"transcript","transcript":" Hello there. ","final":true,"turnId":1}"#,
        ] {
            h.on_text(m, &sink).unwrap();
        }
        let f = finals(&mut rx);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].text, "Hello there.");
        assert_eq!(f[0].speaker.as_deref(), Some("A"));
    }

    #[test]
    fn endpointing_uses_speech_complete() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler::default();
        h.on_text(r#"{"type":"transcript","transcript":"hello there","final":true}"#, &sink).unwrap();
        assert!(finals(&mut rx).is_empty());
        h.on_text(r#"{"type":"speechComplete","turnId":1,"transcript":"Hello there."}"#, &sink).unwrap();
        assert_eq!(finals(&mut rx)[0].text, "Hello there.");
    }

    #[test]
    fn rejected_handshake_is_an_error() {
        // As the server answers a bad key.
        let v = json!({"type": "error", "message": "Unauthorized: the credential presented in the handshake was not accepted", "sessionId": "voyager/duplex/1"});
        assert!(accepted(&v).unwrap_err().to_string().contains("Unauthorized"));
        assert!(accepted(&json!({"sessionId": "voyager/duplex/2"})).unwrap());
    }

    #[test]
    fn handshake_shape() {
        let mut s = Settings::new();
        crate::providers::fill(&Meta, &mut s);
        let h = handshake(&s, "k");
        assert_eq!(h["authorization"]["accessToken"], "Bearer k");
        assert_eq!(h["mode"], "DIARIZATION");
        assert_eq!(h["audioEncoding"], "PCM_16KHZ");
    }
}
