mod app;
mod audio;
mod config;
mod input;
mod providers;
mod transcript;
mod ui;

use std::io::stdout;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, EventStream};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

const HELP: &str = "murmur: real-time transcription in your terminal

Usage: mur [--demo]

  --demo        Try the interface with a scripted conversation (no API key, no mic)
  -h, --help    Show this help
  -V, --version Show the version

Settings, including API keys, are stored in ~/.config/murmur/config.toml
(or $XDG_CONFIG_HOME/murmur). Press , inside the app to edit them.";

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, crossterm::cursor::Show);
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut demo = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--demo" => demo = true,
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("murmur {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}\n\n{HELP}");
                std::process::exit(2);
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

    let providers = providers::registry(demo);
    let (mut cfg, warning) = config::Config::load(&providers);
    if demo {
        cfg.general.insert("provider".into(), "demo".into());
    }

    let (app_tx, mut app_rx) = mpsc::unbounded_channel();
    let (prov_tx, mut prov_rx) = mpsc::unbounded_channel();
    let mut app = app::App::new(cfg, providers, demo, app_tx, prov_tx);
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
    let result = run(&mut terminal, &mut app, &mut app_rx, &mut prov_rx).await;
    app.abort();
    restore_terminal();
    result
}

async fn run(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut app::App,
    app_rx: &mut mpsc::UnboundedReceiver<app::AppEvent>,
    prov_rx: &mut mpsc::UnboundedReceiver<(u64, providers::ProviderEvent)>,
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
