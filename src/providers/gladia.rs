//! Gladia live v2. A POST creates the session with all settings and returns
//! the WebSocket URL to stream to. Live sessions have no speaker labels.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::languages::ISO;
use super::schema::{Choice, Field, get_bool, get_float, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct Gladia;

const ENV: &str = "GLADIA_API_KEY";
const API: &str = "https://api.gladia.io/v2/live";

#[async_trait]
impl Provider for Gladia {
    fn id(&self) -> &'static str {
        "gladia"
    }

    fn name(&self) -> &'static str {
        "Gladia"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn schema(&self, _s: &Settings) -> Vec<Field> {
        vec![
            Field::secret(ENV),
            Field::select(
                "model",
                "Model",
                "Gladia's live model. Gladia doesn't label speakers in live sessions.",
                "solaria-1",
                &[("solaria-1", "Solaria-1")],
            )
            .custom(),
            Field::select("region", "Region", "Where audio is processed.", "", &[("", "Nearest"), ("us-west", "US West"), ("eu-west", "EU West")]),
            Field::tags("languages", "Languages", "One language fixes it; several or none detect it. Codes like en, zh.", "automatic (e.g. en, zh)"),
            Field::toggle("code_switching", "Language switching", "Detect the language again for every utterance.", false),
            Field::float(
                "endpointing",
                "Endpointing (s)",
                "Silence that ends an utterance. Lower is snappier, higher keeps sentences together.",
                0.3,
                (0.05, 10.0, 0.05),
            ),
            Field::tags("vocabulary", "Key terms", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
            Field::toggle("audio_enhancer", "Audio enhancer", "Clean up noisy audio before recognition.", false),
            Field::select_from(
                "translate_to",
                "Translate to",
                "Show a live translation in this language instead of the original speech.",
                "",
                std::iter::once(Choice::new("", "Off (original speech)")).chain(Choice::list(&ISO[1..])).collect(),
            )
            .custom(),
        ]
    }

    fn summary(&self, s: &Settings) -> String {
        let langs = get_list(s, "languages");
        format!("{} · {}", get_str(s, "model"), if langs.is_empty() { "auto".into() } else { langs.join(",") })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "Gladia")?;
        check(http().get(format!("{API}?limit=1")).header("x-gladia-key", &key).send().await?).await?;
        Ok("Key works".into())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Gladia")?;
        let region = get_str(s, "region");
        let url = if region.is_empty() { API.to_string() } else { format!("{API}?region={region}") };
        let resp = http().post(url).header("x-gladia-key", &key).json(&session_config(s)).send().await?;
        let v: Value = check(resp).await?.json().await?;
        let ws_url = v["url"].as_str().ok_or_else(|| anyhow!("Gladia didn't return a session URL"))?;
        let ws = ws::connect(ws_url, &[]).await?;
        sink.connected();
        let mut h = Handler { translated: !get_str(s, "translate_to").is_empty(), done: false };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn session_config(s: &Settings) -> Value {
    let mut c = json!({
        "encoding": "wav/pcm",
        "sample_rate": 16000,
        "bit_depth": 16,
        "channels": 1,
        "model": get_str(s, "model"),
        "language_config": {"languages": get_list(s, "languages"), "code_switching": get_bool(s, "code_switching")},
        "endpointing": get_float(s, "endpointing").clamp(0.01, 10.0),
        "messages_config": {"receive_partial_transcripts": true, "receive_final_transcripts": true, "receive_errors": true},
    });
    if get_bool(s, "audio_enhancer") {
        c["pre_processing"] = json!({"audio_enhancer": true});
    }
    let mut rt = json!({});
    let vocab = get_list(s, "vocabulary");
    if !vocab.is_empty() {
        rt["custom_vocabulary"] = true.into();
        rt["custom_vocabulary_config"] = json!({"vocabulary": vocab});
    }
    let tr = get_str(s, "translate_to");
    if !tr.is_empty() {
        rt["translation"] = true.into();
        rt["translation_config"] = json!({"target_languages": [tr], "match_original_utterances": true});
        c["messages_config"]["receive_realtime_processing_events"] = true.into();
    }
    if rt.as_object().is_some_and(|o| !o.is_empty()) {
        c["realtime_processing"] = rt;
    }
    c
}

struct Handler {
    translated: bool,
    done: bool,
}

fn utterance(u: &Value) -> Utt {
    let start = u["start"].as_f64().unwrap_or(0.0);
    Utt::new(None, u["text"].as_str().unwrap_or_default().trim(), start, u["end"].as_f64().unwrap_or(start))
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        vec![json_msg(json!({"type": "stop_recording"}))]
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        if let Some(e) = v["error"].as_object() {
            let msg = e.get("message").and_then(Value::as_str).unwrap_or("error");
            sink.error(format!("Gladia: {msg}"));
        }
        let d = &v["data"];
        match v["type"].as_str().unwrap_or_default() {
            "transcript" => {
                let final_ = d["is_final"].as_bool().unwrap_or(false);
                // When translating, partials still show the original speech.
                if !final_ {
                    sink.interim(vec![utterance(&d["utterance"])]);
                } else if !self.translated {
                    sink.final_(vec![utterance(&d["utterance"])]);
                    sink.interim(vec![]);
                }
            }
            "translation" if self.translated => {
                sink.final_(vec![utterance(&d["translated_utterance"])]);
                sink.interim(vec![]);
            }
            "end_session" => {
                self.done = true;
                return Ok(Flow::Done);
            }
            _ => {}
        }
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderEvent;

    #[test]
    fn transcript_messages() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler { translated: false, done: false };
        h.on_text(
            r#"{"session_id":"x","type":"transcript","data":{"id":"00-1","is_final":true,"utterance":{"start":0,"end":0.48,"text":"Hello world.","language":"en"}}}"#,
            &sink,
        )
        .unwrap();
        assert!(matches!(h.on_text(r#"{"type":"end_session","data":{}}"#, &sink).unwrap(), Flow::Done));
        let mut finals = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let ProviderEvent::Final(u) = e {
                finals.extend(u);
            }
        }
        assert_eq!(finals[0].text, "Hello world.");
        assert_eq!(finals[0].end, 0.48);
    }

    #[test]
    fn config_shape() {
        let mut s = Settings::new();
        crate::providers::fill(&Gladia, &mut s);
        let c = session_config(&s);
        assert_eq!(c["sample_rate"], 16000);
        assert_eq!(c["messages_config"]["receive_partial_transcripts"], true);
        assert!(c.get("realtime_processing").is_none());
        s.insert("translate_to".into(), "fr".into());
        assert_eq!(session_config(&s)["realtime_processing"]["translation_config"]["target_languages"][0], "fr");
    }
}
