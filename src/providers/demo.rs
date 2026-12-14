//! Scripted provider for trying the UI without an API key (`--demo`).

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;

use super::{AudioRx, Diarization, EventSink, Field, Provider, Settings, Utt};

pub struct Demo;

const SCRIPT: &[(&str, &str)] = &[
    ("0", "Okay, let's get started. Thanks everyone for joining the weekly sync."),
    ("1", "Happy to be here. I have a quick update on the transcription app before we dig into the roadmap."),
    ("0", "Sure, go ahead."),
    (
        "1",
        "The streaming pipeline is working end to end. Deepgram, AssemblyAI and Speechmatics all return speaker labels, so the transcript shows who said what.",
    ),
    ("2", "Nice. Does it handle people switching languages in the middle of a sentence?"),
    ("1", "With Nova-3 set to multilingual, yes. You pick that in the settings screen, per provider."),
    ("0", "Great. Let's make sure saving works before the release. Unsaved transcripts should never get lost on quit."),
    ("2", "I'll test that this afternoon and report back."),
];

#[async_trait]
impl Provider for Demo {
    fn id(&self) -> &'static str {
        "demo"
    }

    fn name(&self) -> &'static str {
        "Demo"
    }

    fn env_var(&self) -> Option<&'static str> {
        None
    }

    fn schema(&self, _s: &Settings) -> Vec<Field> {
        vec![]
    }

    fn summary(&self, _s: &Settings) -> String {
        "scripted conversation".into()
    }

    fn diarization(&self, _s: &Settings) -> Diarization {
        Diarization::On
    }

    fn needs_audio(&self) -> bool {
        false
    }

    fn mode(&self) -> super::Mode {
        super::Mode::Local
    }

    async fn test_key(&self, _s: &Settings) -> Result<String> {
        Ok("The demo needs no key".into())
    }

    async fn run(&self, _s: &Settings, audio: &mut AudioRx, sink: &EventSink) -> Result<()> {
        tokio::time::sleep(Duration::from_millis(400)).await;
        sink.connected();
        let began = std::time::Instant::now();
        let now = || began.elapsed().as_secs_f64();
        for (i, (spk, line)) in SCRIPT.iter().cycle().enumerate() {
            let words: Vec<&str> = line.split(' ').collect();
            let start = now();
            for n in 1..=words.len() {
                let wait = tokio::time::sleep(Duration::from_millis(140));
                tokio::select! {
                    _ = wait => {}
                    c = audio.recv() => if c.is_none() { return Ok(()) },
                }
                sink.interim(vec![Utt::new(Some(spk.to_string()), words[..n].join(" "), start, now())]);
            }
            sink.final_(vec![Utt::new(Some(spk.to_string()), *line, start, now())]);
            sink.interim(vec![]);
            let pause = if i % 3 == 2 { 2200 } else { 500 };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(pause)) => {}
                c = audio.recv() => if c.is_none() { return Ok(()) },
            }
        }
        Ok(())
    }
}
