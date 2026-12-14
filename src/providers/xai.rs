//! xAI Grok Voice Transcribe over WebSocket. Settings go in the URL, audio
//! as binary PCM; partial results are interim until `is_final`.

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::languages::ISO;
use super::schema::{Choice, Field, get_bool, get_float, get_int, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, check, group_by_speaker, http, pcm_bytes};

pub struct Xai;

const ENV: &str = "XAI_API_KEY";

#[async_trait]
impl Provider for Xai {
    fn id(&self) -> &'static str {
        "xai"
    }

    fn name(&self) -> &'static str {
        "xAI"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn speaker_labels_key(&self) -> Option<&'static str> {
        Some("diarize")
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(ENV),
            Field::select(
                "model",
                "Model",
                "Grok Voice Transcribe. 2.0 is the newest.",
                "grok-voice-transcribe-2.0",
                &[("grok-voice-transcribe-2.0", "Grok Voice Transcribe 2.0"), ("grok-voice-transcribe-1.0", "Grok Voice Transcribe 1.0")],
            )
            .custom(),
            Field::select_from(
                "language",
                "Language",
                "Optional. The model detects the language and follows switches; a language biases it and enables formatting.",
                "",
                Choice::list(ISO),
            )
            .custom(),
        ];
        if !get_str(s, "language").is_empty() {
            f.push(Field::toggle("format", "Smart format", "Write spoken numbers, currency and units in written form.", true));
        }
        f.extend([
            Field::toggle("diarize", "Speaker labels", "Detect who is speaking (diarization).", true),
            Field::toggle("filler_words", "Filler words", "Keep \"uh\" and \"um\" in the transcript.", false),
            Field::tags("keyterms", "Key terms", "Words and names to recognize better (up to 100), comma separated.", "e.g. Kubernetes, Nathan"),
            Field::int(
                "endpointing",
                "Endpointing (ms)",
                "Silence that ends an utterance. Lower is snappier, higher keeps sentences together.",
                400,
                (0, 5000, 50),
            ),
            Field::float(
                "smart_turn",
                "Smart turn",
                "Predict whether a pause ends the thought before ending the utterance. 0 turns it off; otherwise the confidence needed (0.1–1).",
                0.0,
                (0.0, 1.0, 0.05),
            ),
        ]);
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        let model = get_str(s, "model");
        format!("{} · {}", model.strip_prefix("grok-voice-").unwrap_or(&model), if lang.is_empty() { "auto" } else { &lang })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "xAI")?;
        let v: Value = check(http().get("https://api.x.ai/v1/api-key").bearer_auth(&key).send().await?).await?.json().await?;
        Ok(match v["name"].as_str() {
            Some(n) if !n.is_empty() => format!("Key works ({n})"),
            _ => "Key works".into(),
        })
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "xAI")?;
        let mut ws = ws::connect(build_url(s).as_str(), &[("Authorization", format!("Bearer {key}"))]).await?;
        ws::wait_for(&mut ws, |v| match v["type"].as_str() {
            Some("transcript.created") => Ok(true),
            Some("error") => bail!("{}", v["message"].as_str().unwrap_or("error")),
            _ => Ok(false),
        })
        .await?;
        sink.connected();
        let mut h = Handler { diarize: get_bool(s, "diarize"), done: false };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn build_url(s: &Settings) -> url::Url {
    let mut u = url::Url::parse("wss://api.x.ai/v1/stt").unwrap();
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("model", &get_str(s, "model"))
            .append_pair("sample_rate", "16000")
            .append_pair("encoding", "pcm")
            .append_pair("interim_results", "true")
            .append_pair("endpointing", &get_int(s, "endpointing").clamp(0, 5000).to_string());
        let lang = get_str(s, "language");
        if !lang.is_empty() {
            q.append_pair("language", &lang);
            if get_bool(s, "format") {
                q.append_pair("format", "true");
            }
        }
        for k in ["diarize", "filler_words"] {
            if get_bool(s, k) {
                q.append_pair(k, "true");
            }
        }
        for k in get_list(s, "keyterms").iter().take(100) {
            q.append_pair("keyterm", k);
        }
        let st = get_float(s, "smart_turn");
        if st > 0.0 {
            q.append_pair("smart_turn", &format!("{:.2}", st.clamp(0.0, 1.0)));
        }
    }
    u
}

struct Handler {
    diarize: bool,
    done: bool,
}

fn utterances(v: &Value, diarize: bool) -> Vec<Utt> {
    let text = v["text"].as_str().unwrap_or_default().trim();
    if text.is_empty() {
        return vec![];
    }
    let start = v["start"].as_f64().unwrap_or(0.0);
    let end = start + v["duration"].as_f64().unwrap_or(0.0);
    let words = v["words"].as_array().filter(|w| !w.is_empty());
    match words {
        Some(words) if diarize => {
            let groups = group_by_speaker(
                words.iter().map(|w| {
                    let s = w["start"].as_f64().unwrap_or(start);
                    (
                        w["speaker"].as_i64().map(|i| i.to_string()),
                        w["text"].as_str().unwrap_or_default().to_string(),
                        s,
                        w["end"].as_f64().unwrap_or(s),
                    )
                }),
                " ",
            );
            if groups.len() <= 1 {
                // One speaker: keep the service's own spacing.
                vec![Utt::new(groups.first().and_then(|g| g.speaker.clone()), text, start, end)]
            } else {
                groups
            }
        }
        _ => vec![Utt::new(None, text, start, end)],
    }
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        vec![json_msg(json!({"type": "audio.done"}))]
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        match v["type"].as_str().unwrap_or_default() {
            "transcript.partial" => {
                let u = utterances(&v, self.diarize);
                if v["is_final"].as_bool().unwrap_or(false) {
                    sink.final_(u);
                    sink.interim(vec![]);
                } else {
                    sink.interim(u);
                }
            }
            "transcript.done" => {
                self.done = true;
                return Ok(Flow::Done);
            }
            "error" => bail!("{}", v["message"].as_str().unwrap_or("error")),
            _ => {}
        }
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partials_with_speakers() {
        let v: Value = serde_json::from_str(
            r#"{"type":"transcript.partial","text":"Hi there. Hello.","is_final":true,"speech_final":true,"start":1.0,"duration":2.0,
            "words":[{"text":"Hi","start":1.0,"end":1.2,"speaker":0},{"text":"there.","start":1.2,"end":1.5,"speaker":0},{"text":"Hello.","start":2.0,"end":2.6,"speaker":1}]}"#,
        )
        .unwrap();
        let u = utterances(&v, true);
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].text, "Hi there.");
        assert_eq!(u[1].speaker.as_deref(), Some("1"));
        let u = utterances(&v, false);
        assert_eq!(u[0].text, "Hi there. Hello.");
        assert_eq!((u[0].start, u[0].end), (1.0, 3.0));
    }

    #[test]
    fn url_has_settings() {
        let mut s = Settings::new();
        crate::providers::fill(&Xai, &mut s);
        s.insert("keyterms".into(), crate::providers::schema::parse_tags("Nathan Lee"));
        let u = build_url(&s).to_string();
        assert!(u.contains("model=grok-voice-transcribe-2.0") && u.contains("interim_results=true") && u.contains("diarize=true"), "{u}");
        assert!(u.contains("keyterm=Nathan+Lee"));
        assert!(!u.contains("format=") && !u.contains("smart_turn"));
    }
}
