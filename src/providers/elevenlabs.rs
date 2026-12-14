//! ElevenLabs Scribe realtime. Audio goes as base64 in JSON; the server
//! commits a segment at each pause (VAD) or predicted turn end.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use base64::Engine;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::languages::ISO;
use super::schema::{Choice, Field, get_bool, get_float, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct ElevenLabs;

const ENV: &str = "ELEVENLABS_API_KEY";
const RATE: u32 = 16_000;

fn is_v3(model: &str) -> bool {
    model.starts_with("scribe_v3")
}

fn host(region: &str) -> &'static str {
    match region {
        "us" => "api.us.elevenlabs.io",
        "eu" => "api.eu.residency.elevenlabs.io",
        "in" => "api.in.residency.elevenlabs.io",
        "sg" => "api.sg.residency.elevenlabs.io",
        _ => "api.elevenlabs.io",
    }
}

#[async_trait]
impl Provider for ElevenLabs {
    fn id(&self) -> &'static str {
        "elevenlabs"
    }

    fn name(&self) -> &'static str {
        "ElevenLabs"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn speaker_labels_key(&self) -> Option<&'static str> {
        Some("diarize")
    }

    fn diarization(&self, s: &Settings) -> super::Diarization {
        if !is_v3(&get_str(s, "model")) {
            return super::Diarization::Unsupported;
        }
        if get_bool(s, "diarize") { super::Diarization::On } else { super::Diarization::Off }
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let v3 = is_v3(&get_str(s, "model"));
        let mut f = vec![
            Field::secret(ENV),
            Field::select(
                "model",
                "Model",
                "Scribe v3 Live adds speaker labels, turn prediction and mid-sentence language switching.",
                "scribe_v3_live",
                &[("scribe_v3_live", "Scribe v3 Live"), ("scribe_v2_realtime", "Scribe v2 Realtime")],
            )
            .custom(),
            Field::select(
                "region",
                "Region",
                "Data residency. The EU, India and Singapore hosts need an account in that region.",
                "",
                &[("", "Global (default)"), ("us", "United States"), ("eu", "European Union"), ("in", "India"), ("sg", "Singapore")],
            ),
            Field::select_from("language", "Language", "Leave on auto-detect for mixed-language speech.", "", Choice::list(ISO)).custom(),
            // Always present so the `l` key can toggle it; ignored before v3.
            Field::toggle("diarize", "Speaker labels", "Detect who is speaking (Scribe v3 Live only).", true),
        ];
        if v3 {
            f.push(Field::toggle("multilang", "Language switching", "Follow speakers who switch languages mid-sentence.", false));
        }
        let mut commit = vec![("vad", "Pause (voice activity)")];
        if v3 {
            commit.push(("turn_prediction", "Predicted end of turn"));
        }
        f.extend([
            Field::select("commit_strategy", "Segment at", "What ends a segment and makes its text final.", "vad", &commit),
            Field::float("vad_silence_secs", "Pause to split (s)", "With pause segmenting: how long a silence ends a segment.", 1.5, (0.2, 3.0, 0.1)),
            Field::tags("keyterms", "Key terms", "Words and names to recognize better (up to 100), comma separated.", "e.g. Kubernetes, Nathan"),
            Field::toggle("no_verbatim", "Remove fillers", "Drop \"uh\", \"um\" and false starts.", false),
            Field::text("previous_text", "Context", "Optional short context for the start of the session.", "", "e.g. Weekly standup"),
        ]);
        f
    }

    fn normalize(&self, s: &mut Settings) {
        if !is_v3(&get_str(s, "model")) && get_str(s, "commit_strategy") == "turn_prediction" {
            s.insert("commit_strategy".into(), "vad".into());
        }
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        format!("{} · {}", get_str(s, "model"), if lang.is_empty() { "auto" } else { &lang })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "ElevenLabs")?;
        let resp = http().get(format!("https://{}/v1/user", host(&get_str(s, "region")))).header("xi-api-key", &key).send().await?;
        check(resp).await?;
        Ok("Key works".into())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "ElevenLabs")?;
        let url = build_url(s);
        let ws = ws::connect(url.as_str(), &[("xi-api-key", key)]).await?;
        sink.connected();
        let diarize = is_v3(&get_str(s, "model")) && get_bool(s, "diarize");
        let previous = get_str(s, "previous_text").trim().chars().take(50).collect::<String>();
        let mut h = Handler { diarize, previous: Some(previous).filter(|p| !p.is_empty()), ..Default::default() };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn build_url(s: &Settings) -> url::Url {
    let model = get_str(s, "model");
    let v3 = is_v3(&model);
    let mut u = url::Url::parse(&format!("wss://{}/v1/speech-to-text/realtime", host(&get_str(s, "region")))).unwrap();
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("model_id", &model)
            .append_pair("audio_format", "pcm_16000")
            .append_pair("include_timestamps", "true")
            .append_pair("commit_strategy", &get_str(s, "commit_strategy"));
        if get_str(s, "commit_strategy") == "vad" {
            q.append_pair("vad_silence_threshold_secs", &format!("{:.2}", get_float(s, "vad_silence_secs").clamp(0.2, 3.0)));
        }
        let lang = get_str(s, "language");
        if !lang.is_empty() {
            q.append_pair("language_code", &lang);
        }
        if v3 && get_bool(s, "diarize") {
            q.append_pair("diarize", "true");
        }
        if v3 && get_bool(s, "multilang") {
            q.append_pair("multilang_mode", "true");
        }
        if get_bool(s, "no_verbatim") {
            q.append_pair("no_verbatim", "true");
        }
        for k in get_list(s, "keyterms").iter().take(100) {
            q.append_pair("keyterms", k);
        }
    }
    u
}

#[derive(Default)]
struct Handler {
    diarize: bool,
    /// Context, sent with the first audio chunk only.
    previous: Option<String>,
    /// Speaker ids found to be the same person: from → to.
    merged: HashMap<String, String>,
    closing: bool,
    done: bool,
}

impl Handler {
    fn speaker(&self, w: &Value) -> Option<String> {
        let mut id = w["speaker_id"].as_str()?.to_string();
        // Merges can chain; ids are never reused, so this ends.
        while let Some(to) = self.merged.get(&id) {
            id = to.clone();
        }
        Some(id.strip_prefix("speaker_").unwrap_or(&id).to_string())
    }

    /// The last segment has arrived after the end of audio.
    fn segment_done(&mut self) {
        if self.closing {
            self.done = true;
        }
    }
}

/// Words (and the spacing between them) of a committed segment, by speaker.
fn utterances(v: &Value, h: &Handler) -> Vec<Utt> {
    let mut out: Vec<Utt> = vec![];
    for w in v["words"].as_array().into_iter().flatten() {
        let text = w["text"].as_str().unwrap_or_default();
        let spacing = w["type"].as_str() == Some("spacing");
        let spk = if h.diarize { h.speaker(w) } else { None };
        let (start, end) = (w["start"].as_f64().unwrap_or(0.0), w["end"].as_f64().unwrap_or(0.0));
        match out.last_mut() {
            Some(u) if spacing || u.speaker == spk => {
                u.text.push_str(text);
                if !spacing {
                    u.end = end;
                }
            }
            _ if spacing => {}
            _ => out.push(Utt::new(spk, text, start, end)),
        }
    }
    if out.is_empty() {
        let text = v["text"].as_str().unwrap_or_default();
        out.push(Utt::new(None, text, 0.0, 0.0));
    }
    out
}

impl Handler {
    fn emit(&mut self, v: &Value, sink: &EventSink) {
        let mut u = utterances(v, self);
        let at = sink.stream_secs();
        for x in &mut u {
            if x.end <= 0.0 {
                (x.start, x.end) = (at, at);
            }
        }
        sink.final_(u);
        sink.interim(vec![]);
        self.segment_done();
    }
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(pcm_bytes(pcm));
        let mut m = json!({"message_type": "input_audio_chunk", "audio_base_64": b64, "commit": false, "sample_rate": RATE});
        if let Some(p) = self.previous.take() {
            m["previous_text"] = p.into();
        }
        vec![json_msg(m)]
    }

    fn on_end(&mut self) -> Vec<Message> {
        self.closing = true;
        vec![json_msg(json!({"message_type": "input_audio_chunk", "audio_base_64": "", "commit": true, "sample_rate": RATE}))]
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn drain_timeout(&self) -> Duration {
        Duration::from_secs(6)
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        match v["message_type"].as_str().unwrap_or_default() {
            "partial_transcript" => {
                let text = v["text"].as_str().unwrap_or_default().trim();
                let spk = if self.diarize { v["words"].as_array().and_then(|w| w.iter().rev().find_map(|w| self.speaker(w))) } else { None };
                let at = sink.stream_secs();
                sink.interim(if text.is_empty() { vec![] } else { vec![Utt::new(spk, text, at, at)] });
            }
            // With timestamps on, this follows every commit and carries the
            // words. With speaker labels, the diarized event carries them instead.
            "committed_transcript_with_timestamps" if !self.diarize => {
                self.emit(&v, sink);
            }
            "diarized_transcript" if self.diarize => {
                self.emit(&v, sink);
            }
            "speakers_merged" => {
                if let (Some(from), Some(to)) = (v["from_speaker_id"].as_str(), v["to_speaker_id"].as_str()) {
                    self.merged.insert(from.to_string(), to.to_string());
                }
            }
            "session_started" | "committed_transcript" | "committed_transcript_with_timestamps" | "diarized_transcript" | "speaker_names" => {}
            "warning" | "commit_throttled" => {
                sink.info(format!("ElevenLabs: {}", v["warning"].as_str().or(v["error"].as_str()).unwrap_or("warning")))
            }
            t if t.ends_with("error") || v.get("error").is_some() => {
                bail!("{}", v["error"].as_str().map(String::from).unwrap_or_else(|| t.replace('_', " ")));
            }
            "quota_exceeded"
            | "rate_limited"
            | "queue_overflow"
            | "resource_exhausted"
            | "session_time_limit_exceeded"
            | "unaccepted_terms"
            | "invalid_request"
            | "chunk_size_exceeded"
            | "insufficient_audio_activity" => bail!("{}", t_or(&v)),
            _ => {}
        }
        Ok(Flow::Continue)
    }
}

fn t_or(v: &Value) -> String {
    v["error"].as_str().map(String::from).unwrap_or_else(|| v["message_type"].as_str().unwrap_or("error").replace('_', " "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderEvent;

    #[test]
    fn committed_words_by_speaker() {
        let v: Value = serde_json::from_str(
            r#"{"message_type":"committed_transcript_with_timestamps","text":"Hi there. Hello.","words":[
            {"text":"Hi","start":0.1,"end":0.3,"type":"word","speaker_id":"speaker_0"},
            {"text":" ","start":0.3,"end":0.35,"type":"spacing"},
            {"text":"there.","start":0.35,"end":0.7,"type":"word","speaker_id":"speaker_0"},
            {"text":" ","start":0.7,"end":0.9,"type":"spacing"},
            {"text":"Hello.","start":0.9,"end":1.3,"type":"word","speaker_id":"speaker_1"}]}"#,
        )
        .unwrap();
        let h = Handler { diarize: true, ..Default::default() };
        let u = utterances(&v, &h);
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].text.trim(), "Hi there.");
        assert_eq!(u[0].speaker.as_deref(), Some("0"));
        assert_eq!(u[0].end, 0.7);
        assert_eq!(u[1].text.trim(), "Hello.");
        let u = utterances(&v, &Handler::default());
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].text, "Hi there. Hello.");
    }

    #[test]
    fn errors_and_flow() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, RATE);
        let mut h = Handler { previous: Some("ctx".into()), ..Default::default() };
        let first = h.on_audio(&[0; 160]);
        assert!(first[0].to_text().unwrap().contains("previous_text"));
        assert!(!h.on_audio(&[0; 160])[0].to_text().unwrap().contains("previous_text"));
        h.on_text(r#"{"message_type":"partial_transcript","text":"Hel"}"#, &sink).unwrap();
        h.on_end();
        h.on_text(r#"{"message_type":"committed_transcript_with_timestamps","text":"Hello.","words":[{"text":"Hello.","start":0.1,"end":0.5,"type":"word"}]}"#, &sink)
            .unwrap();
        assert!(h.finished());
        let mut finals = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let ProviderEvent::Final(u) = e {
                finals.extend(u);
            }
        }
        assert_eq!(finals[0].text, "Hello.");
        assert!(h.on_text(r#"{"message_type":"auth_error","error":"Invalid API key"}"#, &sink).is_err());
        let mut h = Handler { diarize: true, ..Default::default() };
        h.on_text(r#"{"message_type":"speakers_merged","from_speaker_id":"speaker_2","to_speaker_id":"speaker_1"}"#, &sink).unwrap();
        h.on_text(r#"{"message_type":"speakers_merged","from_speaker_id":"speaker_1","to_speaker_id":"speaker_0"}"#, &sink).unwrap();
        assert_eq!(h.speaker(&serde_json::json!({"speaker_id": "speaker_2"})).as_deref(), Some("0"));
        assert!(h.on_text(r#"{"message_type":"quota_exceeded"}"#, &sink).is_err());
    }

    #[test]
    fn url_has_settings() {
        let mut s = Settings::new();
        crate::providers::fill(&ElevenLabs, &mut s);
        s.insert("keyterms".into(), crate::providers::schema::parse_tags("murmur, Nathan Lee"));
        let u = build_url(&s).to_string();
        assert!(u.contains("model_id=scribe_v3_live"), "{u}");
        assert!(u.contains("diarize=true"));
        assert!(u.contains("keyterms=Nathan+Lee"));
        assert!(u.contains("commit_strategy=vad"));
        s.insert("model".into(), "scribe_v2_realtime".into());
        assert!(!build_url(&s).to_string().contains("diarize"));
    }
}
