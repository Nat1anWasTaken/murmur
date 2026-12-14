//! Inworld STT over WebSocket: one JSON config frame, then binary PCM.
//! Interim transcripts replace each other until `isFinal`.

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::languages::ISO;
use super::schema::{Choice, Field, get_bool, get_int, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, group_by_speaker, pcm_bytes};

pub struct Inworld;

const ENV: &str = "INWORLD_API_KEY";
const URL: &str = "wss://api.inworld.ai/stt/v1/transcribe:streamBidirectional";

#[async_trait]
impl Provider for Inworld {
    fn id(&self) -> &'static str {
        "inworld"
    }

    fn name(&self) -> &'static str {
        "Inworld"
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
                "Inworld's speech-to-text model.",
                "inworld/inworld-stt-1",
                &[("inworld/inworld-stt-1", "Inworld STT-1")],
            )
            .custom(),
            Field::select_from("language", "Language", "The spoken language, or auto-detect.", "", Choice::list(ISO)).custom(),
            Field::toggle("diarization", "Speaker labels", "Detect who is speaking. Experimental at Inworld.", false),
            Field::tags("prompts", "Key terms", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
            Field::int("max_turn_silence", "Pause to split (ms)", "Silence that always ends a turn.", 768, (200, 5000, 64)),
        ]
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        format!("stt-1 · {}", if lang.is_empty() { "auto" } else { &lang })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        // There is no read-only endpoint for STT keys, and the key is only
        // checked once the config arrives: send it and end the stream at once.
        let key = api_key(s, ENV, "Inworld")?;
        let mut ws = ws::connect(URL, &[("Authorization", format!("Basic {key}"))]).await?;
        use futures::{SinkExt, StreamExt};
        ws.send(json_msg(config(s))).await?;
        ws.send(json_msg(json!({"closeStream": {}}))).await?;
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), ws.next()).await;
        let _ = ws.close(None).await;
        match reply {
            Ok(Some(Ok(Message::Text(t)))) => match error(&serde_json::from_str(t.as_str()).unwrap_or_default()) {
                Some(e) => bail!("{e}"),
                None => Ok("Key works".into()),
            },
            Ok(Some(Ok(Message::Close(Some(f))))) if u16::from(f.code) != 1000 => bail!("server closed the connection: {}", f.reason),
            Ok(Some(Err(e))) => Err(e.into()),
            _ => Ok("Key works".into()),
        }
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Inworld")?;
        // The portal shows the key already base64-encoded for Basic auth.
        let mut ws = ws::connect(URL, &[("Authorization", format!("Basic {key}"))]).await?;
        use futures::SinkExt;
        ws.send(json_msg(config(s))).await?;
        sink.connected();
        let mut h = Handler { diarize: get_bool(s, "diarization"), closing: false, done: false };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn config(s: &Settings) -> Value {
    let mut c = json!({
        "modelId": get_str(s, "model"),
        "audioEncoding": "LINEAR16",
        "sampleRateHertz": 16000,
        "numberOfChannels": 1,
        "includeWordTimestamps": true,
        "enableSpeakerDiarization": get_bool(s, "diarization"),
        "inworldSttV1Config": {"maxTurnSilence": get_int(s, "max_turn_silence").clamp(200, 5000)},
    });
    let lang = get_str(s, "language");
    if !lang.is_empty() {
        c["language"] = lang.into();
    }
    let prompts = get_list(s, "prompts");
    if !prompts.is_empty() {
        c["prompts"] = json!(prompts);
    }
    json!({"transcribeConfig": c, "audioProtocol": "BINARY"})
}

fn error(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    Some(e["message"].as_str().or(e.as_str()).unwrap_or("error").to_string())
}

struct Handler {
    diarize: bool,
    closing: bool,
    done: bool,
}

fn utterances(t: &Value, diarize: bool, now: f64) -> Vec<Utt> {
    let text = t["transcript"].as_str().unwrap_or_default().trim();
    if text.is_empty() {
        return vec![];
    }
    let words: Vec<(Option<String>, String, f64, f64)> = t["wordTimestamps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| {
            let start = w["startTimeMs"].as_f64().unwrap_or(0.0) / 1000.0;
            let spk = if diarize { w["speaker"].as_i64().map(|i| i.to_string()).or(w["speaker"].as_str().map(String::from)) } else { None };
            (spk, w["word"].as_str().unwrap_or_default().to_string(), start, w["endTimeMs"].as_f64().map(|e| e / 1000.0).unwrap_or(start))
        })
        .collect();
    let (start, end) = match (words.first(), words.last()) {
        (Some(a), Some(b)) => (a.2, b.3),
        _ => (now, now),
    };
    let groups = group_by_speaker(words, " ");
    if diarize && groups.len() > 1 { groups } else { vec![Utt::new(groups.first().and_then(|g| g.speaker.clone()), text, start, end)] }
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        self.closing = true;
        vec![json_msg(json!({"endTurn": {}})), json_msg(json!({"closeStream": {}}))]
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        if let Some(e) = error(&v) {
            bail!("{e}");
        }
        let r = &v["result"];
        if let Some(t) = r.get("transcription") {
            let u = utterances(t, self.diarize, sink.stream_secs());
            if t["isFinal"].as_bool().unwrap_or(false) {
                sink.final_(u);
                sink.interim(vec![]);
            } else {
                sink.interim(u);
            }
        } else if r.get("usage").is_some() && self.closing {
            self.done = true;
            return Ok(Flow::Done);
        }
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcription_messages() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler { diarize: false, closing: false, done: false };
        h.on_text(r#"{"result":{"transcription":{"transcript":"Please open","isFinal":false}}}"#, &sink).unwrap();
        h.on_text(
            r#"{"result":{"transcription":{"transcript":"Please open the door.","isFinal":true,"wordTimestamps":[{"word":"Please","startTimeMs":100,"endTimeMs":400},{"word":"door.","startTimeMs":900,"endTimeMs":1300}]}}}"#,
            &sink,
        )
        .unwrap();
        h.on_end();
        assert!(matches!(h.on_text(r#"{"result":{"usage":{"transcribedAudioMs":2400}}}"#, &sink).unwrap(), Flow::Done));
        let mut finals = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let crate::providers::ProviderEvent::Final(u) = e {
                finals.extend(u);
            }
        }
        assert_eq!(finals[0].text, "Please open the door.");
        assert_eq!((finals[0].start, finals[0].end), (0.1, 1.3));
    }

    #[test]
    fn auth_errors() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler { diarize: false, closing: false, done: false };
        let e = h.on_text(r#"{"error":{"code":16, "message":"Invalid authorization credentials"}}"#, &sink).unwrap_err();
        assert!(e.to_string().contains("Invalid authorization"));
    }

    #[test]
    fn config_is_wrapped() {
        let mut s = Settings::new();
        crate::providers::fill(&Inworld, &mut s);
        let c = config(&s);
        assert_eq!(c["transcribeConfig"]["sampleRateHertz"], 16000);
        assert_eq!(c["audioProtocol"], "BINARY");
        assert!(c["transcribeConfig"].get("language").is_none());
    }
}
