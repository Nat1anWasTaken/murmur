mod app;
mod audio;
mod cli;
mod config;
mod control;
mod features;
mod input;
mod ipc;
mod mcp;
mod providers;
mod recording;
mod skill;
mod transcript;
mod ui;

use std::io::{IsTerminal, stdout};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, EventStream};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

fn help() -> String {
    format!(
        "murmur: real-time transcription in your terminal

Usage: mur [--demo]
       mur <command> [options]
       mur mcp [--demo]
       mur skill install [options] | show

  --demo        Use a scripted conversation (no API key, no mic)
  -h, --help    Show this help
  -V, --version Show the version

Commands control the murmur window open in another terminal:
{commands}
Run `mur <command> --help` for its options.

  mcp           Run as an MCP server for AI agents. See `mur mcp --help` for
                how to connect an agent, the tools, and the HTTP option.
  skill         The murmur agent skill, which teaches agents to read the
                transcript: `mur skill install` installs it with `npx skills`
                (needs Node.js), `mur skill show` prints it.

Settings, including API keys, are stored in ~/.config/murmur/config.toml
(or $XDG_CONFIG_HOME/murmur). Press , inside the app to edit them.",
        commands = cli::help_lines()
    )
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, crossterm::cursor::Show);
}

pub fn registry(demo: bool) -> config::Registry {
    config::Registry { providers: providers::registry(demo), features: features::registry() }
}

/// The MCP settings as saved, for `mur mcp --help` and `mur mcp config`.
fn mcp_setup() -> mcp::Setup {
    let (cfg, _) = config::Config::load(&registry(false));
    let s = cfg.feature(features::mcp::ID);
    let get = |k| providers::schema::get_bool(&s, k);
    mcp::Setup { http_enabled: get("http_enabled"), port: features::mcp::port(&s), allow_control: get("allow_control") }
}

/// Handle `mur mcp ...` arguments that print and exit. Returns whether
/// `--demo` was given otherwise.
fn mcp_args(args: &[String]) -> bool {
    let mut demo = false;
    match args.first().map(String::as_str) {
        Some("config") => {
            let http = match &args[1..] {
                [] => false,
                [a] if a == "--http" => true,
                _ => {
                    eprintln!("usage: mur mcp config [--http]");
                    std::process::exit(2);
                }
            };
            let v = if http { mcp::http_config(mcp_setup().port) } else { mcp::stdio_config() };
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            std::process::exit(0);
        }
        _ => {
            for a in args {
                match a.as_str() {
                    "--demo" => demo = true,
                    "-h" | "--help" => {
                        println!("{}", mcp::help(&mcp_setup()));
                        std::process::exit(0);
                    }
                    other => {
                        eprintln!("unknown argument: {other}\n\nRun `mur mcp --help` for usage.");
                        std::process::exit(2);
                    }
                }
            }
        }
    }
    demo
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| cli::is_command(a)) {
        std::process::exit(cli::run(&args).await);
    }
    if args.first().is_some_and(|a| a == "skill") {
        std::process::exit(skill::run(&args[1..]));
    }
    let mut demo = false;
    let mcp_mode = args.first().is_some_and(|a| a == "mcp");
    if mcp_mode {
        demo = mcp_args(&args[1..]);
    } else {
        for a in &args {
            match a.as_str() {
                "--demo" => demo = true,
                "-h" | "--help" => {
                    println!("{}", help());
                    return Ok(());
                }
                "-V" | "--version" => {
                    println!("murmur {}", env!("CARGO_PKG_VERSION"));
                    return Ok(());
                }
                other => {
                    eprintln!("unknown argument: {other}\n\n{}", help());
                    std::process::exit(2);
                }
            }
        }
    }

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let _ = std::fs::create_dir_all(config::dir());
    let file = tracing_appender::rolling::never(config::dir(), "murmur.log");
    tracing_subscriber::fmt()
        .with_writer(file)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("MURMUR_LOG").unwrap_or_else(|_| concat!(env!("CARGO_CRATE_NAME"), "=info").into()),
        )
        .init();

    let reg = registry(demo);
    let (mut cfg, warning) = config::Config::load(&reg);
    if demo {
        cfg.general.insert("provider".into(), "demo".into());
    }

    let (app_tx, mut app_rx) = mpsc::unbounded_channel();
    let (prov_tx, mut prov_rx) = mpsc::unbounded_channel();
    let (control, mut cmd_rx) = control::Control::channel();
    let mut app = app::App::new(cfg, reg, demo, app_tx.clone(), prov_tx);

    if mcp_mode {
        if let Some(w) = warning {
            tracing::warn!("{w}");
        }
        let allow = providers::schema::get_bool(&app.cfg.feature(features::mcp::ID), "allow_control");
        let server = mcp::Server::new(control, Arc::new(AtomicBool::new(allow)));
        let result = run_mcp(&mut app, server, &mut app_rx, &mut prov_rx, &mut cmd_rx).await;
        app.autosave();
        app.abort();
        return result;
    }

    if let Some(w) = warning {
        app.toast_err(w);
    }
    if !demo && !config::path().exists() {
        // First run: write defaults so the file is there to inspect.
        let _ = app.cfg.save();
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev_hook(info);
    }));

    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let listener = match ipc::Listener::start(control.clone()) {
        Ok(l) => Some(l),
        Err(e) => {
            tracing::warn!("{}", e.message());
            match e {
                ipc::StartError::Taken => app.toast(e.message()),
                ipc::StartError::Failed(_) => app.toast_err(e.message()),
            }
            None
        }
    };
    app.start_features(features::Context { control, events: app_tx });
    let result = run(&mut terminal, &mut app, &mut app_rx, &mut prov_rx, &mut cmd_rx).await;
    app.abort();
    app.stop_features();
    if let Some(l) = listener {
        l.stop();
    }
    restore_terminal();
    result
}

/// `mur mcp`: the same app, driven by MCP commands instead of a terminal.
/// Nothing may write to stdout here; it carries the protocol.
async fn run_mcp(
    app: &mut app::App,
    server: mcp::Server,
    app_rx: &mut mpsc::UnboundedReceiver<app::AppEvent>,
    prov_rx: &mut mpsc::UnboundedReceiver<(u64, providers::ProviderEvent)>,
    cmd_rx: &mut control::CommandRx,
) -> Result<()> {
    tracing::info!("serving MCP on stdio");
    if std::io::stdin().is_terminal() {
        // stderr: stdout carries the protocol.
        eprintln!("{}", mcp::TTY_HINT);
    }
    let mut serve = tokio::spawn(mcp::serve_stdio(server));
    let mut tick = tokio::time::interval(Duration::from_millis(66));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            r = &mut serve => {
                tracing::info!("MCP client disconnected");
                return r?;
            }
            Some(req) = cmd_rx.recv() => app.on_command(req),
            Some(ev) = app_rx.recv() => app.on_app_event(ev),
            Some((id, ev)) = prov_rx.recv() => app.on_provider_event(id, ev),
            _ = tick.tick() => app.on_tick(),
        }
    }
}

async fn run(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut app::App,
    app_rx: &mut mpsc::UnboundedReceiver<app::AppEvent>,
    prov_rx: &mut mpsc::UnboundedReceiver<(u64, providers::ProviderEvent)>,
    cmd_rx: &mut control::CommandRx,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(66));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        terminal.draw(|f| ui::draw(f, app))?;
        tokio::select! {
            ev = events.next() => match ev {
                Some(Ok(ev)) => app.on_term(ev),
                Some(Err(e)) => return Err(e.into()),
                None => break,
            },
            Some(ev) = app_rx.recv() => app.on_app_event(ev),
            Some(req) = cmd_rx.recv() => app.on_command(req),
            Some((id, ev)) = prov_rx.recv() => {
                app.on_provider_event(id, ev);
                // Drain bursts before redrawing.
                while let Ok((id, ev)) = prov_rx.try_recv() {
                    app.on_provider_event(id, ev);
                }
            }
            _ = tick.tick() => app.on_tick(),
        }
        if app.quit {
            break;
        }
    }
    Ok(())
}
