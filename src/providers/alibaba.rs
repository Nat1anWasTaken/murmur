//! Alibaba Cloud Model Studio (DashScope) real-time recognition, on the
//! task protocol shared by Qwen-Audio streaming, Fun-ASR and Paraformer:
//! `run-task`, binary audio, `result-generated` sentences, `finish-task`.

use std::hash::{BuildHasher, Hasher};

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::schema::{Field, get_int, get_list, get_str};
use super::ws::{self, Flow, WsHandler, json_msg};
use super::{AudioRx, EventSink, Provider, Settings, Utt, api_key, check, http, pcm_bytes};

pub struct Alibaba;

const ENV: &str = "DASHSCOPE_API_KEY";

fn host(s: &Settings) -> String {
    let h = get_str(s, "host");
    let h = h.trim().trim_start_matches("https://").trim_start_matches("wss://").trim_end_matches('/');
    if h.is_empty() { "dashscope-intl.aliyuncs.com".into() } else { h.split('/').next().unwrap_or(h).to_string() }
}

fn is_qwen_31(model: &str) -> bool {
    model.starts_with("qwen-audio-3.1")
}

fn takes_context(model: &str) -> bool {
    model.starts_with("fun-asr") || model.starts_with("qwen-audio")
}

/// A task id; it only has to be unique per connection.
fn task_id() -> String {
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

#[async_trait]
impl Provider for Alibaba {
    fn id(&self) -> &'static str {
        "alibaba"
    }

    fn name(&self) -> &'static str {
        "Alibaba Cloud"
    }

    fn env_var(&self) -> Option<&'static str> {
        Some(ENV)
    }

    fn schema(&self, s: &Settings) -> Vec<Field> {
        let model = get_str(s, "model");
        let mut f = vec![
            Field::secret(ENV),
            Field::select(
                "host",
                "Region",
                "Keys only work in their own region. You can also enter a workspace host, e.g. <id>.ap-southeast-1.maas.aliyuncs.com.",
                "dashscope-intl.aliyuncs.com",
                &[
                    ("dashscope-intl.aliyuncs.com", "Singapore (international)"),
                    ("dashscope.aliyuncs.com", "China (Beijing)"),
                    ("cn-hongkong.dashscope.aliyuncs.com", "China (Hong Kong)"),
                ],
            )
            .custom(),
            Field::select(
                "model",
                "Model",
                "Qwen-Audio 3.1 streaming is recommended for live transcription. Paraformer is only in Beijing. None label speakers.",
                "qwen-audio-3.1-asr-flash-streaming",
                &[
                    ("qwen-audio-3.1-asr-flash-streaming", "Qwen-Audio 3.1 ASR Flash (streaming)"),
                    ("qwen-audio-3.0-asr-flash-streaming", "Qwen-Audio 3.0 ASR Flash (streaming)"),
                    ("fun-asr-realtime", "Fun-ASR Realtime"),
                    ("paraformer-realtime-v2", "Paraformer Realtime v2 (Beijing)"),
                ],
            )
            .custom(),
            Field::tags(
                "language_hints",
                "Languages",
                "Languages you expect, e.g. zh, en. Empty detects them. Fun-ASR uses the first one.",
                "automatic (e.g. zh, en)",
            ),
            Field::int("max_sentence_silence", "Pause to split (ms)", "Silence that ends a sentence and makes it final.", 800, (200, 6000, 100)),
        ];
        if is_qwen_31(&model) {
            f.push(Field::tags("vocabulary", "Key terms", "Words and names to recognize better, comma separated.", "e.g. Kubernetes, 陳小明"));
        }
        if takes_context(&model) {
            f.push(Field::text(
                "context",
                "Context",
                "Optional text about the conversation or a word list (up to 400 characters).",
                "",
                "e.g. 每週工程例會",
            ));
        }
        f
    }

    fn summary(&self, s: &Settings) -> String {
        let hints = get_list(s, "language_hints");
        format!("{} · {}", get_str(s, "model"), if hints.is_empty() { "auto".into() } else { hints.join(",") })
    }

    async fn test_key(&self, s: &Settings) -> Result<String> {
        let key = api_key(s, ENV, "Alibaba Cloud")?;
        let url = format!("https://{}/api/v1/models?page_size=1", host(s));
        check(http().get(url).bearer_auth(&key).send().await?).await?;
        Ok("Key works".into())
    }

    async fn run(&self, s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        let key = api_key(s, ENV, "Alibaba Cloud")?;
        let url = format!("wss://{}/api-ws/v1/inference", host(s));
        let mut ws = ws::connect(&url, &[("Authorization", format!("Bearer {key}"))]).await?;
        let task = task_id();
        use futures::SinkExt;
        ws.send(json_msg(run_task(s, &task))).await?;
        ws::wait_for(&mut ws, |v| match v["header"]["event"].as_str() {
            Some("task-started") => Ok(true),
            Some("task-failed") => bail!("{}", failure(v)),
            _ => Ok(false),
        })
        .await?;
        sink.connected();
        let mut h = Handler { task, done: false };
        ws::run(ws, audio, &mut h, sink).await
    }
}

fn failure(v: &Value) -> String {
    let h = &v["header"];
    format!("{} ({})", h["error_message"].as_str().unwrap_or("task failed"), h["error_code"].as_str().unwrap_or(""))
}

fn run_task(s: &Settings, task: &str) -> Value {
    let model = get_str(s, "model");
    let mut p = json!({
        "format": "pcm",
        "sample_rate": 16000,
        "max_sentence_silence": get_int(s, "max_sentence_silence").clamp(200, 6000),
    });
    let hints = get_list(s, "language_hints");
    if !hints.is_empty() {
        p["language_hints"] = json!(hints);
    }
    let vocab = get_list(s, "vocabulary");
    if is_qwen_31(&model) && !vocab.is_empty() {
        p["vocabulary"] = vocab.iter().map(|t| (t.clone(), json!(4))).collect::<serde_json::Map<_, _>>().into();
    }
    let mut input = json!({});
    let context: String = get_str(s, "context").trim().chars().take(400).collect();
    if takes_context(&model) && !context.is_empty() {
        input["context"] = json!([{"role": "user", "content": [{"type": "input_text", "text": context}]}]);
    }
    json!({
        "header": {"action": "run-task", "task_id": task, "streaming": "duplex"},
        "payload": {"task_group": "audio", "task": "asr", "function": "recognition", "model": model, "parameters": p, "input": input},
    })
}

struct Handler {
    task: String,
    done: bool,
}

fn sentence(v: &Value, now: f64) -> Utt {
    let start = v["begin_time"].as_f64().map(|t| t / 1000.0).unwrap_or(now);
    let end = v["end_time"].as_f64().map(|t| t / 1000.0).unwrap_or(now.max(start));
    Utt::new(None, v["text"].as_str().unwrap_or_default().trim(), start, end)
}

impl WsHandler for Handler {
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message> {
        vec![Message::binary(pcm_bytes(pcm))]
    }

    fn on_end(&mut self) -> Vec<Message> {
        vec![json_msg(json!({"header": {"action": "finish-task", "task_id": self.task, "streaming": "duplex"}, "payload": {"input": {}}}))]
    }

    fn finished(&self) -> bool {
        self.done
    }

    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow> {
        let v: Value = serde_json::from_str(text)?;
        match v["header"]["event"].as_str().unwrap_or_default() {
            "result-generated" => {
                let out = &v["payload"]["output"];
                let s = &out["sentence"];
                if s["heartbeat"].as_bool().unwrap_or(false) || s.is_null() {
                    return Ok(Flow::Continue);
                }
                let now = sink.stream_secs();
                let u = sentence(s, now);
                // Qwen-Audio also sends the start of the next sentence.
                let stash = &out["stash"];
                let stash = stash["text"].as_str().filter(|t| !t.trim().is_empty()).map(|_| sentence(stash, now));
                if s["sentence_end"].as_bool().unwrap_or(false) {
                    sink.final_(vec![u]);
                    sink.interim(stash.into_iter().collect());
                } else {
                    sink.interim(std::iter::once(u).chain(stash).filter(|u| !u.text.is_empty()).collect());
                }
            }
            "task-finished" => {
                sink.interim(vec![]);
                self.done = true;
                return Ok(Flow::Done);
            }
            "task-failed" => bail!("{}", failure(&v)),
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
    fn sentences() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, 16_000);
        let mut h = Handler { task: "t".into(), done: false };
        h.on_text(r#"{"header":{"event":"result-generated"},"payload":{"output":{"sentence":{"begin_time":170,"end_time":null,"text":"OK, got","sentence_end":false}}}}"#, &sink)
            .unwrap();
        h.on_text(
            r#"{"header":{"task_id":"t","event":"result-generated","attributes":{}},"payload":{"output":{"sentence":{"begin_time":170,"end_time":920,"text":"OK, got it.","heartbeat":false,"sentence_end":true,"sentence_id":1}},"usage":{"duration":3}}}"#,
            &sink,
        )
        .unwrap();
        h.on_text(r#"{"header":{"event":"result-generated"},"payload":{"output":{"sentence":{"heartbeat":true}}}}"#, &sink).unwrap();
        assert!(matches!(h.on_text(r#"{"header":{"event":"task-finished"},"payload":{}}"#, &sink).unwrap(), Flow::Done));
        let mut finals = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let ProviderEvent::Final(u) = e {
                finals.extend(u);
            }
        }
        assert_eq!(finals.len(), 1);
        assert_eq!((finals[0].text.as_str(), finals[0].start, finals[0].end), ("OK, got it.", 0.17, 0.92));
        let e = h.on_text(
            r#"{"header":{"event":"task-failed","error_code":"CLIENT_ERROR","error_message":"request timeout after 23 seconds."},"payload":{}}"#,
            &sink,
        );
        assert!(e.unwrap_err().to_string().contains("timeout"));
    }

    #[test]
    fn run_task_shape() {
        let mut s = Settings::new();
        crate::providers::fill(&Alibaba, &mut s);
        s.insert("vocabulary".into(), crate::providers::schema::parse_tags("Kubernetes"));
        s.insert("context".into(), "standup".into());
        let m = run_task(&s, "abc");
        assert_eq!(m["header"]["action"], "run-task");
        assert_eq!(m["payload"]["model"], "qwen-audio-3.1-asr-flash-streaming");
        assert_eq!(m["payload"]["parameters"]["vocabulary"]["Kubernetes"], 4);
        assert_eq!(m["payload"]["input"]["context"][0]["content"][0]["text"], "standup");
        assert_eq!(host(&s), "dashscope-intl.aliyuncs.com");
        s.insert("host".into(), "https://abc.ap-southeast-1.maas.aliyuncs.com/api/v1".into());
        assert_eq!(host(&s), "abc.ap-southeast-1.maas.aliyuncs.com");
        assert_ne!(task_id(), task_id());
    }
}
