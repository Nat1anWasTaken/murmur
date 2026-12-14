//! Optional features with their own settings page, such as the MCP server.
//!
//! A feature describes its settings with the same schema as providers, so the
//! settings screen renders it without feature-specific code. It gets
//! [`Feature::apply`] at startup and after each change to its settings, and
//! can put buttons on its page.

pub mod mcp;

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::app::AppEvent;
use crate::control::Control;
use crate::providers::Settings;
use crate::providers::schema::{self, Field};

/// A button under a settings page's fields.
#[derive(Debug, Clone, PartialEq)]
pub struct Button {
    pub id: &'static str,
    /// Shortcut on the settings screen; empty for none.
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
}

impl Button {
    pub const fn new(id: &'static str, key: &'static str, label: &'static str, help: &'static str) -> Self {
        Self { id, key, label, help }
    }
}

/// What the app should do after a feature's button was pressed.
pub enum Outcome {
    /// Show a status message on the page.
    Message(String),
    /// Copy text to the clipboard, then show the message.
    Copy { text: String, message: String },
}

/// Where a feature's state stands, shown in the settings list and page.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Off,
    On(String),
    Failed(String),
}

/// What a running feature can reach.
#[derive(Clone)]
pub struct Context {
    pub control: Control,
    pub events: mpsc::UnboundedSender<AppEvent>,
}

impl Context {
    /// Show a toast in the app.
    pub fn notify(&self, text: impl Into<String>, error: bool) {
        let _ = self.events.send(AppEvent::Notice { text: text.into(), error });
    }
}

pub trait Feature: Send + Sync {
    /// Key of the feature's table in the config file: `[features.<id>]`.
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    /// One line under the page title.
    fn description(&self) -> &'static str;
    fn schema(&self, s: &Settings) -> Vec<Field>;
    /// Fix up values that are invalid after another field changed.
    fn normalize(&self, _s: &mut Settings) {}
    /// Start, stop or reconfigure the feature to match `s`. Called at startup
    /// and after every change to the feature's settings, so it should do
    /// nothing when what it runs already matches.
    fn apply(&self, _s: &Settings, _ctx: &Context) {}
    fn status(&self) -> Status {
        Status::Off
    }
    fn buttons(&self, _s: &Settings) -> Vec<Button> {
        vec![]
    }
    fn press(&self, id: &str, _s: &Settings) -> Result<Outcome, String> {
        Err(format!("Unknown action {id}"))
    }
    /// Stop whatever the feature runs; the app is quitting.
    fn shutdown(&self) {}
}

pub fn registry() -> Vec<Arc<dyn Feature>> {
    vec![Arc::new(mcp::Mcp::default())]
}

pub fn fill(f: &dyn Feature, s: &mut Settings) {
    schema::fill_defaults(&f.schema(s), s);
    f.normalize(s);
    schema::fill_defaults(&f.schema(s), s);
}
