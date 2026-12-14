use anyhow::{Result, bail};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::languages::SPEECHMATICS;
use super::schema::{Choice, Field, Kind, get_bool, get_float, get_int, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, Diarization, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct Speechmatics;

const ENV: &str = "SPEECHMATICS_API_KEY";

fn is_multi_model(model: &str) -> bool {
    matches!(model, "melia-1" | "oak-1")
}

#[async_trait]
impl Provider for Speechmatics {
    fn id(&self) -> &'static str {
        "speechmatics"
    }

    fn name(&self) -> &'static str {
        "Speechmatics"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let model = get_str(s, "model");
        let mut f = vec![
            Field::secret(ENV),
            Field::new(
                "region",
                "Region",
                "Realtime endpoint. \"Global\" routes to the nearest region.",
                Kind::Select {
                    default: "eu",
                    options: Choice::list(&[("eu", "Europe"), ("us", "United States"), ("au", "Australia"), ("global", "Nearest (global)")]),
                    custom: false,
                    dynamic: None,
                },
            ),
            Field::new(
                "model",
                "Model",
                "Enhanced is the most accurate. Melia and Oak are multilingual models.",
                Kind::Select {
                    default: "enhanced",
                    options: Choice::list(&[
                        ("enhanced", "Enhanced"),
                        ("standard", "Standard"),
                        ("melia-1", "Melia 1 (multilingual)"),
                        ("oak-1", "Oak 1 (multilingual)"),
                    ]),
                    custom: true,
                    dynamic: None,
                },
            ),
        ];
        if is_multi_model(&model) {
            f.push(Field::new(
                "language_hints",
                "Language hints",
                "Optional languages you expect, e.g. en, cmn.",
                Kind::Tags { placeholder: "automatic" },
            ));
        } else {
            f.push(Field::new(
                "language",
                "Language",
                "Language pack. Bilingual packs handle switching between two languages.",
                Kind::Select { default: "en", options: Choice::list(SPEECHMATICS), custom: true, dynamic: None },
            ));
        }
        f.push(Field::new("diarization", "Speaker labels", "Detect who is speaking (diarization).", Kind::Bool { default: true }));
        if get_bool(s, "diarization") {
            f.push(Field::new(
                "max_speakers",
                "Max speakers",
                "Upper limit on the number of speakers. 0 means no limit.",
                Kind::Int { default: 0, min: 0, max: 20, step: 1 },
            ));
            f.push(Field::new(
                "speaker_sensitivity",
                "Speaker sensitivity",
                "Higher values detect more distinct speakers.",
                Kind::Float { default: 0.5, min: 0.0, max: 1.0, step: 0.1 },
            ));
        }
        f.extend([
            Field::new(
                "max_delay",
                "Max delay (s)",
                "How long the engine may wait before finalizing words. Lower is faster, higher is more accurate.",
                Kind::Float { default: 1.0, min: 0.7, max: 4.0, step: 0.1 },
            ),
            Field::new(
                "additional_vocab",
                "Custom vocabulary",
                "Words and names to recognize better, comma separated.",
                Kind::Tags { placeholder: "e.g. Kubernetes, Nathan" },
            ),
            Field::new("enable_entities", "Format entities", "Write numbers, dates and amounts in written form.", Kind::Bool {
                default: true,
            }),
        ]);
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let model = get_str(s, "model");
        if is_multi_model(&model) { format!("{model} · multi") } else { format!("{model} · {}", get_str(s, "language")) }
    }

    fn diarization(&self, s: &Settings) -> Diarization {
        if get_bool(s, "diarization") { Diarization::On } else { Diarization::Off }
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "Speechmatics")?;
        let resp = http().get("https://eu1.asr.api.speechmatics.com/v2/jobs/?limit=1").bearer_auth(&key).send().await?;
        check(resp).await?;
        Ok("Key works".into())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Speechmatics")?;
        let region = get_str(s, "region");
        let region = if region.is_empty() { "eu".to_string() } else { region };
        let url = format!("wss://{region}.rt.speechmatics.com/v2");
        tracing::info!("speechmatics connect {url}");
        let mut ws = ws::connect(&url, &[("Authorization", format!("Bearer {key}"))]).await?;
        ws.send(json_msg(start_message(s))).await?;
        // Wait for RecognitionStarted before streaming audio (it buffers meanwhile).
        let mut delim = " ".to_string();
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(t.as_str())?;
                    match v["message"].as_str() {
                        Some("RecognitionStarted") => {
                            if let Some(d) = v["language_pack_info"]["word_delimiter"].as_str() {
                                delim = d.to_string();
                            }
                            break;
                        }
                        Some("Error") => bail!("{}", v["reason"].as_str().unwrap_or("error starting recognition")),
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(f))) => bail!("server closed: {}", f.map(|f| f.reason.to_string()).unwrap_or_default()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                None => bail!("connection closed"),
            }
        }
        sink.connected();
        let mut h = Handler { delim, diarize: get_bool(s, "diarization"), seq: 0, done: false };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn start_message(s: &Settings) -> Value {
    let model = get_str(s, "model");
    let mut tc = json!({
        "model": model,
        "enable_partials": true,
        "max_delay": get_float(s, "max_delay").clamp(0.7, 4.0),
        "enable_entities": get_bool(s, "enable_entities"),
    });
    if is_multi_model(&model) {
        tc["language"] = "multi".into();
        let hints = get_list(s, "language_hints");
        if !hints.is_empty() {
            tc["language_hints"] = json!(hints);
        }
    } else {
        let lang = get_str(s, "language");
        if let Some(base) = lang.strip_suffix("-bilingual-en") {
            tc["language"] = base.into();
            tc["domain"] = "bilingual-en".into();
        } else {
            tc["language"] = if lang.is_empty() { "en".into() } else { lang.into() };
        }
    }
    if get_bool(s, "diarization") {
        tc["diarization"] = "speaker".into();
        let mut cfg = json!({"speaker_sensitivity": get_float(s, "speaker_sensitivity").clamp(0.0, 1.0)});
        let max = get_int(s, "max_speakers");
        if max >= 2 {
            cfg["max_speakers"] = max.into();
        }
        tc["speaker_diarization_config"] = cfg;
    }
    let vocab = get_list(s, "additional_vocab");
    if !vocab.is_empty() {
        tc["additional_vocab"] = json!(vocab);
    }
    json!({
        "message": "StartRecognition",
        "audio_format": {"type": "raw", "encoding": "pcm_s16le", "sample_rate": 16000},
        "transcription_config": tc,
    })
}

struct Handler {
    delim: String,
    diarize: bool,
    seq: u64,
    done: bool,
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        self.seq += 1;
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        vec![json_msg(json!({"message": "EndOfStream", "last_seq_no": self.seq}))]
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        match v["message"].as_str() {
            Some("AddPartialTranscript") => sink.interim(utterances(&v, &self.delim, self.diarize)),
            Some("AddTranscript") => {
                sink.final_(utterances(&v, &self.delim, self.diarize));
                sink.interim(vec![]);
            }
            Some("EndOfTranscript") => {
                self.done = true;
                return Ok(Flow::Done);
            }
            Some("Warning") => sink.info(format!("Speechmatics: {}", v["reason"].as_str().unwrap_or("warning"))),
            Some("Error") => bail!("{} ({})", v["reason"].as_str().unwrap_or("error"), v["type"].as_str().unwrap_or("")),
            _ => {}
        }
        Ok(Flow::Continue)
    }
}

/// Rebuild text from word/punctuation results, split by speaker.
fn utterances(v: &Value, delim: &str, diarize: bool) -> Vec<Utt> {
    let mut out: Vec<Utt> = vec![];
    let mut glue_next = false;
    for r in v["results"].as_array().into_iter().flatten() {
        let alt = &r["alternatives"][0];
        let content = alt["content"].as_str().unwrap_or_default();
        if content.is_empty() {
            continue;
        }
        let spk = if diarize { alt["speaker"].as_str().filter(|s| *s != "UU").map(String::from) } else { None };
        let start = r["start_time"].as_f64().unwrap_or(0.0);
        let end = r["end_time"].as_f64().unwrap_or(start);
        let is_punct = r["type"].as_str() == Some("punctuation");
        let attaches = r["attaches_to"].as_str().unwrap_or(if is_punct { "previous" } else { "none" });
        let attach_prev = is_punct && matches!(attaches, "previous" | "both");
        match out.last_mut() {
            // Punctuation sticks to the previous run even if its speaker differs.
            Some(u) if u.speaker == spk || attach_prev => {
                if !(attach_prev || glue_next) {
                    u.text.push_str(delim);
                }
                u.text.push_str(content);
                u.end = end.max(u.end);
            }
            _ => out.push(Utt::new(spk, content, start, end)),
        }
        glue_next = is_punct && matches!(attaches, "next" | "both");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilds_text_with_speakers() {
        let v: Value = serde_json::from_str(
            r#"{"message":"AddTranscript","results":[
            {"type":"word","start_time":0.0,"end_time":0.4,"alternatives":[{"content":"Hello","speaker":"S1"}]},
            {"type":"punctuation","start_time":0.4,"end_time":0.4,"attaches_to":"previous","alternatives":[{"content":",","speaker":"S1"}]},
            {"type":"word","start_time":0.5,"end_time":0.9,"alternatives":[{"content":"world","speaker":"S1"}]},
            {"type":"punctuation","start_time":0.9,"end_time":0.9,"attaches_to":"previous","alternatives":[{"content":".","speaker":"S1"}]},
            {"type":"word","start_time":1.2,"end_time":1.5,"alternatives":[{"content":"Hi","speaker":"S2"}]}]}"#,
        )
        .unwrap();
        let u = utterances(&v, " ", true);
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].text, "Hello, world.");
        assert_eq!(u[0].speaker.as_deref(), Some("S1"));
        assert_eq!(u[1].text, "Hi");
        let u = utterances(&v, "", false);
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].text, "Hello,world.Hi");
    }

    #[test]
    fn start_message_shape() {
        let mut s = Settings::new();
        super::super::schema::fill_defaults(&Speechmatics.schema(&s), &mut s);
        super::super::schema::fill_defaults(&Speechmatics.schema(&s), &mut s);
        s.insert("language".into(), "es-bilingual-en".into());
        let m = start_message(&s);
        assert_eq!(m["transcription_config"]["language"], "es");
        assert_eq!(m["transcription_config"]["domain"], "bilingual-en");
        assert_eq!(m["transcription_config"]["diarization"], "speaker");
        assert_eq!(m["audio_format"]["sample_rate"], 16000);
        assert!(m["transcription_config"]["speaker_diarization_config"].get("max_speakers").is_none());
    }
}
