//! Cartesia Ink speech to text, on the endpoint with turn detection: text
//! grows within a turn (`turn.update`) and is final at `turn.end`.

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::schema::{Choice, Field, get_float, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct Cartesia;

const ENV: &str = "CARTESIA_API_KEY";
const VERSION: &str = "2026-08-14";

fn is_preview(model: &str) -> bool {
    model != "ink-2"
}

#[async_trait]
impl Provider for Cartesia {
    fn id(&self) -> &'static str {
        "cartesia"
    }

    fn name(&self) -> &'static str {
        "Cartesia"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(ENV),
            Field::select(
                "model",
                "Model",
                "Ink-2 is stable and detects en, es, fr, hi and ja. Ink preview covers 44 languages. Cartesia doesn't label speakers.",
                "ink-2",
                &[("ink-2", "Ink-2"), ("ink-preview", "Ink preview")],
            )
            .custom()
            .dynamic("models"),
        ];
        if is_preview(&get_str(s, "model")) {
            f.push(Field::tags("language_hints", "Language hints", "Up to 6 languages you expect, e.g. en, zh.", "automatic (e.g. en, zh)"));
        }
        f.extend([
            Field::tags("keyterms", "Key terms", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
            Field::float(
                "turn_end_threshold",
                "End of turn",
                "Confidence needed to end a turn. Lower ends turns sooner, higher keeps sentences together.",
                0.3,
                (0.05, 0.5, 0.05),
            ),
        ]);
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let hints = get_list(s, "language_hints");
        let model = get_str(s, "model");
        if is_preview(&model) && !hints.is_empty() { format!("{model} · {}", hints.join(",")) } else { format!("{model} · auto") }
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        self.fetch_options("models", s).await?;
        Ok("Key works".into())
    }

    async fn fetch_options(&self, source: &str, s: &Settings) -> Result<Vec<Choice>> {
        if source != "models" {
            bail!("unknown list");
        }
        let key = api_key(s, ENV, "Cartesia")?;
        let resp = http().get("https://api.cartesia.ai/models?capability=stt").bearer_auth(&key).header("Cartesia-Version", VERSION).send().await?;
        let v: Value = check(resp).await?.json().await?;
        let list = v["data"].as_array().ok_or_else(|| anyhow!("unexpected response"))?;
        Ok(list
            .iter()
            .filter(|m| m["modes"].as_array().is_none_or(|a| a.iter().any(|x| x == "stream")))
            .filter_map(|m| m["id"].as_str().map(Choice::same))
            .collect())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Cartesia")?;
        let ws = ws::connect(build_url(s).as_str(), &[("X-API-Key", key)]).await?;
        sink.connected();
        let mut h = Handler::default();
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn build_url(s: &Settings) -> url::Url {
    let model = get_str(s, "model");
    let mut u = url::Url::parse("wss://api.cartesia.ai/stt/turns/websocket").unwrap();
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("model", &model)
            .append_pair("encoding", "pcm_s16le")
            .append_pair("sample_rate", "16000")
            .append_pair("cartesia_version", VERSION)
            .append_pair("turn_end_threshold", &format!("{:.2}", get_float(s, "turn_end_threshold").clamp(0.05, 0.5)));
        if is_preview(&model) {
            for h in get_list(s, "language_hints").iter().take(6) {
                q.append_pair("language_hint", h);
            }
        }
        for k in get_list(s, "keyterms") {
            q.append_pair("keyterm", &k);
        }
    }
    u
}

#[derive(Default)]
struct Handler {
    /// Text of the open turn and when it started.
    turn: Option<Utt>,
    closing: bool,
    done: bool,
}

fn span(v: &Value) -> Option<(f64, f64)> {
    let w = v["words"].as_array()?;
    Some((w.first()?["start"].as_f64()?, w.last()?["end"].as_f64()?))
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        self.closing = true;
        self.done = self.turn.is_none();
        vec![json_msg(json!({"type": "close"}))]
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        let transcript = v["transcript"].as_str().unwrap_or_default().trim();
        match v["type"].as_str().unwrap_or_default() {
            "turn.update" | "turn.eager_end" | "turn.resume" => {
                let now = sink.stream_secs();
                let (start, end) = span(&v).unwrap_or((self.turn.as_ref().map(|t| t.start).unwrap_or(now), now));
                let u = Utt::new(None, transcript, start, end);
                sink.interim(if transcript.is_empty() { vec![] } else { vec![u.clone()] });
                self.turn = Some(u);
            }
            "turn.end" => {
                let now = sink.stream_secs();
                let (start, end) = span(&v).unwrap_or((self.turn.as_ref().map(|t| t.start).unwrap_or(now), now));
                self.turn = None;
                sink.final_(vec![Utt::new(None, transcript, start, end)]);
                sink.interim(vec![]);
                if self.closing {
                    self.done = true;
                }
            }
            "done" => {
                self.done = true;
                return Ok(Flow::Done);
            }
            "error" => bail!("{}", v["message"].as_str().or(v["title"].as_str()).unwrap_or("error")),
            _ => {}
        }
        Ok(Flow::Continue)
    }

    fn on_finish(&mut self, sink: &EventSink) {
        // A turn still open when the stream closed: keep what was heard.
        if let Some(t) = self.turn.take() {
            sink.final_(vec![t]);
            sink.interim(vec![]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderEvent;

    #[test]
    fn turns_become_final() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler::default();
        h.on_text(r#"{"type":"turn.update","transcript":"Hey can you help"}"#, &sink).unwrap();
        h.on_text(r#"{"type":"turn.end","transcript":"Hey can you help me?","words":[{"word":"Hey","start":0.5,"end":0.7},{"word":"me?","start":1.4,"end":1.6}]}"#, &sink)
            .unwrap();
        h.on_text(r#"{"type":"turn.update","transcript":"And then"}"#, &sink).unwrap();
        h.on_end();
        assert!(!h.finished());
        h.on_finish(&sink);
        let mut finals = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let ProviderEvent::Final(u) = e {
                finals.extend(u);
            }
        }
        assert_eq!(finals.len(), 2);
        assert_eq!((finals[0].start, finals[0].end), (0.5, 1.6));
        assert_eq!(finals[1].text, "And then");
    }

    #[test]
    fn url_drops_hints_for_ink_2() {
        let mut s = Settings::new();
        crate::providers::fill(&Cartesia, &mut s);
        s.insert("language_hints".into(), crate::providers::schema::parse_tags("en"));
        assert!(!build_url(&s).to_string().contains("language_hint"));
        s.insert("model".into(), "ink-preview".into());
        let u = build_url(&s).to_string();
        assert!(u.contains("language_hint=en") && u.contains("cartesia_version="), "{u}");
    }
}
