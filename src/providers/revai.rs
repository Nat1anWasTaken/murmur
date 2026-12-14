//! Rev.ai streaming. Everything is set in the URL; results are partial or
//! final hypotheses made of text and punctuation elements.

use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

use super::schema::{Field, get_bool, get_int, get_str};
use super::ws::{self, Flow, WsHandler};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct RevAi;

const ENV: &str = "REVAI_ACCESS_TOKEN";

const LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("cmn", "Chinese (Mandarin)"),
];

fn english(s: &Settings) -> bool {
    matches!(get_str(s, "language").as_str(), "" | "en")
}

#[async_trait]
impl Provider for RevAi {
    fn id(&self) -> &'static str {
        "revai"
    }

    fn name(&self) -> &'static str {
        "Rev.ai"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn speaker_labels_key(&self) -> Option<&'static str> {
        Some("speaker_switch")
    }

    fn diarization(&self, s: &Settings) -> super::Diarization {
        match (english(s), get_bool(s, "speaker_switch")) {
            (false, _) => super::Diarization::Unsupported,
            (true, true) => super::Diarization::On,
            (true, false) => super::Diarization::Off,
        }
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let mut f = vec![
            Field::secret(ENV),
            Field::select("region", "Region", "The EU host needs a separate EU account.", "", &[("", "United States"), ("eu", "European Union")]),
            Field::select("language", "Language", "Streaming takes one language. Most options below are English only.", "en", LANGUAGES),
            Field::toggle(
                "speaker_switch",
                "Speaker labels",
                "Mark each change of speaker (English only). Rev.ai counts changes; it doesn't recognize returning speakers.",
                false,
            ),
        ];
        if english(s) {
            f.extend([
                Field::select(
                    "priority",
                    "Priority",
                    "Trade accuracy for lower latency.",
                    "",
                    &[("", "Default"), ("speed", "Speed"), ("accuracy", "Accuracy")],
                ),
                Field::toggle("remove_disfluencies", "Remove fillers", "Drop \"uh\" and \"um\".", false),
                Field::toggle("filter_profanity", "Profanity filter", "Mask profanity.", false),
            ]);
        }
        f.push(Field::int("max_segment_secs", "Max segment (s)", "Longest stretch before text is finalized. 0 uses the default.", 0, (0, 30, 5)));
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let lang = get_str(s, "language");
        format!("Reverb · {}", if lang.is_empty() { "en" } else { &lang })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "Rev.ai")?;
        let host = if get_str(s, "region") == "eu" { "ec1.api.rev.ai" } else { "api.rev.ai" };
        let resp = http().get(format!("https://{host}/speechtotext/v1/account")).bearer_auth(&key).send().await?;
        let v: Value = check(resp).await?.json().await?;
        Ok(match v["total_balance"].as_f64() {
            Some(b) => format!("Key works ({:.1} hours left)", b / 3600.0),
            None => "Key works".into(),
        })
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Rev.ai")?;
        let ws = ws::connect(build_url(s, &key).as_str(), &[]).await.map_err(explain)?;
        sink.connected();
        let mut h = Handler { speakers: english(s) && get_bool(s, "speaker_switch") };
        ws::run(ws, audio, &mut h, sink).await.map_err(explain)
    }
}

/// Rev.ai reports errors as close codes.
fn explain(e: anyhow::Error) -> anyhow::Error {
    let m = e.to_string();
    let hint = [
        ("4001", "invalid access token"),
        ("4002", "bad request"),
        ("4003", "out of credits"),
        ("4029", "too many concurrent streams"),
        ("4013", "no instance available, try again"),
    ]
    .iter()
    .find(|(c, _)| m.contains(&format!("({c})")))
    .map(|(_, h)| *h);
    match hint {
        Some(h) => e.context(h),
        None => e,
    }
}

fn build_url(s: &Settings, key: &str) -> url::Url {
    let host = if get_str(s, "region") == "eu" { "ec1.api.rev.ai" } else { "api.rev.ai" };
    let mut u = url::Url::parse(&format!("wss://{host}/speechtotext/v1/stream")).unwrap();
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("access_token", key).append_pair("content_type", "audio/x-raw;layout=interleaved;rate=16000;format=S16LE;channels=1");
        let lang = get_str(s, "language");
        if english(s) {
            q.append_pair("transcriber", "machine_v2");
            if get_bool(s, "speaker_switch") {
                q.append_pair("enable_speaker_switch", "true");
            }
            let p = get_str(s, "priority");
            if !p.is_empty() {
                q.append_pair("priority", &p);
            }
            for k in ["remove_disfluencies", "filter_profanity"] {
                if get_bool(s, k) {
                    q.append_pair(k, "true");
                }
            }
        } else {
            q.append_pair("language", &lang);
        }
        let max = get_int(s, "max_segment_secs");
        if max > 0 {
            q.append_pair("max_segment_duration_seconds", &max.clamp(5, 30).to_string());
        }
    }
    u
}

struct Handler {
    speakers: bool,
}

fn parse(v: &Value, speakers: bool) -> Utt {
    let text: String = v["elements"].as_array().into_iter().flatten().filter_map(|e| e["value"].as_str()).collect::<Vec<_>>().join("");
    // Elements of a partial have no spaces between words.
    let text = if v["elements"].as_array().is_some_and(|a| a.iter().all(|e| e["type"] == "text")) {
        v["elements"].as_array().unwrap().iter().filter_map(|e| e["value"].as_str()).collect::<Vec<_>>().join(" ")
    } else {
        text
    };
    let spk = if speakers { v["speaker_id"].as_i64().map(|i| i.to_string()) } else { None };
    let start = v["ts"].as_f64().unwrap_or(0.0);
    Utt::new(spk, text.trim(), start, v["end_ts"].as_f64().unwrap_or(start))
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        // The server sends the last final, then closes.
        vec![Message::text("EOS")]
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        match v["type"].as_str() {
            Some("partial") => sink.interim(vec![parse(&v, false)]),
            Some("final") => {
                sink.final_(vec![parse(&v, self.speakers)]);
                sink.interim(vec![]);
            }
            _ => {}
        }
        Ok(Flow::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_elements() {
        let v: Value = serde_json::from_str(
            r#"{"type":"partial","ts":1.01,"end_ts":2.2,"elements":[{"type":"text","value":"one"},{"type":"text","value":"tooth"}]}"#,
        )
        .unwrap();
        assert_eq!(parse(&v, false).text, "one tooth");
        let v: Value = serde_json::from_str(
            r#"{"type":"final","ts":1.01,"end_ts":3.2,"speaker_id":1000,"elements":[{"type":"text","value":"One","ts":1.04,"end_ts":1.55},{"type":"punct","value":" "},{"type":"text","value":"two"},{"type":"punct","value":"."}]}"#,
        )
        .unwrap();
        let u = parse(&v, true);
        assert_eq!(u.text, "One two.");
        assert_eq!(u.speaker.as_deref(), Some("1000"));
        assert_eq!((u.start, u.end), (1.01, 3.2));
    }

    #[test]
    fn non_english_drops_english_only_options() {
        let mut s = Settings::new();
        crate::providers::fill(&RevAi, &mut s);
        s.insert("filter_profanity".into(), true.into());
        assert!(build_url(&s, "k").to_string().contains("filter_profanity=true"));
        s.insert("language".into(), "ja".into());
        let u = build_url(&s, "k").to_string();
        assert!(u.contains("language=ja"), "{u}");
        assert!(!u.contains("filter_profanity") && !u.contains("transcriber"));
    }

    #[test]
    fn close_codes_get_a_hint() {
        let e = explain(anyhow::anyhow!("server closed the connection (4003)"));
        assert!(format!("{e:#}").starts_with("out of credits"));
    }
}
