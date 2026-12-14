//! Local control channel for `mur` commands (`mur status`, `mur start`, ...)
//! run in another terminal while the murmur window is open.
//!
//! The window listens on a Unix socket in the config directory, readable
//! only by its owner, or on Windows a named pipe for this user that refuses
//! remote clients. The first window to open keeps it; later ones don't
//! listen. Each line a client sends is one JSON [`Command`]; each line back
//! is a [`Response`]. Commands go through [`Control`] like MCP tool calls,
//! but they come from the user, so MCP's Allow control setting doesn't apply.

use std::io;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::control::{Client, Command, Control, Reply};

/// One request is a short JSON object; anything this long is not one.
const MAX_LINE: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Response {
    Ok(String),
    Error(String),
}

impl From<Reply> for Response {
    fn from(r: Reply) -> Self {
        match r {
            Ok(t) => Response::Ok(t),
            Err(e) => Response::Error(e),
        }
    }
}

pub enum StartError {
    /// Another murmur window is already listening.
    Taken,
    Failed(io::Error),
}

impl StartError {
    /// For a notice in the window.
    pub fn message(&self) -> String {
        match self {
            StartError::Taken => "Another murmur window is open. `mur` commands such as `mur status` go to that one.".into(),
            StartError::Failed(e) => format!("`mur` commands won't reach this window: couldn't listen on {}: {e}", endpoint()),
        }
    }
}

/// Where the window listens, for messages.
#[cfg(unix)]
pub fn endpoint() -> String {
    crate::config::tilde(&unix::path())
}

#[cfg(windows)]
pub fn endpoint() -> String {
    windows::pipe_name()
}

/// The window's side: accepts connections until stopped.
pub struct Listener {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    #[cfg(unix)]
    _socket: unix::Owned,
}

impl Listener {
    /// Starts listening right away, so a failure is reported to the caller.
    #[cfg(unix)]
    pub fn start(control: Control) -> Result<Listener, StartError> {
        let cancel = CancellationToken::new();
        let (listener, socket) = unix::bind(&unix::path())?;
        let task = tokio::spawn(unix::accept(listener, control, cancel.clone()));
        Ok(Listener { cancel, task, _socket: socket })
    }

    /// Starts listening right away, so a failure is reported to the caller.
    #[cfg(windows)]
    pub fn start(control: Control) -> Result<Listener, StartError> {
        let cancel = CancellationToken::new();
        let first = windows::create(&windows::pipe_name(), true)?;
        let task = tokio::spawn(windows::accept(first, control, cancel.clone()));
        Ok(Listener { cancel, task })
    }

    /// Stops listening and closes open connections. On Unix the socket file
    /// is removed when the listener is dropped, here.
    pub fn stop(self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

/// Answers one client's requests, one line each, until it hangs up.
async fn serve<S: AsyncRead + AsyncWrite>(stream: S, control: Control, cancel: CancellationToken) {
    let (r, mut w) = tokio::io::split(stream);
    let mut r = BufReader::new(r);
    let mut line = String::new();
    loop {
        line.clear();
        let mut limited = (&mut r).take(MAX_LINE);
        let read = tokio::select! {
            _ = cancel.cancelled() => return,
            r = limited.read_line(&mut line) => r,
        };
        match read {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let too_long = !line.ends_with('\n') && line.len() as u64 >= MAX_LINE;
        let request = line.trim();
        if request.is_empty() {
            continue;
        }
        let response = if too_long {
            Response::Error("Request too long.".into())
        } else {
            match serde_json::from_str::<Command>(request) {
                Ok(c) => control.call(Client::Cli, c).await.into(),
                Err(e) => Response::Error(format!(
                    "The open murmur window ({}) didn't understand this request: {e}. Run the same version of `mur` as the window.",
                    env!("CARGO_PKG_VERSION")
                )),
            }
        };
        let mut out = serde_json::to_string(&response).unwrap_or_default();
        out.push('\n');
        if w.write_all(out.as_bytes()).await.is_err() || too_long {
            return;
        }
    }
}

pub enum ConnectError {
    /// No murmur window is open.
    NotRunning,
    Io(io::Error),
}

#[cfg(unix)]
type Stream = tokio::net::UnixStream;
#[cfg(windows)]
type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

/// The client's side, for `mur` commands.
pub struct Connection {
    reader: BufReader<ReadHalf<Stream>>,
    writer: WriteHalf<Stream>,
}

pub async fn connect() -> Result<Connection, ConnectError> {
    #[cfg(unix)]
    let stream = unix::connect(&unix::path()).await?;
    #[cfg(windows)]
    let stream = windows::connect(&windows::pipe_name()).await?;
    let (r, w) = tokio::io::split(stream);
    Ok(Connection { reader: BufReader::new(r), writer: w })
}

impl crate::control::Caller for Connection {
    async fn call(&mut self, command: Command) -> Reply {
        Connection::call(self, &command).await.map_err(|e| format!("lost the connection to murmur: {e}"))?
    }
}

impl Connection {
    /// Sends one command and waits for its reply. An `Err` means the
    /// connection failed, for instance because the window was closed.
    pub async fn call(&mut self, command: &Command) -> io::Result<Reply> {
        let mut line = serde_json::to_string(command).map_err(io::Error::other)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        line.clear();
        if self.reader.read_line(&mut line).await? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "murmur closed the connection"));
        }
        match serde_json::from_str(&line).map_err(io::Error::other)? {
            Response::Ok(t) => Ok(Ok(t)),
            Response::Error(e) => Ok(Err(e)),
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use tokio::net::{UnixListener, UnixStream};
    use tokio_util::sync::CancellationToken;

    use super::{ConnectError, StartError, serve};
    use crate::control::Control;

    pub fn path() -> PathBuf {
        crate::config::dir().join("murmur.sock")
    }

    /// The socket file this process created. Dropping it removes the file,
    /// unless another murmur has replaced it since.
    pub struct Owned {
        path: PathBuf,
        id: (u64, u64),
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            if std::fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.id) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    pub fn bind(path: &Path) -> Result<(UnixListener, Owned), StartError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(StartError::Failed)?;
        }
        // A file left by a murmur that crashed refuses connections; one that
        // answers belongs to a window that is still open.
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(StartError::Taken);
        }
        // Bind under a name of our own and make it private before it takes
        // the real name, so nobody else can connect in between.
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        let _ = std::fs::remove_file(&tmp);
        let result = (|| -> io::Result<_> {
            let listener = std::os::unix::net::UnixListener::bind(&tmp)?;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            std::fs::rename(&tmp, path)?;
            let m = std::fs::symlink_metadata(path)?;
            listener.set_nonblocking(true)?;
            Ok((UnixListener::from_std(listener)?, Owned { path: path.to_path_buf(), id: (m.dev(), m.ino()) }))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(StartError::Failed)
    }

    pub async fn accept(listener: UnixListener, control: Control, cancel: CancellationToken) {
        loop {
            let stream = tokio::select! {
                _ = cancel.cancelled() => return,
                r = listener.accept() => match r {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        tracing::warn!("ipc accept: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    }
                },
            };
            tokio::spawn(serve(stream, control.clone(), cancel.child_token()));
        }
    }

    pub async fn connect(path: &Path) -> Result<UnixStream, ConnectError> {
        UnixStream::connect(path).await.map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ConnectError::NotRunning,
            _ => ConnectError::Io(e),
        })
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
    use tokio_util::sync::CancellationToken;

    use super::{ConnectError, StartError, serve};
    use crate::control::Control;

    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_PIPE_BUSY: i32 = 231;

    /// One pipe per user, so two people signed in to one computer each
    /// reach their own window.
    pub fn pipe_name() -> String {
        let user: String = std::env::var("USERNAME")
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        format!(r"\\.\pipe\murmur-{user}")
    }

    /// `first` makes creating fail when the pipe already exists, which means
    /// another window has it.
    pub fn create(name: &str, first: bool) -> Result<NamedPipeServer, StartError> {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create(name)
            .map_err(|e| if first && e.raw_os_error() == Some(ERROR_ACCESS_DENIED) { StartError::Taken } else { StartError::Failed(e) })
    }

    pub async fn accept(mut server: NamedPipeServer, control: Control, cancel: CancellationToken) {
        let name = pipe_name();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                r = server.connect() => if let Err(e) = r {
                    tracing::warn!("ipc accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                },
            }
            // The next client needs a fresh instance before this one is
            // handed off, or it would find the pipe missing.
            let next = match create(&name, false) {
                Ok(s) => s,
                Err(StartError::Failed(e)) => {
                    tracing::warn!("ipc: couldn't create the next pipe instance: {e}");
                    return;
                }
                Err(StartError::Taken) => return,
            };
            let connected = std::mem::replace(&mut server, next);
            tokio::spawn(serve(connected, control.clone(), cancel.child_token()));
        }
    }

    pub async fn connect(name: &str) -> Result<NamedPipeClient, ConnectError> {
        for _ in 0..40 {
            match ClientOptions::new().open(name) {
                Ok(c) => return Ok(c),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => return Err(ConnectError::NotRunning),
                Err(e) => return Err(ConnectError::Io(e)),
            }
        }
        Err(ConnectError::Io(io::Error::new(io::ErrorKind::TimedOut, "murmur's pipe stayed busy")))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::control::Format;

    /// A stand-in for the app's event loop that answers every command.
    fn fake_app() -> Control {
        let (control, mut rx) = Control::channel();
        tokio::spawn(async move {
            while let Some(req) = rx.recv().await {
                assert_eq!(req.from, Client::Cli);
                let reply = match req.command {
                    Command::Status => Ok("{}".to_string()),
                    Command::Clear { force: false } => Err("unsaved".to_string()),
                    c => Ok(format!("{c:?}")),
                };
                let _ = req.reply.send(reply);
            }
        });
        control
    }

    #[tokio::test]
    async fn commands_reach_the_app_and_back() {
        let dir = tempdir();
        let path = dir.join("murmur.sock");
        let (listener, owned) = unix::bind(&path).ok().expect("binds");
        let mode = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600, "only the owner can connect");
        let cancel = CancellationToken::new();
        tokio::spawn(unix::accept(listener, fake_app(), cancel.clone()));

        let stream = unix::connect(&path).await.ok().expect("connects");
        let (r, w) = tokio::io::split(stream);
        let mut conn = Connection { reader: BufReader::new(r), writer: w };
        assert_eq!(conn.call(&Command::Status).await.unwrap(), Ok("{}".into()));
        assert_eq!(conn.call(&Command::Clear { force: false }).await.unwrap(), Err("unsaved".into()));
        let t = Command::Transcript { format: Format::Json, timestamps: None, from_segment: 2, last_secs: None };
        assert!(conn.call(&t).await.unwrap().unwrap().contains("from_segment: 2"), "several requests on one connection");

        assert!(matches!(unix::bind(&path), Err(StartError::Taken)), "a second window doesn't take over");
        cancel.cancel();
        drop(owned);
        assert!(!path.exists(), "the socket file is removed");
        assert!(matches!(unix::connect(&path).await, Err(ConnectError::NotRunning)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_stale_socket_file_is_replaced() {
        let dir = tempdir();
        let path = dir.join("murmur.sock");
        // Left behind by a crash: the file exists but nothing listens.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(matches!(unix::connect(&path).await, Err(ConnectError::NotRunning)));
        let (_listener, _owned) = unix::bind(&path).ok().expect("replaces the stale file");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn bad_requests_get_an_error_line() {
        let (a, b) = tokio::io::duplex(1024);
        tokio::spawn(serve(a, fake_app(), CancellationToken::new()));
        let (r, mut w) = tokio::io::split(b);
        let mut r = BufReader::new(r);
        w.write_all(b"{\"command\":\"dance\"}\n").await.unwrap();
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        let resp: Response = serde_json::from_str(&line).unwrap();
        assert!(matches!(resp, Response::Error(e) if e.contains("didn't understand")), "{line}");
    }

    fn tempdir() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!("murmur-ipc-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
