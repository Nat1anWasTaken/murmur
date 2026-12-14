use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

use super::languages::{DEEPGRAM_NOVA2, DEEPGRAM_NOVA3, DEEPGRAM_NOVA3_MEDICAL, ENGLISH_ONLY};
use super::schema::{Choice, Field, Kind, get_bool, get_int, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, Diarization, EventSink, Provider, Settings, Utt, api_key, check, group_by_speaker, http, pcm_bytes};

pub struct Deepgram;

const ENV: &str = "DEEPGRAM_API_KEY";

fn languages_for(model: &str) -> &'static [(&'static str, &'static str)] {
    match model {
        m if m.starts_with("nova-3-medical") => DEEPGRAM_NOVA3_MEDICAL,
        m if m.starts_with("nova-3") => DEEPGRAM_NOVA3,
        "nova-2" | "nova-2-general" => DEEPGRAM_NOVA2,
        m if m.starts_with("nova-2-") => ENGLISH_ONLY,
        _ => DEEPGRAM_NOVA3,
    }
}

fn is_nova3(model: &str) -> bool {
    model.starts_with("nova-3")
}

#[async_trait]
impl Provider for Deepgram {
    fn id(&self) -> &'static str {
        "deepgram"
    }

    fn name(&self) -> &'static str {
        "Deepgram"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let model = get_str(s, "model");
        let model = if model.is_empty() { "nova-3".to_string() } else { model };
        let mut f = vec![
            Field::secret(ENV),
            Field::new(
                "model",
                "Model",
                "Nova-3 is the most accurate. The nova-2 domain variants are English only.",
                Kind::Select {
                    default: "nova-3",
                    options: Choice::list(&[
                        ("nova-3", "Nova-3 (general)"),
                        ("nova-3-medical", "Nova-3 Medical"),
                        ("nova-2", "Nova-2 (general)"),
                        ("nova-2-meeting", "Nova-2 Meeting"),
                        ("nova-2-phonecall", "Nova-2 Phone call"),
                        ("nova-2-finance", "Nova-2 Finance"),
                        ("nova-2-conversationalai", "Nova-2 Conversational AI"),
                        ("nova-2-video", "Nova-2 Video"),
                        ("nova-2-medical", "Nova-2 Medical"),
                    ]),
                    custom: true,
                    dynamic: None,
                },
            ),
            Field::new(
                "language",
                "Language",
                "\"Multilingual\" follows speakers who switch languages mid-sentence.",
                Kind::Select {
                    default: if is_nova3(&model) { "multi" } else { "en" },
                    options: Choice::list(languages_for(&model)),
                    custom: true,
                    dynamic: None,
                },
            ),
        ];
        if is_nova3(&model) && get_str(s, "language") == "multi" {
            f.push(Field::new(
                "language_hints",
                "Language hints",
                "Optional. Languages you expect, to improve multilingual accuracy, e.g. en, zh-TW.",
                Kind::Tags { placeholder: "e.g. en, ja" },
            ));
        }
        f.extend([
            Field::new("diarize", "Speaker labels", "Detect who is speaking (diarization).", Kind::Bool { default: true }),
            Field::new("smart_format", "Smart format", "Format numbers, dates, currency and more for readability.", Kind::Bool { default: true }),
            Field::new("punctuate", "Punctuation", "Add punctuation and capitalization.", Kind::Bool { default: true }),
            Field::new("filler_words", "Filler words", "Keep \"uh\" and \"um\" in the transcript.", Kind::Bool { default: false }),
            Field::new("profanity_filter", "Profanity filter", "Replace profanity with asterisks.", Kind::Bool { default: false }),
            Field::new(
                "endpointing",
                "Endpointing (ms)",
                "Silence that ends a phrase. Lower is snappier, higher keeps sentences together.",
                Kind::Int { default: 300, min: 10, max: 5000, step: 50 },
            ),
            Field::new(
                "utterance_end_ms",
                "Utterance end (ms)",
                "Gap between words that marks the end of an utterance. 0 turns it off; otherwise 1000-5000.",
                Kind::Int { default: 1000, min: 0, max: 5000, step: 500 },
            ),
        ]);
        if is_nova3(&model) {
            f.push(Field::new(
                "keyterms",
                "Key terms",
                "Words and names to recognize better (Nova-3), comma separated.",
                Kind::Tags { placeholder: "e.g. Kubernetes, Nathan" },
            ));
        } else {
            f.push(Field::new(
                "keywords",
                "Keywords",
                "Words to boost (Nova-2). Optionally add an intensifier: word:2",
                Kind::Tags { placeholder: "e.g. Kubernetes:2" },
            ));
        }
        f
    }

    fn normalize(&self, s: &mut Settings) {
        let model = get_str(s, "model");
        let lang = get_str(s, "language");
        let table = languages_for(&model);
        // A built-in code that the new model doesn't support: pick its default.
        let known_elsewhere = [DEEPGRAM_NOVA3, DEEPGRAM_NOVA2].iter().any(|t| t.iter().any(|(c, _)| *c == lang));
        if known_elsewhere && !table.iter().any(|(c, _)| *c == lang) {
            let d = if is_nova3(&model) { "multi" } else { "en" };
            s.insert("language".into(), d.into());
        }
    }

    fn summary(&self, s: &Settings) -> String {
        let model = get_str(s, "model");
        format!("{} · {}", model, get_str(s, "language"))
    }

    fn diarization(&self, s: &Settings) -> Diarization {
        if get_bool(s, "diarize") { Diarization::On } else { Diarization::Off }
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "Deepgram")?;
        let resp = http().get("https://api.deepgram.com/v1/projects").header("Authorization", format!("Token {key}")).send().await?;
        let v: Value = check(resp).await?.json().await?;
        let n = v["projects"].as_array().map(|a| a.len()).unwrap_or(0);
        Ok(format!("Key works ({n} project{})", if n == 1 { "" } else { "s" }))
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Deepgram")?;
        let url = build_url(s);
        tracing::info!("deepgram connect {}", url);
        let ws = ws::connect(url.as_str(), &[("Authorization", format!("Token {key}"))]).await?;
        sink.connected();
        let mut h = Handler { diarize: get_bool(s, "diarize") };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn build_url(s: &Settings) -> url::Url {
    let model = get_str(s, "model");
    let mut u = url::Url::parse("wss://api.deepgram.com/v1/listen").unwrap();
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("model", &model)
            .append_pair("encoding", "linear16")
            .append_pair("sample_rate", "16000")
            .append_pair("channels", "1")
            .append_pair("interim_results", "true");
        let lang = get_str(s, "language");
        if !lang.is_empty() {
            q.append_pair("language", &lang);
        }
        if is_nova3(&model) && lang == "multi" {
            for h in get_list(s, "language_hints") {
                q.append_pair("language_hint", &h);
            }
        }
        for key in ["diarize", "smart_format", "punctuate", "filler_words", "profanity_filter"] {
            if get_bool(s, key) {
                q.append_pair(key, "true");
            }
        }
        q.append_pair("endpointing", &get_int(s, "endpointing").clamp(10, 5000).to_string());
        let ue = get_int(s, "utterance_end_ms");
        if ue > 0 {
            q.append_pair("utterance_end_ms", &ue.clamp(1000, 5000).to_string());
        }
        if is_nova3(&model) {
            for k in get_list(s, "keyterms") {
                q.append_pair("keyterm", &k);
            }
        } else {
            for k in get_list(s, "keywords") {
                q.append_pair("keywords", &k);
            }
        }
    }
    u
}

struct Handler {
    diarize: bool,
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        vec![json_msg(serde_json::json!({"type": "CloseStream"}))]
    }

    fn drain_timeout(&self) -> Duration {
        Duration::from_secs(6)
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        match parse(text, self.diarize)? {
            Parsed::Interim(u) => sink.interim(u),
            Parsed::Final(u) => {
                sink.final_(u);
                sink.interim(vec![]);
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
    None,
}

fn parse(text: &str, diarize: bool) -> Result<Parsed> {
    let v: Value = serde_json::from_str(text)?;
    match v["type"].as_str() {
        Some("Results") => {}
        Some("Error") => bail!("{}", v["description"].as_str().unwrap_or("unknown error")),
        _ => return Ok(Parsed::None),
    }
    let alt = &v["channel"]["alternatives"][0];
    let transcript = alt["transcript"].as_str().unwrap_or_default().trim().to_string();
    let start = v["start"].as_f64().unwrap_or(0.0);
    let dur = v["duration"].as_f64().unwrap_or(0.0);
    let is_final = v["is_final"].as_bool().unwrap_or(false);
    let utts = if transcript.is_empty() {
        vec![]
    } else {
        let words: Vec<(Option<String>, String, f64, f64)> = alt["words"]
            .as_array()
            .map(|w| {
                w.iter()
                    .map(|w| {
                        let spk = if diarize { w["speaker"].as_i64().map(|s| s.to_string()) } else { None };
                        let word = w["punctuated_word"].as_str().or(w["word"].as_str()).unwrap_or_default().to_string();
                        (spk, word, w["start"].as_f64().unwrap_or(start), w["end"].as_f64().unwrap_or(start + dur))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let groups = group_by_speaker(words, " ");
        if groups.len() <= 1 {
            // Single speaker: the transcript field keeps the provider's own spacing.
            let spk = groups.first().and_then(|g| g.speaker.clone());
            vec![Utt::new(spk, transcript, start, start + dur)]
        } else {
            groups
        }
    };
    Ok(if is_final { Parsed::Final(utts) } else { Parsed::Interim(utts) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULT: &str = r#"{"type":"Results","channel_index":[0,1],"duration":2.0,"start":1.0,"is_final":true,"speech_final":true,
      "channel":{"alternatives":[{"transcript":"Hello there. Hi!","confidence":0.9,"words":[
        {"word":"hello","punctuated_word":"Hello","start":1.0,"end":1.3,"speaker":0},
        {"word":"there","punctuated_word":"there.","start":1.3,"end":1.6,"speaker":0},
        {"word":"hi","punctuated_word":"Hi!","start":2.2,"end":2.6,"speaker":1}]}]}}"#;

    #[test]
    fn parses_diarized_final() {
        let Parsed::Final(u) = parse(RESULT, true).unwrap() else { panic!() };
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].text, "Hello there.");
        assert_eq!(u[0].speaker.as_deref(), Some("0"));
        assert_eq!(u[1].text, "Hi!");
        assert_eq!(u[1].start, 2.2);
    }

    #[test]
    fn parses_without_diarization() {
        let Parsed::Final(u) = parse(RESULT, false).unwrap() else { panic!() };
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].text, "Hello there. Hi!");
        assert_eq!(u[0].speaker, None);
    }

    #[test]
    fn interim_and_empty() {
        let t = RESULT.replace("\"is_final\":true", "\"is_final\":false");
        assert!(matches!(parse(&t, true).unwrap(), Parsed::Interim(_)));
        let empty = r#"{"type":"Results","start":0,"duration":1,"is_final":true,"channel":{"alternatives":[{"transcript":"","words":[]}]}}"#;
        assert_eq!(parse(empty, true).unwrap(), Parsed::Final(vec![]));
        assert_eq!(parse(r#"{"type":"Metadata"}"#, true).unwrap(), Parsed::None);
    }

    #[test]
    fn url_has_settings() {
        let mut s = Settings::new();
        super::super::schema::fill_defaults(&Deepgram.schema(&s), &mut s);
        s.insert("keyterms".into(), super::super::schema::parse_tags("Kubernetes, Nathan Lee"));
        let u = build_url(&s).to_string();
        assert!(u.contains("model=nova-3"), "{u}");
        assert!(u.contains("language=multi"));
        assert!(u.contains("diarize=true"));
        assert!(u.contains("keyterm=Nathan+Lee"));
        assert!(!u.contains("filler_words"));
    }

    #[test]
    fn normalize_resets_unsupported_language() {
        let mut s = Settings::new();
        s.insert("model".into(), "nova-2-meeting".into());
        s.insert("language".into(), "ja".into());
        Deepgram.normalize(&mut s);
        assert_eq!(get_str(&s, "language"), "en");
    }
}
