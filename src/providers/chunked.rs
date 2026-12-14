//! Shared session loop for providers without streaming recognition.
//!
//! Speech is cut at pauses on this device ([`Chunker`]) and each utterance is
//! sent to the provider's batch endpoint as its own request. Requests run
//! concurrently, but results are shown in the order the speech happened.
//! A provider only implements [`Transcribe`] for one clip and adds
//! [`fields`] to its schema for the pause settings.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;

use super::schema::{Field, get_float, get_int};
use super::vad::{Chunker, Segment, wav};
use super::{AudioRx, EventSink, Settings, Utt, http_error};

/// Sample rate of the clips sent to batch endpoints.
pub const RATE: u32 = 16_000;

/// Why a clip couldn't be transcribed.
#[derive(Debug)]
pub enum ReqError {
    /// The request itself is wrong (bad key, unknown model): stop recording.
    Fatal(String),
    /// This clip failed (network, rate limit, server error): report and go on.
    Retryable(String),
}

impl ReqError {
    /// Classify a non-2xx response.
    pub fn status(status: u16, body: &str) -> Self {
        let msg = http_error(status, body);
        // 408 and 429 are about timing, not the request.
        if matches!(status, 400..=404 | 422) { ReqError::Fatal(msg) } else { ReqError::Retryable(msg) }
    }

    pub fn net(e: impl std::fmt::Display) -> Self {
        ReqError::Retryable(e.to_string())
    }
}

/// One utterance, ready to upload.
pub struct Clip {
    pub samples: Vec<i16>,
    pub rate: u32,
}

impl Clip {
    /// The clip as a WAV file, which every batch API accepts.
    pub fn wav(&self) -> Vec<u8> {
        wav(&self.samples, self.rate)
    }
}

#[async_trait]
pub trait Transcribe: Send + Sync + 'static {
    /// Transcribe one clip and return its text.
    async fn transcribe(&self, clip: Clip) -> Result<String, ReqError>;
}

/// Send a request and return its JSON body, classifying failures.
pub async fn send_json(req: reqwest::RequestBuilder) -> Result<Value, ReqError> {
    let resp = req.send().await.map_err(ReqError::net)?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(ReqError::net)?;
    if !(200..300).contains(&status) {
        return Err(ReqError::status(status, &text));
    }
    serde_json::from_str(&text).map_err(|e| ReqError::Retryable(format!("unexpected response: {e}")))
}

/// The pause settings every chunked provider shows.
pub fn fields() -> Vec<Field> {
    vec![
        Field::int("threshold_db", "Speech threshold (dB)", "Audio louder than this counts as speech. Raise it in noisy rooms.", -45, (-70, -10, 5)),
        Field::int("silence_ms", "Pause to split (ms)", "A pause this long ends an utterance and sends it for transcription.", 700, (200, 3000, 100)),
        Field::float("max_secs", "Max chunk (s)", "Long speech without pauses is sent in pieces of at most this length.", 15.0, (3.0, 60.0, 1.0)),
    ]
}

pub fn chunker(s: &Settings) -> Chunker {
    Chunker::new(RATE, get_int(s, "threshold_db") as f64, get_int(s, "silence_ms").max(200) as u64, get_float(s, "max_secs"))
}

/// Cut audio at pauses and transcribe each piece until `audio` closes.
pub async fn run(name: &str, s: &Settings, audio: &mut AudioRx, sink: &EventSink, t: Arc<dyn Transcribe>) -> Result<()> {
    let mut chunker = chunker(s);
    sink.connected();

    type Done = (u64, f64, f64, Result<String, ReqError>);
    let (res_tx, mut res_rx) = mpsc::unbounded_channel::<Done>();
    let mut next_seq = 0u64;
    let mut next_emit = 0u64;
    let mut done: BTreeMap<u64, (f64, f64, Result<String, ReqError>)> = BTreeMap::new();
    let mut inflight = 0usize;
    let mut audio_done = false;
    let mut listening = false;

    let mut send = |seg: Segment, inflight: &mut usize| {
        let seq = next_seq;
        next_seq += 1;
        *inflight += 1;
        let (t, tx) = (t.clone(), res_tx.clone());
        tokio::spawn(async move {
            let r = t.transcribe(Clip { samples: seg.samples, rate: RATE }).await;
            let _ = tx.send((seq, seg.start, seg.end, r));
        });
    };

    loop {
        tokio::select! {
            chunk = audio.recv(), if !audio_done => match chunk {
                Some(c) => {
                    sink.count(c.len());
                    if let Some(seg) = chunker.push(&c) {
                        send(seg, &mut inflight);
                    }
                }
                None => {
                    audio_done = true;
                    if let Some(seg) = chunker.flush() {
                        send(seg, &mut inflight);
                    }
                }
            },
            Some((seq, start, end, r)) = res_rx.recv() => {
                inflight -= 1;
                done.insert(seq, (start, end, r));
                while let Some((start, end, r)) = done.remove(&next_emit) {
                    next_emit += 1;
                    match r {
                        Ok(t) => sink.final_(vec![Utt::new(None, t.trim(), start, end)]),
                        Err(ReqError::Fatal(e)) => bail!("{e}"),
                        Err(ReqError::Retryable(e)) => sink.error(format!("{name}: {e}")),
                    }
                }
            },
        }
        let now_listening = chunker.in_speech() || inflight > 0;
        if now_listening != listening || inflight > 0 {
            listening = now_listening;
            let secs = sink.stream_secs();
            let label = if inflight > 0 { "transcribing…" } else { "listening…" };
            sink.interim(if listening { vec![Utt::new(None, label, secs, secs)] } else { vec![] });
        }
        if audio_done && inflight == 0 {
            break;
        }
    }
    sink.interim(vec![]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderEvent;

    struct Echo;

    #[async_trait]
    impl Transcribe for Echo {
        async fn transcribe(&self, clip: Clip) -> Result<String, ReqError> {
            // Later clips finish first, to check that output stays in order.
            let ms = if (clip.samples.len() as f64 / clip.rate as f64) > 1.0 { 5 } else { 40 };
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            Ok(format!("{:.0}", (clip.samples.len() as f64 / clip.rate as f64)))
        }
    }

    fn tone(n: usize) -> Vec<i16> {
        (0..n).map(|i| ((i as f64 * 0.1).sin() * 8000.0) as i16).collect()
    }

    #[tokio::test]
    async fn emits_in_speech_order() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = EventSink::new(tx, 1, 0.0, RATE);
        let (atx, mut arx) = mpsc::channel(256);
        let mut s = Settings::new();
        super::super::schema::fill_defaults(&fields(), &mut s);
        // 0.5 s of speech, a pause, then 2 s of speech, a pause.
        for _ in 0..10 {
            atx.send(tone(800)).await.unwrap();
        }
        for _ in 0..20 {
            atx.send(vec![0; 800]).await.unwrap();
        }
        for _ in 0..40 {
            atx.send(tone(800)).await.unwrap();
        }
        for _ in 0..20 {
            atx.send(vec![0; 800]).await.unwrap();
        }
        drop(atx);
        run("Echo", &s, &mut arx, &sink, Arc::new(Echo)).await.unwrap();
        let mut finals = vec![];
        while let Ok((_, e)) = rx.try_recv() {
            if let ProviderEvent::Final(u) = e {
                finals.extend(u.into_iter().map(|u| u.text));
            }
        }
        assert_eq!(finals, vec!["1", "2"]);
    }

    #[test]
    fn classifies_errors() {
        assert!(matches!(ReqError::status(401, ""), ReqError::Fatal(_)));
        assert!(matches!(ReqError::status(429, ""), ReqError::Retryable(_)));
        assert!(matches!(ReqError::status(503, ""), ReqError::Retryable(_)));
    }
}
