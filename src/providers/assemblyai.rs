use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::schema::{Choice, Field, Kind, get_bool, get_int, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, Diarization, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct AssemblyAi;

const ENV: &str = "ASSEMBLYAI_API_KEY";

#[async_trait]
impl Provider for AssemblyAi {
    fn id(&self) -> &'static str {
        "assemblyai"
    }

    fn name(&self) -> &'static str {
        "AssemblyAI"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(ENV),
            Field::new(
                "speech_model",
                "Model",
                "stt-3-7-realtime is recommended for note taking and speaker labels.",
                Kind::Select {
                    default: "assemblyai-stt-3-7-realtime",
                    options: Choice::list(&[
                        ("assemblyai-stt-3-7-realtime", "STT 3.7 Realtime"),
                        ("assemblyai-stt-3-7-realtime-agent", "STT 3.7 Realtime Agent"),
                        ("universal-3-6-pro", "Universal 3.6 Pro"),
                    ]),
                    custom: true,
                    dynamic: None,
                },
            ),
            Field::new(
                "region",
                "Region",
                "Pin a region for data residency, or let AssemblyAI pick the nearest.",
                Kind::Select {
                    default: "global",
                    options: Choice::list(&[("global", "Nearest (global)"), ("us", "United States"), ("eu", "European Union")]),
                    custom: false,
                    dynamic: None,
                },
            ),
            Field::new("speaker_labels", "Speaker labels", "Detect who is speaking (diarization).", Kind::Bool { default: true }),
        ];
        if get_bool(s, "speaker_labels") {
            f.push(Field::new(
                "max_speakers",
                "Max speakers",
                "Upper limit on the number of speakers. 0 detects it automatically.",
                Kind::Int { default: 0, min: 0, max: 10, step: 1 },
            ));
        }
        f.extend([
            Field::new(
                "language_codes",
                "Languages",
                LANG_HELP,
                Kind::Tags { placeholder: "automatic (e.g. en, zh)" },
            ),
            Field::new(
                "mode",
                "Turn detection",
                "How eagerly a turn is considered finished.",
                Kind::Select {
                    default: "",
                    options: Choice::list(&[
                        ("", "Server default"),
                        ("balanced", "Balanced"),
                        ("max_accuracy", "Max accuracy"),
                        ("min_latency", "Min latency"),
                    ]),
                    custom: false,
                    dynamic: None,
                },
            ),
            Field::new(
                "max_turn_silence",
                "Max turn silence (ms)",
                "Silence that always ends a turn. 0 uses the mode's default.",
                Kind::Int { default: 0, min: 0, max: 10000, step: 160 },
            ),
            Field::new("keyterms", "Key terms", "Words and names to recognize better, comma separated (up to 100).", Kind::Tags {
                placeholder: "e.g. Kubernetes, Nathan",
            }),
            Field::new("prompt", "Context prompt", "Optional context about the conversation (not instructions).", Kind::Text {
                default: "",
                placeholder: "e.g. A weekly engineering standup",
            }),
            Field::new("filter_profanity", "Profanity filter", "Mask profanity in the transcript.", Kind::Bool { default: false }),
        ]);
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let m = get_str(s, "speech_model");
        let m = m.strip_prefix("assemblyai-").unwrap_or(&m).to_string();
        let langs = get_list(s, "language_codes");
        if langs.is_empty() { m } else { format!("{m} · {}", langs.join(",")) }
    }

    fn diarization(&self, s: &Settings) -> Diarization {
        if get_bool(s, "speaker_labels") { Diarization::On } else { Diarization::Off }
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "AssemblyAI")?;
        let resp = http()
            .post("https://token.assemblyai.com/v1/token")
            .header("Authorization", &key)
            .json(&json!({"product": "streaming", "expires_in_seconds": 60}))
            .send()
            .await?;
        if matches!(resp.status().as_u16(), 404 | 405) {
            // Older token endpoint.
            let resp = http()
                .get("https://streaming.assemblyai.com/v3/token?expires_in_seconds=60")
                .header("Authorization", &key)
                .send()
                .await?;
            check(resp).await?;
        } else {
            check(resp).await?;
        }
        Ok("Key works".into())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "AssemblyAI")?;
        let url = build_url(s);
        tracing::info!("assemblyai connect {}", url);
        let ws = ws::connect(url.as_str(), &[("Authorization", key)]).await?;
        sink.connected();
        let mut h = Handler { buf: vec![], done: false };
        ws::run(ws, audio, &mut h, sink).await
    }
}

const LANG_HELP: &str = "Optional. Steers recognition toward these language codes; leave empty for automatic multilingual. \
Supported: en zh yue ja ko es fr de it pt nl ru ro tr ar he fa hi mr ur vi sv no nn da fi et ca gl af xh zu";

fn build_url(s: &Settings) -> url::Url {
    let host = match get_str(s, "region").as_str() {
        "us" => "streaming.us.assemblyai.com",
        "eu" => "streaming.eu.assemblyai.com",
        _ => "streaming.assemblyai.com",
    };
    let mut u = url::Url::parse(&format!("wss://{host}/v3/ws")).unwrap();
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("sample_rate", "16000").append_pair("encoding", "pcm_s16le").append_pair("speech_model", &get_str(s, "speech_model"));
        if get_bool(s, "speaker_labels") {
            q.append_pair("speaker_labels", "true");
            let m = get_int(s, "max_speakers");
            if m > 0 {
                q.append_pair("max_speakers", &m.to_string());
            }
        }
        let langs = get_list(s, "language_codes");
        if !langs.is_empty() {
            q.append_pair("language_codes", &serde_json::to_string(&langs).unwrap());
        }
        let mode = get_str(s, "mode");
        if !mode.is_empty() {
            q.append_pair("mode", &mode);
        }
        let mts = get_int(s, "max_turn_silence");
        if mts > 0 {
            q.append_pair("max_turn_silence", &mts.to_string());
        }
        let terms = get_list(s, "keyterms");
        if !terms.is_empty() {
            q.append_pair("keyterms_prompt", &serde_json::to_string(&terms).unwrap());
        }
        let prompt = get_str(s, "prompt");
        if !prompt.trim().is_empty() {
            q.append_pair("prompt", prompt.trim());
        }
        if get_bool(s, "filter_profanity") {
            q.append_pair("filter_profanity", "true");
        }
    }
    u
}

struct Handler {
    /// Audio is batched to 100 ms frames (the API wants 50-1000 ms).
    buf: Vec<i16>,
    done: bool,
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        self.buf.extend_from_slice(pcm);
        if self.buf.len() >= 1600 {
            let m = Message::binary(pcm_bytes(&self.buf));
            self.buf.clear();
            vec![m]
        } else {
            vec![]
        }
    }

    fn on_end(&mut self) -> Vec<Message> {
        let mut v = vec![];
        if self.buf.len() >= 320 {
            v.push(Message::binary(pcm_bytes(&self.buf)));
        }
        self.buf.clear();
        v.push(json_msg(json!({"type": "Terminate"})));
        v
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn drain_timeout(&self) -> Duration {
        Duration::from_secs(8)
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        match parse(text)? {
            Parsed::Interim(u) => sink.interim(u),
            Parsed::Final(u) => {
                sink.final_(u);
                sink.interim(vec![]);
            }
            Parsed::Terminated => {
                self.done = true;
                return Ok(Flow::Done);
            }
            Parsed::None => {}
        }
        Ok(Flow::Continue)
    }
}

#[derive(Debug, PartialEq)]
enum Parsed {
    Interim(Vec<Utt>),
    Final(Vec<Utt>),
    Terminated,
    None,
}

fn speaker(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !matches!(*s, "UNKNOWN" | "PENDING" | "")).map(String::from)
}

fn parse(text: &str) -> Result<Parsed> {
    let v: Value = serde_json::from_str(text)?;
    match v["type"].as_str() {
        Some("Turn") => {}
        Some("Termination") => return Ok(Parsed::Terminated),
        Some("Error") | Some("error") => {
            let msg = v["error"].as_str().or(v["message"].as_str()).unwrap_or("unknown error");
            bail!("{msg}")
        }
        _ => return Ok(Parsed::None),
    }
    let words = v["words"].as_array().cloned().unwrap_or_default();
    let ms = |x: &Value| x.as_f64().unwrap_or(0.0) / 1000.0;
    let start = words.first().map(|w| ms(&w["start"])).unwrap_or(0.0);
    let end = words.last().map(|w| ms(&w["end"])).unwrap_or(start);
    let spk = speaker(&v["speaker_label"]);
    if v["end_of_turn"].as_bool().unwrap_or(false) {
        let mut t = v["transcript"].as_str().unwrap_or_default().trim().to_string();
        if t.is_empty() {
            t = v["utterance"].as_str().unwrap_or_default().trim().to_string();
        }
        if t.is_empty() {
            return Ok(Parsed::Final(vec![]));
        }
        Ok(Parsed::Final(vec![Utt::new(spk, t, start, end)]))
    } else {
        let t: Vec<&str> = words.iter().filter_map(|w| w["text"].as_str()).collect();
        let t = t.join(" ");
        let t = if t.trim().is_empty() { v["transcript"].as_str().unwrap_or_default().to_string() } else { t };
        if t.trim().is_empty() {
            return Ok(Parsed::Interim(vec![]));
        }
        Ok(Parsed::Interim(vec![Utt::new(spk, t, start, end)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_turns() {
        let partial = r#"{"type":"Turn","turn_order":0,"turn_is_formatted":false,"end_of_turn":false,"transcript":"hello","utterance":"",
          "end_of_turn_confidence":0.0,"words":[{"text":"hello","start":1000,"end":1300,"word_is_final":true},{"text":"wor","start":1300,"end":1500,"word_is_final":false}]}"#;
        let Parsed::Interim(u) = parse(partial).unwrap() else { panic!() };
        assert_eq!(u[0].text, "hello wor");
        assert_eq!(u[0].start, 1.0);
        let fin = r#"{"type":"Turn","turn_order":0,"turn_is_formatted":true,"end_of_turn":true,"transcript":"Hello world.","utterance":"Hello world.",
          "speaker_label":"B","words":[{"text":"Hello","start":1000,"end":1300},{"text":"world.","start":1300,"end":1700}]}"#;
        let Parsed::Final(u) = parse(fin).unwrap() else { panic!() };
        assert_eq!(u[0].text, "Hello world.");
        assert_eq!(u[0].speaker.as_deref(), Some("B"));
        assert_eq!(u[0].end, 1.7);
        assert_eq!(parse(r#"{"type":"Termination"}"#).unwrap(), Parsed::Terminated);
    }

    #[test]
    fn unknown_speaker_is_none() {
        let fin = r#"{"type":"Turn","end_of_turn":true,"transcript":"Yeah.","speaker_label":"UNKNOWN","words":[]}"#;
        let Parsed::Final(u) = parse(fin).unwrap() else { panic!() };
        assert_eq!(u[0].speaker, None);
    }

    #[test]
    fn url_encodes_lists() {
        let mut s = Settings::new();
        super::super::schema::fill_defaults(&AssemblyAi.schema(&s), &mut s);
        s.insert("language_codes".into(), super::super::schema::parse_tags("en, zh"));
        super::super::schema::fill_defaults(&AssemblyAi.schema(&s), &mut s);
        let u = build_url(&s).to_string();
        assert!(u.contains("speaker_labels=true"), "{u}");
        assert!(u.contains("language_codes=%5B%22en%22%2C%22zh%22%5D"), "{u}");
        assert!(!u.contains("max_speakers"));
    }
}
