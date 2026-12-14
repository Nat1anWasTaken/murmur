//! MCP (Model Context Protocol) server: lets AI agents read the transcript and
//! control recording.
//!
//! One set of tools, two transports:
//! - Streamable HTTP at `http://127.0.0.1:<port>/mcp`, served by the TUI while
//!   it's open (Settings → Features → MCP server). Agents see the same live
//!   transcript as the window.
//! - stdio, with `mur mcp`. An MCP client starts murmur as a subprocess; it
//!   records on its own, without a window.
//!
//! Tools never touch app state directly: they send a [`Command`] over
//! [`Control`] and the app's event loop runs it.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::control::{Caller, Client, Command, Control, Format, Reply, wait_for_new};

pub const PATH: &str = "/mcp";

const INSTRUCTIONS: &str = "murmur transcribes speech from a microphone or system audio in real time. \
Call get_status to see whether it's recording and how much has been transcribed. \
For questions about what was just said, call get_transcript with last_seconds (for example 300 for \
the last five minutes) instead of reading everything. \
To follow a live transcript, call get_transcript with format \"json\" and pass the returned \
next_segment as from_segment on the next call, so you only get new text; add wait_seconds to wait \
for that text instead of polling. \
Speaker ids (speaker_id) stay the same for a whole transcript; rename_speaker gives one a name. \
Speech recognition can mishear names, numbers and jargon.";

/// The longest `wait_seconds` honored, to stay under clients' tool timeouts.
const MAX_WAIT_SECS: f64 = 300.0;

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct TranscriptArgs {
    /// Output format: "text" (default), "markdown" or "json".
    #[serde(default)]
    pub format: Format,
    /// Include paragraph start times in text and markdown output. Defaults to
    /// the user's Timestamps setting.
    #[serde(default)]
    pub timestamps: Option<bool>,
    /// Return segments starting at this index. Pass the `next_segment` of
    /// the previous JSON reply to get only new segments.
    #[serde(default)]
    pub from_segment: usize,
    /// Only segments that end in the last this many seconds of recording,
    /// such as 300 for the last five minutes.
    #[serde(default)]
    pub last_seconds: Option<f64>,
    /// First wait up to this many seconds (at most 300) until there is a
    /// segment at from_segment or later. Returns sooner when one arrives or
    /// when nothing is recording. Use it to follow a recording without polling.
    #[serde(default)]
    pub wait_seconds: Option<f64>,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ClearArgs {
    /// Clear even if the transcript hasn't been saved. The text can't be recovered.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RenameArgs {
    /// The speaker's `speaker_id` from get_status or a JSON transcript.
    pub speaker_id: String,
    /// New display name. Empty resets it to "Speaker N".
    pub name: String,
}

#[derive(Clone)]
pub struct Server {
    control: Control,
    /// Whether tools that change anything may run. Shared with the feature so
    /// a settings change applies to connected clients right away.
    allow_control: Arc<AtomicBool>,
    #[allow(dead_code, reason = "read by the tool_handler macro")]
    tool_router: ToolRouter<Self>,
}

struct McpCaller(Control);

impl Caller for McpCaller {
    fn call(&mut self, command: Command) -> impl Future<Output = Reply> + Send {
        let control = self.0.clone();
        async move { control.call(Client::Mcp, command).await }
    }
}

fn reply(r: Reply) -> Result<CallToolResult, ErrorData> {
    Ok(match r {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e)]),
    })
}

impl Server {
    pub fn new(control: Control, allow_control: Arc<AtomicBool>) -> Self {
        Self { control, allow_control, tool_router: Self::tool_router() }
    }

    async fn control(&self, command: Command) -> Result<CallToolResult, ErrorData> {
        if !self.allow_control.load(Ordering::Relaxed) {
            return reply(Err("The user has turned off control by MCP clients in murmur (Settings → Features → MCP server → \
                              Allow control). Reading the transcript still works."
                .into()));
        }
        reply(self.control.call(Client::Mcp, command).await)
    }
}

#[tool_router]
impl Server {
    #[tool(description = "Recording state, active provider, input device, elapsed time, word count and speakers.")]
    async fn get_status(&self) -> Result<CallToolResult, ErrorData> {
        reply(self.control.call(Client::Mcp, Command::Status).await)
    }

    #[tool(description = "The transcript so far. last_seconds limits it to what was said recently. Use format \"json\" with \
                          from_segment, and optionally wait_seconds, to follow a live recording incrementally.")]
    async fn get_transcript(&self, Parameters(a): Parameters<TranscriptArgs>) -> Result<CallToolResult, ErrorData> {
        if let Some(wait) = a.wait_seconds.filter(|w| w.is_finite() && *w > 0.0) {
            let wait = Duration::from_secs_f64(wait.min(MAX_WAIT_SECS));
            if let Err(e) = wait_for_new(&mut McpCaller(self.control.clone()), a.from_segment, wait).await {
                return reply(Err(e));
            }
        }
        let command = Command::Transcript { format: a.format, timestamps: a.timestamps, from_segment: a.from_segment, last_secs: a.last_seconds };
        reply(self.control.call(Client::Mcp, command).await)
    }

    #[tool(description = "Start recording from the microphone and transcribing. New text is added to the current transcript.")]
    async fn start_recording(&self) -> Result<CallToolResult, ErrorData> {
        self.control(Command::Start).await
    }

    #[tool(description = "Stop recording. The provider finishes the last words before the session ends.")]
    async fn stop_recording(&self) -> Result<CallToolResult, ErrorData> {
        self.control(Command::Stop).await
    }

    #[tool(description = "Delete the transcript. Refuses when it has unsaved text unless force is true.")]
    async fn clear_transcript(&self, Parameters(a): Parameters<ClearArgs>) -> Result<CallToolResult, ErrorData> {
        self.control(Command::Clear { force: a.force }).await
    }

    #[tool(description = "Give a speaker a display name for the whole transcript.")]
    async fn rename_speaker(&self, Parameters(a): Parameters<RenameArgs>) -> Result<CallToolResult, ErrorData> {
        self.control(Command::RenameSpeaker { speaker: a.speaker_id, name: a.name }).await
    }
}

#[tool_handler]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("murmur", env!("CARGO_PKG_VERSION")).with_title("murmur"))
            .with_instructions(INSTRUCTIONS)
    }
}

/// Serve on stdin/stdout until the client disconnects.
pub async fn serve_stdio(server: Server) -> anyhow::Result<()> {
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}

/// The HTTP transport, listening on loopback only.
pub struct HttpServer {
    pub addr: SocketAddr,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl HttpServer {
    /// Binds right away, so a busy port is reported to the caller.
    pub fn start(port: u16, server: Server) -> std::io::Result<HttpServer> {
        let std_listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))?;
        std_listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(std_listener)?;
        let addr = listener.local_addr()?;
        let cancel = CancellationToken::new();
        // The default config only accepts loopback Host headers, which keeps
        // web pages from reaching the server through DNS rebinding.
        let config = StreamableHttpServerConfig::default().with_cancellation_token(cancel.child_token());
        let service = StreamableHttpService::new(move || Ok(server.clone()), Arc::new(LocalSessionManager::default()), config);
        let stop = cancel.clone();
        let task = tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    _ = stop.cancelled() => break,
                    r = listener.accept() => match r {
                        Ok((stream, _)) => stream,
                        Err(e) => {
                            tracing::warn!("mcp accept: {e}");
                            continue;
                        }
                    },
                };
                let service = service.clone();
                let stop = stop.clone();
                tokio::spawn(async move {
                    let handler = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let mut service = service.clone();
                        async move {
                            if req.uri().path() != PATH {
                                return Ok::<_, Infallible>(not_found());
                            }
                            tower_service::Service::call(&mut service, req).await
                        }
                    });
                    let conn = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), handler);
                    // Stopping the server drops open connections, SSE streams included.
                    tokio::select! {
                        r = conn => if let Err(e) = r { tracing::debug!("mcp connection: {e}") },
                        _ = stop.cancelled() => {}
                    }
                });
            }
        });
        tracing::info!("MCP server listening on http://{addr}{PATH}");
        Ok(HttpServer { addr, cancel, task })
    }

    pub fn url(&self) -> String {
        url(self.addr.port())
    }

    pub fn stop(self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

pub fn url(port: u16) -> String {
    format!("http://127.0.0.1:{port}{PATH}")
}

/// This binary's absolute path, for configs that start `mur mcp`.
pub fn exe() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "mur".into())
}

/// An `mcpServers` entry that starts `mur mcp` over stdio.
pub fn stdio_config() -> Value {
    json!({ "mcpServers": { "murmur": { "command": exe(), "args": ["mcp"] } } })
}

/// An `mcpServers` entry that connects to the open window over HTTP.
pub fn http_config(port: u16) -> Value {
    json!({ "mcpServers": { "murmur": { "type": "http", "url": url(port) } } })
}

/// Tool names and descriptions in a stable order, straight from the router
/// so the help can't drift from what the server offers.
pub fn tools() -> Vec<(String, String)> {
    const ORDER: [&str; 6] = ["get_status", "get_transcript", "start_recording", "stop_recording", "clear_transcript", "rename_speaker"];
    let mut v: Vec<(String, String)> = Server::tool_router()
        .list_all()
        .into_iter()
        .map(|t| (t.name.to_string(), t.description.map(|d| d.to_string()).unwrap_or_default()))
        .collect();
    v.sort_by_key(|(n, _)| ORDER.iter().position(|o| o == n).unwrap_or(ORDER.len()));
    v
}

/// What the saved settings say, for the help text.
pub struct Setup {
    pub http_enabled: bool,
    pub port: u16,
    pub allow_control: bool,
}

/// `mur mcp --help`. Written so an agent that has only the binary can
/// connect itself without reading the README.
pub fn help(setup: &Setup) -> String {
    let exe = exe();
    let exe_sh = if exe.contains(char::is_whitespace) { format!("\"{exe}\"") } else { exe.clone() };
    let on = |b: bool| if b { "on" } else { "off" };
    let mut tool_list = String::new();
    for (name, desc) in tools() {
        tool_list.push_str(&format!("  {name}\n"));
        for line in wrap(&desc, 72) {
            tool_list.push_str(&format!("      {line}\n"));
        }
    }
    format!(
        "mur mcp: let AI agents read and control murmur over MCP (Model Context Protocol)

Usage: mur mcp [--demo]          Serve MCP on stdin/stdout. An MCP client starts this;
                                 it waits for JSON-RPC and prints nothing for people.
       mur mcp config [--http]   Print an mcpServers entry (JSON) for this computer
       mur mcp --help            Show this help

There are two ways to connect. Pick one.

stdio: the client starts its own murmur, which records without a window. Its
transcript is separate from any murmur window that is open.
    claude mcp add murmur -- {exe_sh} mcp
    mur mcp config                  (JSON for other clients)

HTTP: the client connects to the open murmur window and sees the same live
transcript. Needs murmur running, with Settings → Features → MCP server →
HTTP server turned on (now {http}, port {port}).
    claude mcp add --transport http murmur {url}
    mur mcp config --http

Tools:
{tool_list}
Allow control (same settings page, now {control}) lets clients start and stop
recording, clear the transcript and rename speakers. When off, they can only
read. Recording needs an API key for the provider chosen in murmur's settings,
or its environment variable; with --demo, a scripted conversation needs none.

Settings are stored in {cfg}.",
        http = on(setup.http_enabled),
        port = setup.port,
        url = url(setup.port),
        control = on(setup.allow_control),
        cfg = crate::config::tilde(&crate::config::path()),
    )
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![];
    let mut cur = String::new();
    for w in text.split_whitespace() {
        if !cur.is_empty() && cur.len() + 1 + w.len() > width {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(w);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Shown on stderr when `mur mcp` runs in a terminal, where it would
/// otherwise look stuck while it waits for a client.
pub const TTY_HINT: &str = "mur mcp is an MCP server on stdin/stdout, meant to be started by an MCP client.
It is now waiting for JSON-RPC input. Press Ctrl+C to quit.
To connect an agent, see `mur mcp --help`, or print a config with `mur mcp config`.";

fn not_found() -> hyper::Response<BoxBody<Bytes, Infallible>> {
    let mut r = hyper::Response::new(Full::new(Bytes::from_static(b"Not found. The MCP endpoint is /mcp.\n")).boxed());
    *r.status_mut() = hyper::StatusCode::NOT_FOUND;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_lists_every_tool_and_both_transports() {
        let names: Vec<String> = tools().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["get_status", "get_transcript", "start_recording", "stop_recording", "clear_transcript", "rename_speaker"]);
        let h = help(&Setup { http_enabled: false, port: 7400, allow_control: true });
        for n in &names {
            assert!(h.contains(&format!("  {n}\n")), "help is missing {n}");
        }
        assert!(h.contains("http://127.0.0.1:7400/mcp"));
        assert!(h.contains(" mcp\n"), "has the stdio claude mcp add line");
    }

    #[test]
    fn configs_are_mcp_servers_entries() {
        assert_eq!(http_config(7337)["mcpServers"]["murmur"]["url"], "http://127.0.0.1:7337/mcp");
        assert_eq!(stdio_config()["mcpServers"]["murmur"]["args"][0], "mcp");
    }
}
