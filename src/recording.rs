//! Saves captured audio to WAV files, as it is recorded.
//!
//! Its queue is separate from the provider's, which drops audio when the
//! network falls behind, and a thread of its own does the writing so the disk
//! never holds up the audio callback.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use crate::providers::pcm_bytes;
use crate::providers::vad::wav_header;

enum Msg {
    Audio(Vec<i16>),
    Switch(PathBuf, File),
    Finish,
}

/// The capture's end of a [`Recorder`].
#[derive(Clone)]
pub struct Tap(Sender<Msg>);

impl Tap {
    pub fn push(&self, samples: &[i16]) {
        let _ = self.0.send(Msg::Audio(samples.to_vec()));
    }
}

/// Writes one recording. Dropping it finishes the file.
pub struct Recorder {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
    failed: Arc<AtomicBool>,
    /// The file being written.
    pub path: PathBuf,
}

impl Recorder {
    /// Record to a new file named after `base`, a path without an extension.
    /// `on_error` is called if writing fails later on.
    pub fn start(base: &Path, rate: u32, on_error: impl Fn(&Path, io::Error) + Send + 'static) -> io::Result<Self> {
        let (path, file) = create(base)?;
        let (tx, rx) = channel();
        let failed = Arc::new(AtomicBool::new(false));
        let (p, flag) = (path.clone(), failed.clone());
        let thread = std::thread::Builder::new().name("recorder".into()).spawn(move || write_all(rx, p, file, rate, &flag, on_error))?;
        Ok(Self { tx, thread: Some(thread), failed, path })
    }

    pub fn tap(&self) -> Tap {
        Tap(self.tx.clone())
    }

    /// Finish the current file and continue in a new one named after `base`.
    pub fn switch(&mut self, base: &Path) -> io::Result<()> {
        let (path, file) = create(base)?;
        self.path = path.clone();
        let _ = self.tx.send(Msg::Switch(path, file));
        Ok(())
    }

    /// Whether audio is still reaching the file.
    pub fn is_saving(&self) -> bool {
        !self.failed.load(Ordering::Relaxed)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Finish);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// `base` with `suffix` added. Unlike `with_extension`, keeps any dots in the name.
pub fn with_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

/// Create `<base>.wav`, or `<base>_part2.wav` and so on. Never overwrites.
fn create(base: &Path) -> io::Result<(PathBuf, File)> {
    if let Some(dir) = base.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut n = 1;
    loop {
        let path = with_suffix(base, &if n == 1 { ".wav".into() } else { format!("_part{n}.wav") });
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

fn write_all(rx: Receiver<Msg>, path: PathBuf, file: File, rate: u32, failed: &AtomicBool, on_error: impl Fn(&Path, io::Error)) {
    let mut wav = Some(Wav::new(path, file, rate));
    let finish = |wav: &mut Option<Wav>| {
        if let Some(w) = wav.take() {
            let path = w.path.clone();
            if let Err(e) = w.finish() {
                on_error(&path, e);
            }
        }
    };
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Audio(samples) => {
                if let Some(w) = &mut wav
                    && let Err(e) = w.write(&samples)
                {
                    failed.store(true, Ordering::Relaxed);
                    on_error(&w.path, e);
                    // What was written so far stays playable: the header was right a moment ago.
                    wav = None;
                }
            }
            Msg::Switch(path, file) => {
                finish(&mut wav);
                wav = Some(Wav::new(path, file, rate));
                failed.store(false, Ordering::Relaxed);
            }
            Msg::Finish => break,
        }
    }
    finish(&mut wav);
}

struct Wav {
    path: PathBuf,
    file: File,
    rate: u32,
    /// Bytes of audio written.
    len: u64,
    /// `len` when the header was last written.
    header_len: u64,
}

impl Wav {
    fn new(path: PathBuf, file: File, rate: u32) -> Self {
        Self { path, file, rate, len: 0, header_len: 0 }
    }

    fn write(&mut self, samples: &[i16]) -> io::Result<()> {
        if self.len == 0 {
            self.write_header()?;
        }
        let bytes = pcm_bytes(samples);
        self.file.write_all(&bytes)?;
        self.len += bytes.len() as u64;
        // Keep the header current, about once a second, so a crash leaves a playable file.
        if self.len - self.header_len >= self.rate as u64 * 2 {
            self.write_header()?;
        }
        Ok(())
    }

    fn write_header(&mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&wav_header(self.len, self.rate))?;
        self.file.seek(SeekFrom::End(0))?;
        self.header_len = self.len;
        Ok(())
    }

    /// Complete the file, or delete it if no audio came.
    fn finish(mut self) -> io::Result<()> {
        if self.len > 0 {
            return self.write_header();
        }
        let path = std::mem::take(&mut self.path);
        drop(self);
        std::fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::vad::wav;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("murmur-recording-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn start(base: &Path) -> Recorder {
        Recorder::start(base, 16_000, |p, e| panic!("{}: {e}", p.display())).unwrap()
    }

    #[test]
    fn writes_a_wav_and_never_overwrites() {
        let dir = temp("write");
        let base = dir.join("v1.2 call");
        let samples: Vec<i16> = (0..40_000).map(|i| (i % 1000) as i16).collect();
        let r = start(&base);
        for c in samples.chunks(800) {
            r.tap().push(c);
        }
        drop(r);
        assert_eq!(std::fs::read(dir.join("v1.2 call.wav")).unwrap(), wav(&samples, 16_000));

        let r = start(&base);
        assert_eq!(r.path, dir.join("v1.2 call_part2.wav"));
        r.tap().push(&[1, 2, 3]);
        drop(r);
        assert_eq!(std::fs::read(dir.join("v1.2 call.wav")).unwrap(), wav(&samples, 16_000));
        assert_eq!(std::fs::read(dir.join("v1.2 call_part2.wav")).unwrap(), wav(&[1, 2, 3], 16_000));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn switches_files_between_chunks() {
        let dir = temp("switch");
        let mut r = start(&dir.join("a"));
        let tap = r.tap();
        tap.push(&[1; 800]);
        r.switch(&dir.join("b")).unwrap();
        tap.push(&[2; 800]);
        // Finishes even though the capture still holds a tap.
        drop(r);
        assert_eq!(std::fs::read(dir.join("a.wav")).unwrap(), wav(&[1; 800], 16_000));
        assert_eq!(std::fs::read(dir.join("b.wav")).unwrap(), wav(&[2; 800], 16_000));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn leaves_no_file_without_audio() {
        let dir = temp("empty");
        let r = start(&dir.join("a"));
        assert!(r.path.exists(), "the name is taken from the start");
        drop(r);
        assert!(!dir.join("a.wav").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn header_is_valid_before_the_file_is_finished() {
        let dir = temp("crash");
        std::fs::create_dir_all(&dir).unwrap();
        let (path, file) = create(&dir.join("a")).unwrap();
        let mut w = Wav::new(path.clone(), file, 16_000);
        w.write(&[5; 16_000]).unwrap();
        // Dropped without finishing, as in a crash.
        drop(w);
        assert_eq!(std::fs::read(&path).unwrap(), wav(&[5; 16_000], 16_000));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_errors_are_reported_once() {
        let dir = temp("fail");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.wav");
        std::fs::write(&path, "").unwrap();
        // A read-only handle fails like a full disk would.
        let file = File::open(&path).unwrap();
        let (tx, rx) = channel();
        for _ in 0..3 {
            tx.send(Msg::Audio(vec![0; 800])).unwrap();
        }
        drop(tx);
        let failed = AtomicBool::new(false);
        let errors = std::cell::Cell::new(0);
        write_all(rx, path, file, 16_000, &failed, |_, _| errors.set(errors.get() + 1));
        assert_eq!(errors.get(), 1);
        assert!(failed.load(Ordering::Relaxed));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
