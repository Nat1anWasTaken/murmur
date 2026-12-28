//! Audio capture: any input device, or the system's output ("what's
//! playing"), downmixed to mono, resampled to the provider's rate and
//! delivered as ~50 ms PCM16 chunks.
//!
//! System audio uses each platform's native loopback through cpal: a Core
//! Audio process tap on macOS 14.6+, WASAPI loopback on Windows, and the
//! default sink's monitor source on Linux (PulseAudio or PipeWire).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use tokio::sync::mpsc;

use crate::recording::Tap;

/// Input level (RMS, 0..1) stored as f32 bits for the UI meter.
#[derive(Clone, Default)]
pub struct Level(Arc<AtomicU32>);

impl Level {
    pub fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }

    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// The `device` setting that records the system's output instead of a microphone.
pub const SYSTEM_AUDIO: &str = "@system";

/// What the device picker shows for [`SYSTEM_AUDIO`].
pub const SYSTEM_AUDIO_LABEL: &str = "System audio (what's playing)";

pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let mut names: Vec<String> = host.input_devices().map(|d| d.map(|d| d.to_string()).collect()).unwrap_or_default();
    names.dedup();
    names
}

pub fn default_input_name() -> Option<String> {
    cpal::default_host().default_input_device().map(|d| d.to_string())
}

pub struct Capture {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    /// What each input records from.
    pub devices: Vec<String>,
    /// Requested devices that weren't found, so the default one records instead.
    pub missing: Vec<String>,
}

impl Capture {
    /// Start capturing from every device in `devices`, mixed into one stream.
    /// Each is a name from `list_input_devices`, [`SYSTEM_AUDIO`], or empty
    /// for the system default. `tap` gets a copy of everything captured.
    pub fn start(devices: &[String], rate: u32, tx: mpsc::Sender<Vec<i16>>, tap: Option<Tap>, level: Level) -> Result<Capture> {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(Vec<String>, Vec<String>)>>();
        let wanted = if devices.is_empty() { vec![String::new()] } else { devices.to_vec() };
        // cpal streams aren't Send on every platform, so the streams live on their own thread.
        let thread = std::thread::Builder::new().name("audio".into()).spawn(move || {
            let streams = match open_all(&wanted, rate, tx, tap, level.clone()) {
                Ok((streams, names, missing)) => {
                    let _ = ready_tx.send(Ok((names, missing)));
                    streams
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = stop_rx.recv();
            drop(streams);
            level.set(0.0);
        })?;
        let (devices, missing) = ready_rx.recv().map_err(|_| anyhow!("audio thread exited"))??;
        Ok(Capture { stop: Some(stop_tx), thread: Some(thread), devices, missing })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

type Opened = (Vec<cpal::Stream>, Vec<String>, Vec<String>);

fn open_all(wanted: &[String], rate: u32, tx: mpsc::Sender<Vec<i16>>, tap: Option<Tap>, level: Level) -> Result<Opened> {
    let host = cpal::default_host();
    let mut sources: Vec<Source> = Vec::new();
    let mut missing = Vec::new();
    for w in wanted {
        let src = resolve(&host, w)?;
        if !w.is_empty() && w != SYSTEM_AUDIO && src.name != *w {
            missing.push(w.clone());
        }
        // A missing device falls back to the default, which may be picked already.
        if !sources.iter().any(|s| s.name == src.name) {
            sources.push(src);
        }
    }
    let out = Output::new(rate, tx, tap, level);
    let mut sinks: Vec<Sink> = if sources.len() == 1 {
        vec![Sink::Direct(out)]
    } else {
        let mixer = Arc::new(Mutex::new(Mixer::new(sources.len(), rate, out)));
        (0..sources.len()).map(|i| Sink::Mixed(mixer.clone(), i)).collect()
    };
    let mut streams = Vec::new();
    let mut names = Vec::new();
    for (src, sink) in sources.into_iter().zip(sinks.drain(..)) {
        streams.push(start(&src, rate, sink).with_context(|| src.context.clone())?);
        names.push(src.name);
    }
    Ok((streams, names, missing))
}

/// A device ready to open.
struct Source {
    dev: cpal::Device,
    name: String,
    cfg: cpal::SupportedStreamConfig,
    /// What to say if it won't open.
    context: String,
}

fn resolve(host: &cpal::Host, device: &str) -> Result<Source> {
    if device == SYSTEM_AUDIO {
        return resolve_system(host);
    }
    let dev = if device.is_empty() {
        host.default_input_device().context("no input device found")?
    } else {
        match host.input_devices()?.find(|d| d.to_string() == device) {
            Some(d) => d,
            None => host.default_input_device().context("no input device found")?,
        }
    };
    let name = dev.to_string();
    let cfg = dev.default_input_config().with_context(|| format!("can't read the format of \"{name}\""))?;
    let context = format!("can't open \"{name}\" (on macOS, allow microphone access for your terminal app)");
    Ok(Source { dev, name, cfg, context })
}

/// A loopback capture of the default output device.
#[cfg(not(target_os = "linux"))]
fn resolve_system(host: &cpal::Host) -> Result<Source> {
    // On macOS and Windows, cpal turns an input stream on an output device
    // into a loopback capture (a process tap or WASAPI loopback).
    let dev = host.default_output_device().context("no output device to record from")?;
    // cpal 0.18 records a device's own input when it has one, so a headset
    // that is both speaker and mic would record the mic, not what's playing.
    #[cfg(target_os = "macos")]
    if dev.supported_input_configs().is_ok_and(|mut c| c.next().is_some()) {
        anyhow::bail!(
            "can't record system audio from \"{dev}\": it is also a microphone, so it would record that instead. Switch the output to another device"
        );
    }
    let name = format!("System audio ({dev})");
    let cfg = dev.default_output_config().with_context(|| format!("can't read the format of \"{dev}\""))?;
    let hint = if cfg!(target_os = "macos") {
        " (needs macOS 14.6 or later; allow system audio recording for your terminal app in Privacy & Security)"
    } else {
        ""
    };
    Ok(Source { dev, name, cfg, context: format!("can't record system audio{hint}") })
}

/// The monitor source of the default sink.
#[cfg(target_os = "linux")]
fn resolve_system(host: &cpal::Host) -> Result<Source> {
    let unsupported = || anyhow!("can't record system audio: it needs PulseAudio or PipeWire (with pipewire-pulse)");
    if host.id() != cpal::HostId::PulseAudio {
        return Err(unsupported());
    }
    let sink = host.default_output_device().context("no output device to record from")?;
    // Every PulseAudio sink has a source named "<sink>.monitor" carrying what it plays.
    let monitor = format!("{}.monitor", sink.id()?.id());
    let dev =
        host.input_devices()?.find(|d| d.id().is_ok_and(|id| id.id() == monitor)).with_context(|| format!("can't find the monitor of \"{sink}\""))?;
    let name = format!("System audio ({sink})");
    let cfg = dev.default_input_config().with_context(|| format!("can't read the format of \"{dev}\""))?;
    Ok(Source { dev, name, cfg, context: "can't record system audio".into() })
}

fn start(src: &Source, rate: u32, sink: Sink) -> Result<cpal::Stream> {
    let (dev, name) = (&src.dev, &src.name);
    let format = src.cfg.sample_format();
    let config: cpal::StreamConfig = src.cfg.config();
    tracing::info!("capture from {name}: {config:?} {format:?} -> {rate} Hz");
    let stream = match format {
        SampleFormat::F32 => build::<f32>(dev, config, rate, sink),
        SampleFormat::I16 => build::<i16>(dev, config, rate, sink),
        SampleFormat::I32 => build::<i32>(dev, config, rate, sink),
        SampleFormat::U16 => build::<u16>(dev, config, rate, sink),
        SampleFormat::F64 => build::<f64>(dev, config, rate, sink),
        SampleFormat::I8 => build::<i8>(dev, config, rate, sink),
        SampleFormat::U8 => build::<u8>(dev, config, rate, sink),
        SampleFormat::I24 => build::<cpal::I24>(dev, config, rate, sink),
        SampleFormat::U24 => build::<cpal::U24>(dev, config, rate, sink),
        other => Err(anyhow!("unsupported sample format {other:?}")),
    }?;
    stream.play().with_context(|| format!("can't start \"{name}\""))?;
    Ok(stream)
}

fn build<T>(dev: &cpal::Device, config: cpal::StreamConfig, rate: u32, mut sink: Sink) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let mut rs = Resampler::new(config.sample_rate, rate);
    let mut mono: Vec<f32> = Vec::with_capacity(4096);
    let mut out: Vec<f32> = Vec::with_capacity(4096);
    let stream = dev.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| {
            mono.clear();
            for frame in data.chunks(channels) {
                let sum: f32 = frame.iter().map(|s| f32::from_sample(*s)).sum();
                mono.push(sum / channels as f32);
            }
            out.clear();
            rs.process(&mono, &mut out);
            sink.push(&out);
        },
        |e| tracing::error!("audio stream error: {e}"),
        None,
    )?;
    Ok(stream)
}

/// Where one input's resampled audio goes.
enum Sink {
    /// Straight out, when it's the only input.
    Direct(Output),
    /// Into a mixer, as input `usize`.
    Mixed(Arc<Mutex<Mixer>>, usize),
}

impl Sink {
    fn push(&mut self, samples: &[f32]) {
        match self {
            Sink::Direct(o) => o.push(samples),
            Sink::Mixed(m, i) => m.lock().unwrap_or_else(|e| e.into_inner()).push(*i, samples),
        }
    }
}

/// Cuts audio into ~50 ms PCM16 chunks for the provider and sets the level.
struct Output {
    chunk: usize,
    pending: Vec<i16>,
    tx: mpsc::Sender<Vec<i16>>,
    tap: Option<Tap>,
    level: Level,
}

impl Output {
    fn new(rate: u32, tx: mpsc::Sender<Vec<i16>>, tap: Option<Tap>, level: Level) -> Self {
        let chunk = (rate / 20) as usize;
        Self { chunk, pending: Vec::with_capacity(chunk * 2), tx, tap, level }
    }

    fn push(&mut self, samples: &[f32]) {
        for &s in samples {
            self.pending.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
            if self.pending.len() >= self.chunk {
                let sq: f32 = self.pending.iter().map(|&x| (x as f32 / 32768.0).powi(2)).sum();
                self.level.set((sq / self.pending.len() as f32).sqrt());
                if let Some(t) = &self.tap {
                    t.push(&self.pending);
                }
                // Never block the audio thread; drop audio if the network falls far behind.
                let _ = self.tx.try_send(std::mem::replace(&mut self.pending, Vec::with_capacity(self.chunk * 2)));
            }
        }
    }
}

/// Sums several inputs into one. Each device delivers on its own clock, so
/// samples wait until every input has caught up. An input that falls too far
/// behind (Windows loopback sends nothing while nothing plays, and clocks
/// drift) is filled with silence so it doesn't hold up the others.
struct Mixer {
    queues: Vec<VecDeque<f32>>,
    max_lag: usize,
    mixed: Vec<f32>,
    out: Output,
}

impl Mixer {
    fn new(inputs: usize, rate: u32, out: Output) -> Self {
        Self { queues: vec![VecDeque::new(); inputs], max_lag: (rate / 4) as usize, mixed: Vec::new(), out }
    }

    fn push(&mut self, input: usize, samples: &[f32]) {
        self.queues[input].extend(samples);
        let longest = self.queues.iter().map(VecDeque::len).max().unwrap_or(0);
        if longest > self.max_lag {
            for q in &mut self.queues {
                q.resize(longest, 0.0);
            }
        }
        let n = self.queues.iter().map(VecDeque::len).min().unwrap_or(0);
        if n == 0 {
            return;
        }
        self.mixed.clear();
        for _ in 0..n {
            self.mixed.push(self.queues.iter_mut().filter_map(VecDeque::pop_front).sum());
        }
        self.out.push(&self.mixed);
    }
}

/// Streaming resampler: windowed-sinc low-pass then linear interpolation.
/// Plenty for speech recognition.
pub struct Resampler {
    step: f64,
    pos: f64,
    taps: Vec<f32>,
    hist: Vec<f32>,
    hist_i: usize,
    buf: Vec<f32>,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        let step = from as f64 / to as f64;
        let taps = if from > to { lowpass(0.45 / step, 63) } else { vec![1.0] };
        let n = taps.len();
        Self { step, pos: 0.0, taps, hist: vec![0.0; n], hist_i: 0, buf: Vec::with_capacity(8192) }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let n = self.taps.len();
        for &x in input {
            if n == 1 {
                self.buf.push(x);
                continue;
            }
            self.hist[self.hist_i] = x;
            let mut acc = 0.0;
            for (k, t) in self.taps.iter().enumerate() {
                acc += t * self.hist[(self.hist_i + n - k) % n];
            }
            self.hist_i = (self.hist_i + 1) % n;
            self.buf.push(acc);
        }
        while self.pos + 1.0 < self.buf.len() as f64 {
            let i = self.pos as usize;
            let f = (self.pos - i as f64) as f32;
            out.push(self.buf[i] * (1.0 - f) + self.buf[i + 1] * f);
            self.pos += self.step;
        }
        let consumed = (self.pos as usize).min(self.buf.len());
        self.buf.drain(..consumed);
        self.pos -= consumed as f64;
    }
}

/// Blackman-windowed sinc low-pass; `fc` is the cutoff in cycles/sample.
fn lowpass(fc: f64, n: usize) -> Vec<f32> {
    let m = (n - 1) as f64;
    let mut h: Vec<f64> = (0..n)
        .map(|i| {
            let x = i as f64 - m / 2.0;
            let sinc = if x == 0.0 { 2.0 * fc } else { (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x) };
            let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / m).cos() + 0.08 * (4.0 * std::f64::consts::PI * i as f64 / m).cos();
            sinc * w
        })
        .collect();
    let sum: f64 = h.iter().sum();
    for x in &mut h {
        *x /= sum;
    }
    h.into_iter().map(|x| x as f32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_lengths() {
        for (from, to) in [(48_000, 16_000), (44_100, 16_000), (16_000, 24_000), (16_000, 16_000), (48_000, 24_000)] {
            let mut r = Resampler::new(from, to);
            let mut out = vec![];
            for _ in 0..100 {
                r.process(&vec![0.25; from as usize / 100], &mut out);
            }
            let expect = to as f64;
            assert!((out.len() as f64 - expect).abs() < expect * 0.01, "{from}->{to}: {}", out.len());
            // DC passes through the low-pass unchanged.
            assert!((out[out.len() / 2] - 0.25).abs() < 0.01);
        }
    }

    #[test]
    fn lowpass_attenuates_high_tones() {
        let mut r = Resampler::new(48_000, 16_000);
        let tone: Vec<f32> = (0..48_000).map(|i| (2.0 * std::f32::consts::PI * 15_000.0 * i as f32 / 48_000.0).sin()).collect();
        let mut out = vec![];
        r.process(&tone, &mut out);
        let rms = (out[200..].iter().map(|x| x * x).sum::<f32>() / (out.len() - 200) as f32).sqrt();
        assert!(rms < 0.05, "rms {rms}");
    }

    /// Plays a tone on the default output and checks that system audio
    /// capture hears it. Needs a sound card (CI installs a virtual one) and,
    /// on macOS, permission to record system audio:
    /// `cargo test system_audio -- --ignored`.
    #[test]
    #[ignore = "needs an audio output device"]
    fn system_audio_hears_playback() {
        use std::time::{Duration, Instant};

        let host = cpal::default_host();
        let out = host.default_output_device().expect("no output device");
        let cfg = out.default_output_config().expect("output config");
        let config: cpal::StreamConfig = cfg.config();
        let (sr, ch) = (config.sample_rate as f32, config.channels as usize);
        eprintln!("playing on {out}: {config:?}");
        let played = Arc::new(AtomicU32::new(0));
        let frames = played.clone();
        let mut t = 0f32;
        let tone = out
            .build_output_stream::<f32, _, _>(
                config,
                move |data: &mut [f32], _| {
                    frames.fetch_add((data.len() / ch) as u32, Ordering::Relaxed);
                    for frame in data.chunks_mut(ch) {
                        let v = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t / sr).sin();
                        frame.fill(v);
                        t += 1.0;
                    }
                },
                // Virtual devices on CI report the odd underrun; it's harmless here.
                |e| eprintln!("playback error: {e}"),
                None,
            )
            .expect("play tone");
        tone.play().unwrap();

        let (tx, mut rx) = mpsc::channel(1024);
        let cap = Capture::start(&[SYSTEM_AUDIO.into()], 16_000, tx, None, Level::default()).expect("start system audio capture");
        eprintln!("capturing from {:?}", cap.devices);
        let (mut peak, mut samples) = (0f32, 0usize);
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            while let Ok(chunk) = rx.try_recv() {
                samples += chunk.len();
                let sq: f32 = chunk.iter().map(|&x| (x as f32 / 32768.0).powi(2)).sum();
                peak = peak.max((sq / chunk.len() as f32).sqrt());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(cap);
        drop(tone);
        eprintln!("played {} frames, captured {samples} samples, peak RMS {peak}", played.load(Ordering::Relaxed));
        assert!(samples > 16_000, "too little audio: {samples} samples");
        // VB-CABLE on hosted Windows runners renders silence, so CI there can
        // only check that the loopback stream runs.
        if !std::env::var("MUR_TEST_SILENT_OUTPUT").is_ok_and(|v| v == "1") {
            assert!(peak > 0.05, "capture is silent: peak RMS {peak}");
        }
    }

    #[test]
    fn mixer_sums_inputs_and_fills_a_stalled_one() {
        let (tx, mut rx) = mpsc::channel(64);
        let mut m = Mixer::new(2, 16_000, Output::new(16_000, tx, None, Level::default()));
        let drain = |rx: &mut mpsc::Receiver<Vec<i16>>| std::iter::from_fn(|| rx.try_recv().ok()).flatten().collect::<Vec<i16>>();
        // Nothing comes out until both inputs have audio.
        m.push(0, &[0.25; 800]);
        assert!(drain(&mut rx).is_empty());
        m.push(1, &[0.25; 800]);
        let out = drain(&mut rx);
        assert_eq!(out.len(), 800);
        assert!(out.iter().all(|&s| (s as f32 / 32767.0 - 0.5).abs() < 0.01), "inputs are summed");
        // Input 1 goes quiet: past a quarter second, input 0 plays on alone.
        for _ in 0..6 {
            m.push(0, &[0.25; 800]);
        }
        let out = drain(&mut rx);
        assert_eq!(out.len(), 4800);
        assert!(out.iter().all(|&s| (s as f32 / 32767.0 - 0.25).abs() < 0.01));
    }

    #[test]
    fn sample_conversion() {
        assert_eq!(f32::from_sample(0i16), 0.0);
        let _ = i16::EQUILIBRIUM;
        // 24-bit samples (PulseAudio monitors can use them) scale to full range.
        assert!((f32::from_sample(cpal::I24::new(8_388_607).unwrap()) - 1.0).abs() < 1e-3);
        assert!((f32::from_sample(cpal::U24::new(0).unwrap()) + 1.0).abs() < 1e-3);
    }
}
