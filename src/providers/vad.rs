//! Energy-based voice activity detection that cuts audio into utterances.
//! Used by providers without streaming recognition (OpenRouter) and for
//! client-side commits (OpenAI models without server VAD).

use std::collections::VecDeque;

pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub samples: Vec<i16>,
}

pub struct Chunker {
    rate: usize,
    threshold_db: f64,
    silence_samples: usize,
    max_samples: usize,
    min_speech_samples: usize,
    preroll: VecDeque<i16>,
    preroll_samples: usize,
    buf: Vec<i16>,
    in_speech: bool,
    silence_run: usize,
    speech_run: usize,
    seg_start: u64,
    total: u64,
}

pub fn rms_db(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return -100.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum();
    let rms = (sum / samples.len() as f64).sqrt();
    20.0 * rms.max(1e-9).log10()
}

impl Chunker {
    pub fn new(rate: u32, threshold_db: f64, silence_ms: u64, max_secs: f64) -> Self {
        let rate = rate as usize;
        Self {
            rate,
            threshold_db,
            silence_samples: rate * silence_ms as usize / 1000,
            max_samples: (rate as f64 * max_secs.max(2.0)) as usize,
            min_speech_samples: rate / 4,
            preroll: VecDeque::new(),
            preroll_samples: rate * 3 / 10,
            buf: vec![],
            in_speech: false,
            silence_run: 0,
            speech_run: 0,
            seg_start: 0,
            total: 0,
        }
    }

    pub fn in_speech(&self) -> bool {
        self.in_speech
    }

    /// Feed a chunk (~50 ms). Returns a finished segment, if any.
    pub fn push(&mut self, chunk: &[i16]) -> Option<Segment> {
        let voiced = rms_db(chunk) > self.threshold_db;
        let chunk_start = self.total;
        self.total += chunk.len() as u64;
        if !self.in_speech {
            if voiced {
                self.in_speech = true;
                self.seg_start = chunk_start - self.preroll.len() as u64;
                self.buf.clear();
                self.buf.extend(self.preroll.drain(..));
                self.buf.extend_from_slice(chunk);
                self.silence_run = 0;
                self.speech_run = chunk.len();
            } else {
                self.preroll.extend(chunk.iter().copied());
                while self.preroll.len() > self.preroll_samples {
                    self.preroll.pop_front();
                }
            }
            return None;
        }
        self.buf.extend_from_slice(chunk);
        if voiced {
            self.silence_run = 0;
            self.speech_run += chunk.len();
        } else {
            self.silence_run += chunk.len();
        }
        if self.silence_run >= self.silence_samples {
            self.in_speech = false;
            if self.speech_run < self.min_speech_samples {
                self.buf.clear();
                return None;
            }
            return self.take();
        }
        if self.buf.len() >= self.max_samples {
            let seg = self.take();
            // Keep listening: the next chunk continues the same speech.
            self.in_speech = true;
            self.seg_start = self.total;
            self.speech_run = 0;
            self.silence_run = 0;
            return seg;
        }
        None
    }

    /// End of audio: return whatever speech is buffered.
    pub fn flush(&mut self) -> Option<Segment> {
        if !self.in_speech || self.speech_run < self.min_speech_samples {
            self.buf.clear();
            self.in_speech = false;
            return None;
        }
        self.in_speech = false;
        self.take()
    }

    fn take(&mut self) -> Option<Segment> {
        if self.buf.is_empty() {
            return None;
        }
        // Trim most of the trailing silence, keep a short tail.
        let keep_tail = self.rate / 5;
        let trim = self.silence_run.saturating_sub(keep_tail).min(self.buf.len());
        self.buf.truncate(self.buf.len() - trim);
        let samples = std::mem::take(&mut self.buf);
        let start = self.seg_start as f64 / self.rate as f64;
        let end = start + samples.len() as f64 / self.rate as f64;
        self.silence_run = 0;
        self.speech_run = 0;
        Some(Segment { start, end, samples })
    }
}

/// Encode mono PCM16 as a WAV file.
pub fn wav(samples: &[i16], rate: u32) -> Vec<u8> {
    let mut v = wav_header(samples.len() as u64 * 2, rate).to_vec();
    v.extend_from_slice(&super::pcm_bytes(samples));
    v
}

/// The most audio, in bytes, a WAV file can hold: its sizes are 32-bit.
pub const WAV_MAX_DATA: u64 = u32::MAX as u64 - 37;

/// The header of a mono PCM16 WAV file holding `data_len` bytes of audio.
pub fn wav_header(data_len: u64, rate: u32) -> [u8; 44] {
    let data_len = data_len.min(WAV_MAX_DATA) as u32;
    let mut h = [0; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * 2).to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize) -> Vec<i16> {
        (0..n).map(|i| ((i as f64 * 0.1).sin() * 8000.0) as i16).collect()
    }

    #[test]
    fn cuts_at_silence() {
        let mut c = Chunker::new(16_000, -40.0, 500, 15.0);
        let mut segs = vec![];
        let chunks: Vec<Vec<i16>> = std::iter::repeat_n(vec![0i16; 800], 10)
            .chain(std::iter::repeat_n(tone(800), 20))
            .chain(std::iter::repeat_n(vec![0i16; 800], 20))
            .collect();
        for ch in &chunks {
            if let Some(s) = c.push(ch) {
                segs.push(s);
            }
        }
        assert_eq!(segs.len(), 1);
        let s = &segs[0];
        // Speech began at 0.5 s; preroll moves the start up to 0.3 s earlier.
        assert!(s.start >= 0.19 && s.start <= 0.5, "start {}", s.start);
        assert!(s.end > 1.4 && s.end < 2.0, "end {}", s.end);
    }

    #[test]
    fn splits_long_speech() {
        let mut c = Chunker::new(16_000, -40.0, 500, 2.0);
        let mut n = 0;
        for _ in 0..100 {
            if c.push(&tone(800)).is_some() {
                n += 1;
            }
        }
        assert!(c.flush().is_some());
        assert_eq!(n, 2); // 5 s of speech, 2 s max -> 2 cuts + flushed tail
    }

    #[test]
    fn ignores_clicks() {
        let mut c = Chunker::new(16_000, -40.0, 300, 15.0);
        assert!(c.push(&tone(800)).is_none());
        for _ in 0..10 {
            assert!(c.push(&[0i16; 800]).is_none());
        }
    }

    #[test]
    fn wav_header() {
        let w = wav(&[0, 1, 2], 16_000);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(w.len(), 44 + 6);
    }
}
