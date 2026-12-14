//! Shared WebSocket session loop for streaming providers.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use super::{AudioRx, EventSink, http_error};

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
pub enum Flow {
    Continue,
    Done,
}

pub trait WsHandler: Send {
    /// Messages to send for one chunk of audio.
    fn on_audio(&mut self, pcm: &[i16]) -> Vec<Message>;
    /// Messages to send when audio ends.
    fn on_end(&mut self) -> Vec<Message>;
    fn on_text(&mut self, text: &str, sink: &EventSink) -> Result<Flow>;
    /// After audio ended: true once all results have arrived.
    fn finished(&self) -> bool {
        false
    }
    fn drain_timeout(&self) -> Duration {
        Duration::from_secs(8)
    }
    /// The stream ended without an error. Services that never finalize the
    /// last words can turn their in-progress text into final text here.
    fn on_finish(&mut self, _sink: &EventSink) {}
}

pub async fn connect(url: &str, headers: &[(&'static str, String)]) -> Result<Ws> {
    let mut req = url.into_client_request()?;
    for (k, v) in headers {
        req.headers_mut().insert(*k, HeaderValue::from_str(v)?);
    }
    match tokio::time::timeout(Duration::from_secs(15), connect_async(req)).await {
        Err(_) => bail!("timed out connecting"),
        Ok(Err(tungstenite::Error::Http(resp))) => {
            let status = resp.status().as_u16();
            let mut body = resp.body().as_ref().map(|b| String::from_utf8_lossy(b).to_string()).unwrap_or_default();
            if body.is_empty() {
                for h in ["dg-error", "x-error", "x-amzn-errortype"] {
                    if let Some(v) = resp.headers().get(h).and_then(|v| v.to_str().ok()) {
                        body = v.to_string();
                    }
                }
            }
            bail!("{}", http_error(status, dechunk(&body)))
        }
        Ok(Err(e)) => Err(anyhow!(e)),
        Ok(Ok((ws, _))) => Ok(ws),
    }
}

/// Handshake error bodies can arrive with chunked-transfer framing left in
/// (`8a\r\n{...}\r\n0`); keep the JSON so its message can be read.
fn dechunk(body: &str) -> &str {
    match (body.find('{'), body.rfind('}')) {
        (Some(a), Some(b)) if a > 0 && b > a && serde_json::from_str::<serde_json::Value>(&body[a..=b]).is_ok() => &body[a..=b],
        _ => body.trim(),
    }
}

/// Stream audio and dispatch server messages until audio ends and the
/// handler is finished (or the drain timeout passes).
pub async fn run<H: WsHandler>(ws: Ws, audio: &mut AudioRx, h: &mut H, sink: &EventSink) -> Result<()> {
    let (mut w, mut r) = ws.split();
    let mut closing = false;
    let mut deadline = Instant::now() + Duration::from_secs(86_400 * 365);
    let result = loop {
        tokio::select! {
            chunk = audio.recv(), if !closing => match chunk {
                Some(c) => {
                    sink.count(c.len());
                    for m in h.on_audio(&c) {
                        w.send(m).await?;
                    }
                }
                None => {
                    closing = true;
                    for m in h.on_end() {
                        let _ = w.send(m).await;
                    }
                    deadline = Instant::now() + h.drain_timeout();
                    if h.finished() {
                        break Ok(());
                    }
                }
            },
            msg = r.next() => match msg {
                None => break if closing { Ok(()) } else { Err(anyhow!("connection closed unexpectedly")) },
                Some(Err(e)) => break if closing { Ok(()) } else { Err(anyhow!(e)) },
                Some(Ok(Message::Text(t))) => {
                    match h.on_text(t.as_str(), sink) {
                        Err(e) => break Err(e),
                        Ok(Flow::Done) => break Ok(()),
                        Ok(Flow::Continue) => {}
                    }
                    if closing && h.finished() {
                        break Ok(());
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    if closing {
                        break Ok(());
                    }
                    break Err(match frame {
                        Some(f) if !f.reason.is_empty() => anyhow!("server closed the connection ({}): {}", u16::from(f.code), f.reason),
                        Some(f) => anyhow!("server closed the connection ({})", u16::from(f.code)),
                        None => anyhow!("server closed the connection"),
                    });
                }
                Some(Ok(_)) => {}
            },
            _ = tokio::time::sleep_until(deadline), if closing => break Ok(()),
        }
    };
    let _ = w.send(Message::Close(None)).await;
    if result.is_ok() {
        h.on_finish(sink);
    }
    result
}

/// Read messages until `ready` accepts one, for services that want the
/// client to wait (for a "session created" event, say) before sending
/// audio. `ready` returns an error for a message that means failure.
pub async fn wait_for(ws: &mut Ws, mut ready: impl FnMut(&serde_json::Value) -> Result<bool>) -> Result<serde_json::Value> {
    let fut = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    let v: serde_json::Value = serde_json::from_str(t.as_str())?;
                    if ready(&v)? {
                        return Ok(v);
                    }
                }
                Some(Ok(Message::Close(f))) => match f {
                    Some(f) if !f.reason.is_empty() => bail!("server closed the connection ({}): {}", u16::from(f.code), f.reason),
                    Some(f) => bail!("server closed the connection ({})", u16::from(f.code)),
                    None => bail!("server closed the connection"),
                },
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(anyhow!(e)),
                None => bail!("connection closed"),
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(15), fut).await {
        Ok(r) => r,
        Err(_) => bail!("timed out waiting for the session to start"),
    }
}

pub fn json_msg(v: serde_json::Value) -> Message {
    Message::text(v.to_string())
}

#[cfg(test)]
mod tests {
    /// Network check: TLS + handshake error reporting. `cargo test -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn reports_auth_errors() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let e = super::connect("wss://api.deepgram.com/v1/listen", &[("Authorization", "Token invalid".into())]).await.err().unwrap();
        let msg = e.to_string();
        assert!(msg.starts_with("HTTP 401"), "{msg}");
    }

    /// Network check: every streaming endpoint exists. A fake key must get
    /// an auth error (or, where the key goes in the first message, a session),
    /// never a 404. `cargo test -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn streaming_endpoints_exist() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pcm = "content_type=audio/x-raw;layout=interleaved;rate=16000;format=S16LE;channels=1";
        let cases: Vec<(String, Vec<(&'static str, String)>)> = vec![
            ("wss://api.deepgram.com/v1/listen".into(), vec![("Authorization", "Token x".into())]),
            (
                "wss://api.deepgram.com/v2/listen?model=flux-general-en&encoding=linear16&sample_rate=16000".into(),
                vec![("Authorization", "Token x".into())],
            ),
            ("wss://stt-rt.soniox.com/transcribe-websocket".into(), vec![("Authorization", "Bearer x".into())]),
            (
                "wss://api.elevenlabs.io/v1/speech-to-text/realtime?model_id=scribe_v3_live&audio_format=pcm_16000".into(),
                vec![("xi-api-key", "x".into())],
            ),
            (format!("wss://api.rev.ai/speechtotext/v1/stream?access_token=x&{pcm}"), vec![]),
            ("wss://api.x.ai/v1/stt?model=grok-voice-transcribe-2.0".into(), vec![("Authorization", "Bearer x".into())]),
            (
                "wss://api.mistral.ai/v1/audio/transcriptions/realtime?model=voxtral-mini-transcribe-realtime-3".into(),
                vec![("Authorization", "Bearer x".into())],
            ),
            (
                "wss://api.cartesia.ai/stt/turns/websocket?model=ink-2&encoding=pcm_s16le&sample_rate=16000&cartesia_version=2026-08-14".into(),
                vec![("X-API-Key", "x".into())],
            ),
            ("wss://api.inworld.ai/stt/v1/transcribe:streamBidirectional".into(), vec![("Authorization", "Basic eDp4".into())]),
            ("wss://api.meta.ai/v1/asr/realtime".into(), vec![]),
            ("wss://dashscope-intl.aliyuncs.com/api-ws/v1/inference".into(), vec![("Authorization", "Bearer x".into())]),
            ("wss://api.openai.com/v1/realtime?intent=transcription".into(), vec![("Authorization", "Bearer x".into())]),
        ];
        let mut bad = vec![];
        for (url, headers) in cases {
            let r = super::connect(&url, &headers).await;
            let ok = r.is_ok();
            let msg = match &r {
                Ok(_) => "connected".to_string(),
                Err(e) => format!("{e:#}"),
            };
            println!("{msg:.100}  <- {url:.70}");
            // Services that check the key after connecting: show their reply.
            if let Ok(mut ws) = r {
                use futures::{SinkExt, StreamExt};
                if url.contains("meta.ai") {
                    let hs = serde_json::json!({"authorization": {"accessToken": "Bearer x"}, "audioEncoding": "PCM_16KHZ", "model": "muse-voice-transcribe-1.0", "mode": "DIARIZATION"});
                    let _ = ws.send(super::json_msg(hs)).await;
                }
                if url.contains("inworld") {
                    let _ = ws.send(super::json_msg(serde_json::json!({"transcribeConfig": {"modelId": "inworld/inworld-stt-1"}}))).await;
                }
                if url.contains("soniox") {
                    let _ = ws
                        .send(super::json_msg(
                            serde_json::json!({"model": "stt-rt-v6", "audio_format": "pcm_s16le", "sample_rate": 16000, "num_channels": 1}),
                        ))
                        .await;
                }
                let next = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next()).await;
                println!("    first reply: {:.200}", format!("{next:?}"));
            }
            if !(ok || msg.starts_with("HTTP 40") && !msg.starts_with("HTTP 404")) {
                bad.push(format!("{url}: {msg}"));
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }
}
