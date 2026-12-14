//! Commands from outside the UI: the MCP server (in either transport) and
//! `mur` commands run in another terminal (see `crate::ipc`).
//!
//! The app owns all recording and transcript state on its event loop. Other
//! tasks don't share that state: they send a [`Command`] through a [`Control`]
//! handle and wait for the reply, so every change goes through the same code
//! the keyboard uses.

use std::time::Duration;

use rmcp::schemars;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

/// How a transcript is written out. Shared by the MCP tool arguments, the
/// command line and the wire format between them and the app.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    /// Paragraphs with speaker names.
    #[default]
    Text,
    /// Paragraphs with bold speaker names.
    Markdown,
    /// Segments with speaker ids, times in seconds, and the in-progress text.
    Json,
}

impl Format {
    pub fn parse(s: &str) -> Option<Format> {
        match s {
            "text" => Some(Format::Text),
            "markdown" | "md" => Some(Format::Markdown),
            "json" => Some(Format::Json),
            _ => None,
        }
    }
}

/// Serialized as `{"command": "transcript", "format": "json", ...}` for
/// `mur` commands; fields left out take their defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    Status,
    Transcript {
        #[serde(default)]
        format: Format,
        #[serde(default)]
        timestamps: Option<bool>,
        #[serde(default)]
        from_segment: usize,
        /// Only segments that end in the last this many seconds of recording.
        #[serde(default)]
        last_secs: Option<f64>,
    },
    Start,
    Stop,
    Clear {
        #[serde(default)]
        force: bool,
    },
    RenameSpeaker {
        speaker: String,
        name: String,
    },
}

/// Who sent a command, so notices and errors speak to them in their terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    /// An AI agent over MCP.
    Mcp,
    /// `mur status`, `mur start`, ... in another terminal.
    Cli,
}

pub type Reply = Result<String, String>;

pub struct Request {
    pub from: Client,
    pub command: Command,
    pub reply: oneshot::Sender<Reply>,
}

pub type CommandRx = mpsc::UnboundedReceiver<Request>;

#[derive(Clone)]
pub struct Control {
    tx: mpsc::UnboundedSender<Request>,
}

impl Control {
    pub fn channel() -> (Control, CommandRx) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Control { tx }, rx)
    }

    pub async fn call(&self, from: Client, command: Command) -> Reply {
        let (reply, rx) = oneshot::channel();
        self.tx.send(Request { from, command, reply }).map_err(|_| "murmur is shutting down".to_string())?;
        rx.await.map_err(|_| "murmur is shutting down".to_string())?
    }
}

/// `Command::Status` reply, sent as JSON.
#[derive(Debug, Serialize)]
pub struct Status {
    /// idle, connecting, recording or stopping.
    pub state: &'static str,
    pub provider: String,
    pub provider_name: String,
    pub provider_summary: String,
    pub device: String,
    pub elapsed_secs: f64,
    pub segments: usize,
    pub words: usize,
    pub speakers: Vec<Speaker>,
    pub speaker_labels: &'static str,
    pub unsaved: bool,
    pub saved_path: Option<String>,
    /// The user's Timestamps setting: whether paragraphs show their time.
    pub timestamps: bool,
}

#[derive(Debug, Serialize)]
pub struct Speaker {
    pub id: String,
    pub name: String,
}

/// `Command::Transcript` reply in JSON format.
#[derive(Debug, Serialize, Deserialize)]
pub struct Segments {
    pub segments: Vec<Segment>,
    /// Pass this as `from_segment` to get only what's new next time.
    pub next_segment: usize,
    /// Text still being recognized; it may change before it's final.
    pub interim: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Segment {
    pub index: usize,
    pub speaker_id: Option<String>,
    pub speaker: Option<String>,
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// How often [`wait_for_new`] looks for new text.
const WAIT_POLL: Duration = Duration::from_millis(500);

/// Something that sends commands to the app: an MCP client's [`Control`],
/// or a `mur` command's connection to the window.
pub trait Caller {
    fn call(&mut self, command: Command) -> impl Future<Output = Reply> + Send;
}

/// Waits until the transcript has a final segment at `from` or later, for
/// `wait` at most. Returns early when nothing is recording, since no text is
/// coming then, and when the transcript was cleared.
pub async fn wait_for_new(app: &mut impl Caller, from: usize, wait: Duration) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    let probe = || Command::Transcript { format: Format::Json, timestamps: None, from_segment: from, last_secs: None };
    loop {
        let page: Segments = serde_json::from_str(&app.call(probe()).await?).map_err(|e| format!("unexpected reply from murmur: {e}"))?;
        if page.next_segment != from {
            return Ok(());
        }
        let status: serde_json::Value = serde_json::from_str(&app.call(Command::Status).await?).unwrap_or_default();
        let now = Instant::now();
        if status["state"] == "idle" || now >= deadline {
            return Ok(());
        }
        tokio::time::sleep(WAIT_POLL.min(deadline - now)).await;
    }
}

/// Parses a duration such as `90`, `90s`, `5m`, `1.5h` or `1h30m`.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut total = 0.0;
    let mut num = String::new();
    for c in s.chars() {
        match c {
            '0'..='9' | '.' => num.push(c),
            's' | 'm' | 'h' => {
                let n: f64 = std::mem::take(&mut num).parse().ok()?;
                total += n * match c {
                    's' => 1.0,
                    'm' => 60.0,
                    _ => 3600.0,
                };
            }
            _ => return None,
        }
    }
    if !num.is_empty() {
        total += num.parse::<f64>().ok()?;
    }
    (total.is_finite() && total >= 0.0).then(|| Duration::from_secs_f64(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_have_a_stable_wire_format() {
        let c = Command::Transcript { format: Format::Json, timestamps: None, from_segment: 3, last_secs: Some(60.0) };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v, serde_json::json!({"command": "transcript", "format": "json", "timestamps": null, "from_segment": 3, "last_secs": 60.0}));
        assert_eq!(serde_json::from_value::<Command>(v).unwrap(), c);
        let minimal: Command = serde_json::from_str(r#"{"command":"transcript"}"#).unwrap();
        assert_eq!(minimal, Command::Transcript { format: Format::Text, timestamps: None, from_segment: 0, last_secs: None });
        let rename: Command = serde_json::from_str(r#"{"command":"rename_speaker","speaker":"0","name":"Ann"}"#).unwrap();
        assert_eq!(rename, Command::RenameSpeaker { speaker: "0".into(), name: "Ann".into() });
    }

    #[test]
    fn durations() {
        let secs = |s| parse_duration(s).map(|d| d.as_secs_f64());
        assert_eq!(secs("90"), Some(90.0));
        assert_eq!(secs("90s"), Some(90.0));
        assert_eq!(secs("5m"), Some(300.0));
        assert_eq!(secs("1.5h"), Some(5400.0));
        assert_eq!(secs("1h30m"), Some(5400.0));
        assert_eq!(secs("2m30"), Some(150.0));
        for bad in ["", "m", "5 minutes", "-1", "1..5s"] {
            assert_eq!(secs(bad), None, "{bad}");
        }
    }

    /// An app whose transcript grows by one segment per transcript request.
    struct Fake {
        state: &'static str,
        next: usize,
        calls: usize,
    }

    impl Caller for Fake {
        fn call(&mut self, command: Command) -> impl Future<Output = Reply> + Send {
            self.calls += 1;
            let reply = match command {
                Command::Status => format!(r#"{{"state":"{}"}}"#, self.state),
                _ => {
                    self.next += 1;
                    format!(r#"{{"segments":[],"next_segment":{},"interim":""}}"#, self.next - 1)
                }
            };
            async move { Ok(reply) }
        }
    }

    #[tokio::test]
    async fn waiting_stops_at_new_text_or_when_idle() {
        let mut app = Fake { state: "recording", next: 3, calls: 0 };
        assert_eq!(wait_for_new(&mut app, 3, Duration::from_secs(5)).await, Ok(()));
        assert_eq!(app.calls, 3, "one look, a status, then the new segment");

        let mut idle = Fake { state: "idle", next: 0, calls: 0 };
        let r = tokio::time::timeout(Duration::from_secs(1), wait_for_new(&mut idle, 0, Duration::from_secs(60))).await;
        assert_eq!(r, Ok(Ok(())), "returns right away when idle");
    }
}
