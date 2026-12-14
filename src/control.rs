//! Commands from outside the UI: the MCP server (in either transport) and
//! `mur` commands run in another terminal (see `crate::ipc`).
//!
//! The app owns all recording and transcript state on its event loop. Other
//! tasks don't share that state: they send a [`Command`] through a [`Control`]
//! handle and wait for the reply, so every change goes through the same code
//! the keyboard uses.

use rmcp::schemars;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_have_a_stable_wire_format() {
        let c = Command::Transcript { format: Format::Json, timestamps: None, from_segment: 3 };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v, serde_json::json!({"command": "transcript", "format": "json", "timestamps": null, "from_segment": 3}));
        assert_eq!(serde_json::from_value::<Command>(v).unwrap(), c);
        let minimal: Command = serde_json::from_str(r#"{"command":"transcript"}"#).unwrap();
        assert_eq!(minimal, Command::Transcript { format: Format::Text, timestamps: None, from_segment: 0 });
        let rename: Command = serde_json::from_str(r#"{"command":"rename_speaker","speaker":"0","name":"Ann"}"#).unwrap();
        assert_eq!(rename, Command::RenameSpeaker { speaker: "0".into(), name: "Ann".into() });
    }
}
