//! Commands from outside the UI (the MCP server, in either transport).
//!
//! The app owns all recording and transcript state on its event loop. Other
//! tasks don't share that state: they send a [`Command`] through a [`Control`]
//! handle and wait for the reply, so every change goes through the same code
//! the keyboard uses.

use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Markdown,
    Json,
}

#[derive(Debug)]
pub enum Command {
    Status,
    Transcript { format: Format, timestamps: Option<bool>, from_segment: usize },
    Start,
    Stop,
    Clear { force: bool },
    RenameSpeaker { speaker: String, name: String },
}

pub type Reply = Result<String, String>;

pub struct Request {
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

    pub async fn call(&self, command: Command) -> Reply {
        let (reply, rx) = oneshot::channel();
        self.tx.send(Request { command, reply }).map_err(|_| "murmur is shutting down".to_string())?;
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
}

#[derive(Debug, Serialize)]
pub struct Speaker {
    pub id: String,
    pub name: String,
}

/// `Command::Transcript` reply in JSON format.
#[derive(Debug, Serialize)]
pub struct Segments {
    pub segments: Vec<Segment>,
    /// Pass this as `from_segment` to get only what's new next time.
    pub next_segment: usize,
    /// Text still being recognized; it may change before it's final.
    pub interim: String,
}

#[derive(Debug, Serialize)]
pub struct Segment {
    pub index: usize,
    pub speaker_id: Option<String>,
    pub speaker: Option<String>,
    pub start: f64,
    pub end: f64,
    pub text: String,
}
