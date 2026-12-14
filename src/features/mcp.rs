//! Settings and lifecycle of the MCP server. The protocol side is in `crate::mcp`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use super::{Button, Context, Feature, Outcome, Status};
use crate::mcp::{self, HttpServer, Server};
use crate::providers::Settings;
use crate::providers::schema::{Field, Kind, get_bool, get_int};

pub const ID: &str = "mcp";
const DEFAULT_PORT: i64 = 7337;

const COPY_HTTP: Button = Button::new(
    "copy_http",
    "c",
    "Copy HTTP config",
    "Copies an mcpServers entry that connects to this window. Agents then see the same live transcript.",
);
const COPY_STDIO: Button = Button::new(
    "copy_stdio",
    "s",
    "Copy stdio config",
    "Copies an mcpServers entry that runs `mur mcp`. The agent starts its own murmur, which records without a window.",
);

#[derive(Default)]
pub struct Mcp {
    state: Mutex<State>,
    allow_control: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    http: Option<HttpServer>,
    /// The last failed start. Other changes on the page don't retry it;
    /// turning the server off and on, or a new port, does.
    failed: Option<(u16, String)>,
}

fn port(s: &Settings) -> u16 {
    get_int(s, "http_port").clamp(1, 65535) as u16
}

impl Feature for Mcp {
    fn id(&self) -> &'static str {
        ID
    }

    fn name(&self) -> &'static str {
        "MCP server"
    }

    fn description(&self) -> &'static str {
        "Lets AI agents read the transcript and control recording"
    }

    fn schema(&self, _s: &Settings) -> Vec<Field> {
        vec![
            Field::new(
                "http_enabled",
                "HTTP server",
                "While murmur is open, serve MCP at http://127.0.0.1:<port>/mcp. Only programs on this computer can connect.",
                Kind::Bool { default: false },
            ),
            Field::new(
                "http_port",
                "Port",
                "Port for the HTTP server. Change it if another program already uses it.",
                Kind::Int { default: DEFAULT_PORT, min: 1024, max: 65535, step: 1 },
            ),
            Field::new(
                "allow_control",
                "Allow control",
                "Let MCP clients start and stop recording, clear the transcript and rename speakers. When off, they can only read.",
                Kind::Bool { default: true },
            ),
        ]
    }

    fn apply(&self, s: &Settings, ctx: &Context) {
        self.allow_control.store(get_bool(s, "allow_control"), Ordering::Relaxed);
        let want = get_bool(s, "http_enabled").then(|| port(s));
        let mut st = self.state.lock().unwrap();
        let running = st.http.as_ref().map(|h| h.addr.port());
        let same_failure = running.is_none() && st.failed.as_ref().map(|(p, _)| *p) == want;
        if running == want || same_failure {
            return;
        }
        if let Some(h) = st.http.take() {
            h.stop();
        }
        st.failed = None;
        let Some(port) = want else { return };
        match HttpServer::start(port, Server::new(ctx.control.clone(), self.allow_control.clone())) {
            Ok(h) => st.http = Some(h),
            Err(e) => {
                let msg = if e.kind() == std::io::ErrorKind::AddrInUse {
                    format!("Port {port} is already in use. Pick another port for the MCP server.")
                } else {
                    format!("Couldn't start the MCP server on port {port}: {e}")
                };
                ctx.notify(msg.clone(), true);
                st.failed = Some((port, msg));
            }
        }
    }

    fn status(&self) -> Status {
        let st = self.state.lock().unwrap();
        match (&st.http, &st.failed) {
            (Some(h), _) => Status::On(format!("Listening on {}", h.url())),
            (None, Some((_, e))) => Status::Failed(e.clone()),
            (None, None) => Status::Off,
        }
    }

    fn buttons(&self, _s: &Settings) -> Vec<Button> {
        vec![COPY_HTTP, COPY_STDIO]
    }

    fn press(&self, id: &str, s: &Settings) -> Result<Outcome, String> {
        let config = match id {
            "copy_http" => json!({ "mcpServers": { "murmur": { "type": "http", "url": mcp::url(port(s)) } } }),
            "copy_stdio" => {
                let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "mur".into());
                json!({ "mcpServers": { "murmur": { "command": exe, "args": ["mcp"] } } })
            }
            _ => return Err(format!("Unknown action {id}")),
        };
        let mut message = "Copied. Paste it into your MCP client's config.".to_string();
        if id == "copy_http" && !get_bool(s, "http_enabled") {
            message.push_str(" Turn on HTTP server above so it can connect.");
        }
        Ok(Outcome::Copy { text: serde_json::to_string_pretty(&config).unwrap_or_default(), message })
    }

    fn shutdown(&self) {
        if let Some(h) = self.state.lock().unwrap().http.take() {
            h.stop();
        }
    }
}
