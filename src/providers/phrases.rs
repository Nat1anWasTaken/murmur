//! For services that send final text in small pieces (word parts with
//! their own leading spaces) rather than whole utterances. Pieces are held
//! until a sentence ends or the speaker changes, so the transcript gets
//! whole phrases instead of fragments that it would join with spaces.

use super::{EventSink, Utt};

#[derive(Default)]
pub struct Phrases {
    pending: Vec<Utt>,
}

/// Whether `text` ends a sentence, so what's held can be shown as final.
pub fn ends_sentence(text: &str) -> bool {
    text.trim_end().ends_with(['.', '?', '!', '。', '？', '！', '…'])
}

/// Append a piece to the last run if the speaker matches, else start a run.
pub fn append(out: &mut Vec<Utt>, speaker: Option<String>, text: &str, start: f64, end: f64) {
    match out.last_mut() {
        Some(u) if u.speaker == speaker => {
            u.text.push_str(text);
            u.end = end.max(u.end);
        }
        _ => out.push(Utt::new(speaker, text, start, end)),
    }
}

impl Phrases {
    /// Add a final piece; sends a phrase once it's complete.
    pub fn push(&mut self, sink: &EventSink, speaker: Option<String>, text: &str, start: f64, end: f64) {
        if self.pending.last().is_some_and(|u| u.speaker != speaker) {
            self.flush(sink);
        }
        append(&mut self.pending, speaker, text, start, end);
        if ends_sentence(text) {
            self.flush(sink);
        }
    }

    /// Send whatever is held as final text.
    pub fn flush(&mut self, sink: &EventSink) {
        if !self.pending.is_empty() {
            sink.final_(std::mem::take(&mut self.pending));
        }
    }

    /// Held text, followed by `interim` pieces, for the in-progress line.
    pub fn with(&self, interim: Vec<Utt>) -> Vec<Utt> {
        let mut shown = self.pending.clone();
        for u in interim {
            append(&mut shown, u.speaker, &u.text, u.start, u.end);
        }
        shown
    }
}
