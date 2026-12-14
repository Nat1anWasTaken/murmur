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
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::control::{Command, Control, Format, Reply};

pub const PATH: &str = "/mcp";

const INSTRUCTIONS: &str = "murmur transcribes speech from a microphone in real time. \
Call get_status to see whether it's recording and how much has been transcribed. \
To follow a live transcript, call get_transcript with format \"json\" and pass the returned \
next_segment as from_segment on the next call, so you only get new text. \
Speaker ids (speaker_id) stay the same for a whole transcript; rename_speaker gives one a name.";

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FormatArg {
    /// Paragraphs with speaker names.
    #[default]
    Text,
    /// Paragraphs with bold speaker names.
    Markdown,
    /// Segments with speaker ids, times in seconds, and the in-progress text.
    Json,
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct TranscriptArgs {
    /// Output format: "text" (default), "markdown" or "json".
    #[serde(default)]
    pub format: FormatArg,
    /// Include paragraph start times in text and markdown output. Defaults to
    /// the user's Timestamps setting.
    #[serde(default)]
    pub timestamps: Option<bool>,
    /// JSON only: return segments starting at this index. Pass the
    /// `next_segment` of the previous reply to get only new segments.
    #[serde(default)]
    pub from_segment: usize,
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
        reply(self.control.call(command).await)
    }
}

#[tool_router]
impl Server {
    #[tool(description = "Recording state, active provider, input device, elapsed time, word count and speakers.")]
    async fn get_status(&self) -> Result<CallToolResult, ErrorData> {
        reply(self.control.call(Command::Status).await)
    }

    #[tool(description = "The transcript so far. Use format \"json\" with from_segment to follow a live recording incrementally.")]
    async fn get_transcript(&self, Parameters(a): Parameters<TranscriptArgs>) -> Result<CallToolResult, ErrorData> {
        let format = match a.format {
            FormatArg::Text => Format::Text,
            FormatArg::Markdown => Format::Markdown,
            FormatArg::Json => Format::Json,
        };
        reply(self.control.call(Command::Transcript { format, timestamps: a.timestamps, from_segment: a.from_segment }).await)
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

fn not_found() -> hyper::Response<BoxBody<Bytes, Infallible>> {
    let mut r = hyper::Response::new(Full::new(Bytes::from_static(b"Not found. The MCP endpoint is /mcp.\n")).boxed());
    *r.status_mut() = hyper::StatusCode::NOT_FOUND;
    r
}
