//! Soniox real-time API. Results come as tokens (often parts of words, with
//! their own leading spaces) that are final or not; final ones are sent once.
//! Final tokens are held until a sentence, endpoint or speaker change ends
//! them, so the transcript gets whole phrases instead of word pieces.

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::languages::ISO;
use super::schema::{Choice, Field, get_bool, get_int, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct Soniox;

const ENV: &str = "SONIOX_API_KEY";

fn hosts(region: &str) -> (&'static str, &'static str) {
    match region {
        "eu" => ("stt-rt.eu.soniox.com", "api.eu.soniox.com"),
        "jp" => ("stt-rt.jp.soniox.com", "api.jp.soniox.com"),
        "in" => ("stt-rt.in.soniox.com", "api.in.soniox.com"),
        _ => ("stt-rt.soniox.com", "api.soniox.com"),
    }
}

#[async_trait]
impl Provider for Soniox {
    fn id(&self) -> &'static str {
        "soniox"
    }

    fn name(&self) -> &'static str {
        "Soniox"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn speaker_labels_key(&self) -> Option<&'static str> {
        Some("diarization")
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(ENV),
            Field::select("model", "Model", "Real-time model. Open the list to fetch the current ones.", "stt-rt-v6", &[("stt-rt-v6", "stt-rt-v6")])
                .custom()
                .dynamic("models"),
            Field::select(
                "region",
                "Region",
                "Where audio is processed. A regional host needs a key from a project in that region.",
                "",
                &[("", "United States (default)"), ("eu", "European Union"), ("jp", "Japan"), ("in", "India")],
            ),
            Field::toggle("diarization", "Speaker labels", "Detect who is speaking (up to 15 speakers).", true),
            Field::tags(
                "language_hints",
                "Language hints",
                "Languages you expect, e.g. en, zh. Soniox detects the language and follows switches mid-sentence; hints only bias it.",
                "automatic (e.g. en, zh)",
            ),
        ];
        if !get_list(s, "language_hints").is_empty() {
            f.push(Field::toggle("language_hints_strict", "Only these languages", "Restrict output to the hinted languages.", false));
        }
        f.extend([
            Field::tags("terms", "Key terms", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, Nathan"),
            Field::text("context", "Context", "Optional text about the conversation: topic, names, jargon.", "", "e.g. A weekly engineering standup"),
            Field::toggle(
                "endpoint_detection",
                "Endpoint detection",
                "Finalize text as soon as a speaker finishes. Snappier, but slightly less accurate speaker labels.",
                false,
            ),
            Field::int(
                "max_endpoint_delay_ms",
                "Max endpoint delay (ms)",
                "With endpoint detection: the longest wait before a pause counts as the end.",
                2000,
                (500, 3000, 250),
            ),
            Field::select_from(
                "translate_to",
                "Translate to",
                "Show a live translation in this language instead of the original speech.",
                "",
                std::iter::once(Choice::new("", "Off (original speech)")).chain(Choice::list(&ISO[1..])).collect(),
            )
            .custom(),
        ]);
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let hints = get_list(s, "language_hints");
        let mut out = format!("{} · {}", get_str(s, "model"), if hints.is_empty() { "auto".into() } else { hints.join(",") });
        let tr = get_str(s, "translate_to");
        if !tr.is_empty() {
            out.push_str(&format!(" → {tr}"));
        }
        out
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "Soniox")?;
        let api = hosts(&get_str(s, "region")).1;
        let resp = http().get(format!("https://{api}/v1/models")).bearer_auth(&key).send().await?;
        check(resp).await?;
        Ok("Key works".into())
    }

    async fn fetch_options(&self, source: &str, s: &Settings) -> Result<Vec<Choice>> {
        if source != "models" {
            bail!("unknown list");
        }
        let key = api_key(s, ENV, "Soniox")?;
        let api = hosts(&get_str(s, "region")).1;
        let v: Value = check(http().get(format!("https://{api}/v1/models")).bearer_auth(&key).send().await?).await?.json().await?;
        let list = v["models"].as_array().ok_or_else(|| anyhow!("unexpected response"))?;
        Ok(list
            .iter()
            .filter(|m| m["transcription_mode"].as_str() == Some("real_time"))
            .filter_map(|m| {
                let id = m["id"].as_str()?;
                let label = match m["aliased_model_id"].as_str() {
                    Some(a) if !a.is_empty() => format!("{id} (→ {a})"),
                    _ => id.to_string(),
                };
                Some(Choice::new(id, label))
            })
            .collect())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Soniox")?;
        let url = format!("wss://{}/transcribe-websocket", hosts(&get_str(s, "region")).0);
        let mut ws = ws::connect(&url, &[("Authorization", format!("Bearer {key}"))]).await?;
        use futures::SinkExt;
        ws.send(json_msg(start_message(s))).await?;
        sink.connected();
        let mut h = Handler { diarize: get_bool(s, "diarization"), translated: !get_str(s, "translate_to").is_empty(), ..Default::default() };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn start_message(s: &Settings) -> Value {
    let mut m = json!({
        "model": get_str(s, "model"),
        "audio_format": "pcm_s16le",
        "sample_rate": 16000,
        "num_channels": 1,
        "enable_speaker_diarization": get_bool(s, "diarization"),
    });
    let hints = get_list(s, "language_hints");
    if !hints.is_empty() {
        m["language_hints"] = json!(hints);
        if get_bool(s, "language_hints_strict") {
            m["language_hints_strict"] = true.into();
        }
    }
    if get_bool(s, "endpoint_detection") {
        m["enable_endpoint_detection"] = true.into();
        m["max_endpoint_delay_ms"] = get_int(s, "max_endpoint_delay_ms").clamp(500, 3000).into();
    }
    let mut context = json!({});
    let terms = get_list(s, "terms");
    if !terms.is_empty() {
        context["terms"] = json!(terms);
    }
    let text = get_str(s, "context");
    if !text.trim().is_empty() {
        context["text"] = text.trim().into();
    }
    if context.as_object().is_some_and(|o| !o.is_empty()) {
        m["context"] = context;
    }
    let tr = get_str(s, "translate_to");
    if !tr.is_empty() {
        m["translation"] = json!({"type": "one_way", "target_language": tr});
    }
    m
}

#[derive(Default)]
struct Handler {
    diarize: bool,
    /// Show translated tokens instead of the original speech.
    translated: bool,
    /// Final text waiting for the end of its sentence.
    pending: Vec<Utt>,
    finished: bool,
}

/// Ends a phrase: flush what's pending so it shows as final text.
fn ends_sentence(text: &str) -> bool {
    text.trim_end().ends_with(['.', '?', '!', '。', '？', '！', '…'])
}

fn push_token(out: &mut Vec<Utt>, spk: Option<String>, text: &str, start: f64, end: f64) {
    match out.last_mut() {
        Some(u) if u.speaker == spk => {
            u.text.push_str(text);
            u.end = end;
        }
        _ => out.push(Utt::new(spk, text, start, end)),
    }
}

impl Handler {
    fn flush(&mut self, sink: &EventSink) {
        if !self.pending.is_empty() {
            sink.final_(std::mem::take(&mut self.pending));
        }
    }

    fn on_tokens(&mut self, v: &Value, sink: &EventSink) {
        let mut interim = vec![];
        for t in v["tokens"].as_array().into_iter().flatten() {
            let text = t["text"].as_str().unwrap_or_default();
            if text == "<end>" || text == "<fin>" {
                self.flush(sink);
                continue;
            }
            let status = t["translation_status"].as_str().unwrap_or("none");
            if self.translated == (status == "original") && status != "none" {
                continue;
            }
            let spk = if self.diarize { t["speaker"].as_str().map(String::from) } else { None };
            let start = t["start_ms"].as_f64().unwrap_or(0.0) / 1000.0;
            let end = t["end_ms"].as_f64().map(|e| e / 1000.0).unwrap_or(start);
            if t["is_final"].as_bool().unwrap_or(false) {
                // A new speaker ends the previous one's phrase.
                if self.pending.last().is_some_and(|u| u.speaker != spk) {
                    self.flush(sink);
                }
                push_token(&mut self.pending, spk, text, start, end);
                if ends_sentence(text) {
                    self.flush(sink);
                }
            } else {
                push_token(&mut interim, spk, text, start, end);
            }
        }
        let mut shown = self.pending.clone();
        for u in interim {
            let (spk, text, start, end) = (u.speaker, u.text, u.start, u.end);
            push_token(&mut shown, spk, &text, start, end);
        }
        sink.interim(shown);
    }
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        // An empty text frame ends the stream; the server flushes and says `finished`.
        vec![Message::text("")]
    }

    fn finished(&self) -> bool {
        self.finished
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        if let Some(code) = v["error_code"].as_i64() {
            bail!("{} ({code})", v["error_message"].as_str().unwrap_or("error"));
        }
        self.on_tokens(&v, sink);
        if v["finished"].as_bool().unwrap_or(false) {
            self.flush(sink);
            sink.interim(vec![]);
            self.finished = true;
            return Ok(Flow::Done);
        }
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderEvent;

    fn events(rx: &mut tokio::sync::mpsc::UnboundedReceiver<(u64, ProviderEvent)>) -> (Vec<Utt>, Vec<Utt>) {
        let (mut finals, mut interim) = (vec![], vec![]);
        while let Ok((_, e)) = rx.try_recv() {
            match e {
                ProviderEvent::Final(u) => finals.extend(u),
                ProviderEvent::Interim(u) => interim = u,
                _ => {}
            }
        }
        (finals, interim)
    }

    #[test]
    fn holds_word_pieces_until_the_sentence_ends() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler { diarize: true, ..Default::default() };
        h.on_text(
            r#"{"tokens":[{"text":"Hel","start_ms":600,"end_ms":700,"is_final":true,"speaker":"1"},
            {"text":"lo","start_ms":700,"end_ms":760,"is_final":true,"speaker":"1"},
            {"text":" wor","start_ms":800,"end_ms":900,"is_final":false,"speaker":"1"}]}"#,
            &sink,
        )
        .unwrap();
        let (finals, interim) = events(&mut rx);
        assert!(finals.is_empty());
        assert_eq!(interim[0].text, "Hello wor");
        h.on_text(
            r#"{"tokens":[{"text":" world.","start_ms":800,"end_ms":1000,"is_final":true,"speaker":"1"},
            {"text":" Hi","start_ms":1200,"end_ms":1400,"is_final":true,"speaker":"2"}]}"#,
            &sink,
        )
        .unwrap();
        let (finals, interim) = events(&mut rx);
        assert_eq!(finals.len(), 1);
        assert_eq!(finals[0].text, "Hello world.");
        assert_eq!(finals[0].start, 0.6);
        assert_eq!(interim[0].text, " Hi");
        h.on_text(r#"{"tokens":[],"finished":true}"#, &sink).unwrap();
        let (finals, _) = events(&mut rx);
        assert_eq!(finals[0].speaker.as_deref(), Some("2"));
        assert!(h.finished());
    }

    #[test]
    fn shows_translation_only() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler { translated: true, ..Default::default() };
        h.on_text(
            r#"{"tokens":[{"text":"Hola.","is_final":true,"translation_status":"original"},
            {"text":"Hello.","is_final":true,"translation_status":"translation"}]}"#,
            &sink,
        )
        .unwrap();
        let (finals, _) = events(&mut rx);
        assert_eq!(finals.len(), 1);
        assert_eq!(finals[0].text, "Hello.");
    }

    #[test]
    fn errors_stop_the_session() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler::default();
        let e = h.on_text(r#"{"tokens":[],"error_code":401,"error_type":"unauthenticated","error_message":"Invalid API key."}"#, &sink);
        assert!(e.unwrap_err().to_string().contains("Invalid API key"));
    }

    #[test]
    fn start_message_shape() {
        let mut s = Settings::new();
        crate::providers::fill(&Soniox, &mut s);
        s.insert("terms".into(), crate::providers::schema::parse_tags("Kubernetes"));
        let m = start_message(&s);
        assert_eq!(m["model"], "stt-rt-v6");
        assert_eq!(m["audio_format"], "pcm_s16le");
        assert_eq!(m["enable_speaker_diarization"], true);
        assert_eq!(m["context"]["terms"][0], "Kubernetes");
        assert!(m.get("translation").is_none());
        assert!(m.get("language_hints").is_none());
    }
}
