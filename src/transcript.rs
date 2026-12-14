//! Transcript model: final segments, in-progress text, speaker names, export.

use std::collections::HashMap;

use zhconv::Variant;

use crate::providers::Utt;

/// A new paragraph starts after a pause this long, even for the same speaker.
const PARAGRAPH_GAP: f64 = 2.0;
const PARAGRAPH_MAX_CHARS: usize = 700;

#[derive(Debug, Clone)]
pub struct Block {
    pub speaker: Option<String>,
    pub start: f64,
    pub text: String,
    pub interim: String,
}

#[derive(Default)]
pub struct Transcript {
    pub segments: Vec<Utt>,
    pub interim: Vec<Utt>,
    speakers: Vec<String>,
    names: HashMap<String, String>,
    pub dirty: bool,
    /// Bumped on every change, for render caching.
    pub version: u64,
    /// Convert Chinese text to this variant as it arrives.
    chinese: Option<Variant>,
}

impl Transcript {
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    pub fn push(&mut self, utts: Vec<Utt>) {
        for mut u in utts {
            if u.text.trim().is_empty() {
                continue;
            }
            if let Some(s) = &u.speaker {
                self.note_speaker(s);
            }
            self.convert(&mut u);
            self.segments.push(u);
            self.dirty = true;
        }
        self.interim.clear();
        self.version += 1;
    }

    pub fn set_interim(&mut self, mut utts: Vec<Utt>) {
        for u in &mut utts {
            if let Some(s) = &u.speaker {
                self.note_speaker(s);
            }
            self.convert(u);
        }
        if utts != self.interim {
            self.interim = utts;
            self.version += 1;
        }
    }

    pub fn clear(&mut self) {
        *self = Transcript { version: self.version + 1, chinese: self.chinese, ..Default::default() };
    }

    /// Set the Chinese variant that text is converted to (None leaves text as
    /// the provider sent it) and convert what's already there. Going back to
    /// None keeps the text as it is now: the original can't be recovered.
    pub fn set_chinese(&mut self, target: Option<Variant>) {
        if self.chinese == target {
            return;
        }
        self.chinese = target;
        let Some(v) = target else { return };
        let mut changed = false;
        for u in self.segments.iter_mut() {
            let t = zhconv::zhconv(&u.text, v);
            if t != u.text {
                u.text = t;
                changed = true;
            }
        }
        for u in self.interim.iter_mut() {
            u.text = zhconv::zhconv(&u.text, v);
        }
        if changed {
            self.dirty = true;
        }
        self.version += 1;
    }

    fn convert(&self, u: &mut Utt) {
        if let Some(v) = self.chinese
            && u.text.chars().any(is_cjk)
        {
            u.text = zhconv::zhconv(&u.text, v);
        }
    }

    fn note_speaker(&mut self, s: &str) {
        if !self.speakers.iter().any(|x| x == s) {
            self.speakers.push(s.to_string());
        }
    }

    /// Speaker keys in order of first appearance.
    pub fn speakers(&self) -> &[String] {
        &self.speakers
    }

    pub fn speaker_index(&self, key: &str) -> usize {
        self.speakers.iter().position(|s| s == key).unwrap_or(0)
    }

    pub fn speaker_name(&self, key: &str) -> String {
        self.names.get(key).cloned().unwrap_or_else(|| format!("Speaker {}", self.speaker_index(key) + 1))
    }

    pub fn rename(&mut self, key: &str, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            self.names.remove(key);
        } else {
            self.names.insert(key.to_string(), name.to_string());
        }
        self.dirty = !self.segments.is_empty();
        self.version += 1;
    }

    pub fn word_count(&self) -> usize {
        self.segments.iter().map(|s| count_words(&s.text)).sum()
    }

    pub fn duration(&self) -> f64 {
        self.segments.last().map(|s| s.end).unwrap_or(0.0)
    }

    /// Group segments into paragraphs; in-progress text joins the last one
    /// when the speaker matches.
    pub fn blocks(&self) -> Vec<Block> {
        let mut out: Vec<Block> = vec![];
        let mut last_end = f64::NEG_INFINITY;
        for s in &self.segments {
            let new_para = match out.last() {
                None => true,
                Some(b) => breaks_paragraph(&b.speaker, last_end, &b.text, &s.speaker, s.start),
            };
            if new_para {
                out.push(Block { speaker: s.speaker.clone(), start: s.start, text: s.text.trim().to_string(), interim: String::new() });
            } else {
                let b = out.last_mut().unwrap();
                join(&mut b.text, s.text.trim());
            }
            last_end = s.end;
        }
        for u in &self.interim {
            let text = u.text.trim();
            if text.is_empty() {
                continue;
            }
            match out.last_mut() {
                Some(b) if b.speaker == u.speaker && u.start - last_end < PARAGRAPH_GAP => join(&mut b.interim, text),
                _ => {
                    out.push(Block { speaker: u.speaker.clone(), start: u.start, text: String::new(), interim: text.to_string() });
                }
            }
            last_end = u.end;
        }
        out
    }

    pub fn export(&self, markdown: bool, timestamps: bool) -> String {
        let mut out = String::new();
        let any_speaker = self.segments.iter().any(|s| s.speaker.is_some());
        for b in self.blocks() {
            if b.text.is_empty() {
                continue;
            }
            let ts = if timestamps { format!("[{}] ", clock(b.start)) } else { String::new() };
            let who = match (&b.speaker, any_speaker) {
                (Some(k), _) => Some(self.speaker_name(k)),
                (None, true) => Some("Unknown".to_string()),
                (None, false) => None,
            };
            match (markdown, who) {
                (true, Some(w)) => out.push_str(&format!("**{w}** {}\n{}\n\n", ts.trim_end(), b.text).replace(" \n", "\n")),
                (false, Some(w)) => out.push_str(&format!("{ts}{w}: {}\n\n", b.text)),
                (_, None) => out.push_str(&format!("{ts}{}\n\n", b.text)),
            }
        }
        out.trim_end().to_string() + "\n"
    }

    /// Like [`Transcript::export`], from segment `start` on. Empty when
    /// there's nothing from there on.
    pub fn export_from(&self, start: usize, markdown: bool, timestamps: bool) -> String {
        if self.segments.is_empty() {
            return String::new();
        }
        if start == 0 {
            return self.export(markdown, timestamps);
        }
        let mut stream = ExportStream::new(markdown, timestamps);
        let mut out = String::new();
        for u in self.segments.iter().skip(start) {
            let name = u.speaker.as_deref().map(|k| self.speaker_name(k));
            out.push_str(&stream.push(u.speaker.as_deref(), name.as_deref(), &u.text, u.start, u.end));
        }
        out + stream.finish()
    }
}

/// Whether a final segment by `speaker` starting at `start` opens a new
/// paragraph after one by `prev_speaker` that ended at `prev_end`.
fn breaks_paragraph(prev_speaker: &Option<String>, prev_end: f64, prev_text: &str, speaker: &Option<String>, start: f64) -> bool {
    prev_speaker != speaker || start - prev_end >= PARAGRAPH_GAP || prev_text.chars().count() > PARAGRAPH_MAX_CHARS
}

/// Builds the same text as [`Transcript::export`] one final segment at a
/// time, for printing a live transcript as it grows: text written earlier
/// never changes. Two differences: a renamed speaker keeps the old name in
/// paragraphs already written, and segments without a speaker are labelled
/// "Unknown" only once some speaker has been seen.
pub struct ExportStream {
    markdown: bool,
    timestamps: bool,
    any_speaker: bool,
    para: Option<OpenParagraph>,
}

struct OpenParagraph {
    speaker: Option<String>,
    end: f64,
    text: String,
}

impl ExportStream {
    pub fn new(markdown: bool, timestamps: bool) -> Self {
        Self { markdown, timestamps, any_speaker: false, para: None }
    }

    /// The text to write for the next segment. `name` is the display name
    /// of `speaker`.
    pub fn push(&mut self, speaker: Option<&str>, name: Option<&str>, text: &str, start: f64, end: f64) -> String {
        let text = text.trim();
        if text.is_empty() {
            return String::new();
        }
        self.any_speaker |= speaker.is_some();
        let speaker = speaker.map(String::from);
        if let Some(p) = &mut self.para
            && !breaks_paragraph(&p.speaker, p.end, &p.text, &speaker, start)
        {
            let before = p.text.len();
            join(&mut p.text, text);
            p.end = end;
            return p.text[before..].to_string();
        }
        let lead = if self.para.is_some() { "\n\n" } else { "" };
        let who = match (name, self.any_speaker) {
            (Some(n), _) => Some(n.to_string()),
            (None, true) => Some("Unknown".to_string()),
            (None, false) => None,
        };
        let ts = if self.timestamps { format!("[{}]", clock(start)) } else { String::new() };
        let head = match (self.markdown, who) {
            (true, Some(w)) if ts.is_empty() => format!("**{w}**\n"),
            (true, Some(w)) => format!("**{w}** {ts}\n"),
            (false, Some(w)) if ts.is_empty() => format!("{w}: "),
            (false, Some(w)) => format!("{ts} {w}: "),
            (_, None) if ts.is_empty() => String::new(),
            (_, None) => format!("{ts} "),
        };
        self.para = Some(OpenParagraph { speaker, end, text: text.to_string() });
        format!("{lead}{head}{text}")
    }

    /// What ends the output: a newline, once anything was written.
    pub fn finish(&self) -> &'static str {
        if self.para.is_some() { "\n" } else { "" }
    }
}

/// Join with a space unless either side is CJK text.
fn join(acc: &mut String, next: &str) {
    if next.is_empty() {
        return;
    }
    if let (Some(a), Some(b)) = (acc.chars().last(), next.chars().next())
        && !(is_cjk(a) && is_cjk(b))
        && !a.is_whitespace()
    {
        acc.push(' ');
    }
    acc.push_str(next);
}

pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x303F | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0xAC00..=0xD7AF)
}

pub fn count_words(s: &str) -> usize {
    let mut n = 0;
    let mut in_word = false;
    for c in s.chars() {
        if is_cjk(c) {
            n += 1;
            in_word = false;
        } else if c.is_whitespace() {
            in_word = false;
        } else if !in_word {
            n += 1;
            in_word = true;
        }
    }
    n
}

pub fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{:02}:{:02}", s / 60, s % 60) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(spk: Option<&str>, t: &str, s: f64, e: f64) -> Utt {
        Utt::new(spk.map(String::from), t, s, e)
    }

    #[test]
    fn groups_paragraphs() {
        let mut t = Transcript::default();
        t.push(vec![u(Some("A"), "Hello.", 0.0, 1.0), u(Some("A"), "How are you?", 1.2, 2.0)]);
        t.push(vec![u(Some("B"), "Fine.", 2.5, 3.0)]);
        t.push(vec![u(Some("B"), "Later.", 9.0, 10.0)]);
        let b = t.blocks();
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].text, "Hello. How are you?");
        assert_eq!(b[1].speaker.as_deref(), Some("B"));
        assert!(t.dirty);
    }

    #[test]
    fn interim_joins_last_block() {
        let mut t = Transcript::default();
        t.push(vec![u(Some("A"), "Hello.", 0.0, 1.0)]);
        t.set_interim(vec![u(Some("A"), "and then", 1.1, 1.5)]);
        let b = t.blocks();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].interim, "and then");
        t.set_interim(vec![u(Some("B"), "wait", 1.6, 2.0)]);
        assert_eq!(t.blocks().len(), 2);
    }

    #[test]
    fn names_and_export() {
        let mut t = Transcript::default();
        t.push(vec![u(Some("1"), "Hi.", 0.0, 1.0), u(Some("0"), "Hey.", 1.0, 2.0)]);
        assert_eq!(t.speaker_name("1"), "Speaker 1");
        assert_eq!(t.speaker_name("0"), "Speaker 2");
        t.rename("1", "Alice");
        let md = t.export(true, true);
        assert!(md.starts_with("**Alice** [00:00]\nHi.\n\n**Speaker 2** [00:01]\nHey."), "{md}");
        let txt = t.export(false, false);
        assert_eq!(txt, "Alice: Hi.\n\nSpeaker 2: Hey.\n");
    }

    #[test]
    fn cjk_joins_without_spaces() {
        let mut t = Transcript::default();
        t.push(vec![u(None, "你好。", 0.0, 1.0), u(None, "今天天氣很好。", 1.0, 2.0), u(None, "OK", 2.0, 2.5)]);
        assert_eq!(t.blocks()[0].text, "你好。今天天氣很好。 OK");
        assert_eq!(count_words("你好 world"), 3);
        assert_eq!(t.export(false, false), "你好。今天天氣很好。 OK\n");
    }

    /// Streams `segs` and checks the result against a full export.
    fn stream_matches_export(segs: Vec<Utt>, markdown: bool, timestamps: bool) {
        let mut t = Transcript::default();
        t.push(segs.clone());
        t.rename("A", "Alice");
        let mut s = ExportStream::new(markdown, timestamps);
        let mut out = String::new();
        for u in &segs {
            let name = u.speaker.as_deref().map(|k| t.speaker_name(k));
            out.push_str(&s.push(u.speaker.as_deref(), name.as_deref(), &u.text, u.start, u.end));
        }
        out.push_str(s.finish());
        assert_eq!(out, t.export(markdown, timestamps), "markdown={markdown} timestamps={timestamps}");
    }

    #[test]
    fn export_stream_writes_what_export_does() {
        let talk = vec![
            u(Some("A"), "Hello.", 0.0, 1.0),
            u(Some("A"), "How are you?", 1.2, 2.0),
            u(Some("B"), "Fine.", 2.5, 3.0),
            u(Some("B"), "Later.", 9.0, 10.0),
            u(Some("B"), "你好。", 10.1, 10.5),
            u(Some("B"), "今天", 10.6, 11.0),
        ];
        let anonymous = vec![u(None, "One.", 0.0, 1.0), u(None, "Two.", 1.1, 2.0), u(None, "Three.", 70.0, 71.0)];
        for (markdown, timestamps) in [(false, false), (false, true), (true, false), (true, true)] {
            stream_matches_export(talk.clone(), markdown, timestamps);
            stream_matches_export(anonymous.clone(), markdown, timestamps);
        }
        assert_eq!(ExportStream::new(false, false).finish(), "", "nothing written, no newline");
    }

    #[test]
    fn converts_chinese() {
        let mut t = Transcript::default();
        t.push(vec![u(None, "软件开发", 0.0, 1.0)]);
        t.dirty = false;
        t.set_chinese(Some(Variant::ZhTW));
        assert_eq!(t.segments[0].text, "軟體開發", "existing text is converted");
        assert!(t.dirty);
        t.push(vec![u(None, "这是一个测试 hello", 1.0, 2.0)]);
        assert_eq!(t.segments[1].text, "這是一個測試 hello");
        t.set_interim(vec![u(None, "网络", 2.0, 3.0)]);
        assert_eq!(t.interim[0].text, "網絡");
        t.clear();
        t.push(vec![u(None, "简体", 0.0, 1.0)]);
        assert_eq!(t.segments[0].text, "簡體", "clearing keeps the setting");

        t.set_chinese(Some(Variant::ZhHans));
        assert_eq!(t.segments[0].text, "简体");
        t.set_chinese(None);
        t.push(vec![u(None, "繁體", 1.0, 2.0)]);
        assert_eq!(t.segments[1].text, "繁體", "off leaves text alone");
    }

    #[test]
    fn clock_format() {
        assert_eq!(clock(65.0), "01:05");
        assert_eq!(clock(3725.0), "1:02:05");
    }
}
