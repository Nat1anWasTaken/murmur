//! `mur status`, `mur transcript`, `mur start`, ...: control the murmur
//! window that is open in another terminal. These are the MCP tools for
//! people and scripts; they reach the window through `crate::ipc`.

use std::io::Write;
use std::time::Duration;

use serde_json::Value;

use crate::app::fmt_num;
use crate::control::{Command, Format, Segments, parse_duration, wait_for_new};
use crate::ipc::{self, ConnectError, Connection};
use crate::transcript::{ExportStream, clock};

/// `mur <command>` names, as the main help lists them.
pub const COMMANDS: [&str; 6] = ["status", "transcript", "start", "stop", "clear", "rename-speaker"];

pub fn is_command(arg: &str) -> bool {
    COMMANDS.contains(&arg)
}

/// How often `--follow` asks for new text.
const POLL: Duration = Duration::from_millis(500);

const STATUS_HELP: &str = "Usage: mur status [--json]

Show whether the open murmur window is recording, with its provider, input
device, elapsed time, word count and speakers.

  --json    Print the full status as JSON";

const TRANSCRIPT_HELP: &str = "Usage: mur transcript [options]

Print the transcript of the open murmur window.

  --format FORMAT    text (default), markdown, or json: segments with
                     speaker ids, times in seconds and the in-progress text
  --json             Same as --format json
  --timestamps       Start each paragraph with its time
  --no-timestamps    Leave the times out
                     (without either, murmur's Timestamps setting decides)
  --last DURATION    Only what was said in the last DURATION of recording,
                     such as 90s, 5m or 1h30m
  --from-segment N   Start at segment N. JSON replies give the next one to
                     ask for as next_segment.
  --wait DURATION    First wait until there's text from --from-segment on,
                     or DURATION passes, or recording stops. For following
                     a recording with a command that exits.
  -f, --follow       Keep printing new text as it's transcribed, until
                     Ctrl+C or the window closes. With json, prints one
                     segment per line (JSON Lines).";

const START_HELP: &str = "Usage: mur start

Start recording in the open murmur window. New text is added to the current
transcript.";

const STOP_HELP: &str = "Usage: mur stop

Stop recording. The provider finishes the last words before the session ends.";

const CLEAR_HELP: &str = "Usage: mur clear [--force]

Delete the transcript. If it has unsaved text, this refuses unless --force
is given; the text can't be recovered.";

const RENAME_HELP: &str = "Usage: mur rename-speaker <speaker-id> <name>

Show a speaker under a name for the whole transcript. `mur status` lists the
speaker ids. An empty name (\"\") goes back to \"Speaker N\".";

const NOT_RUNNING: &str = "mur: murmur isn't open. Start it with `mur` in another terminal; `mur status`
and the other commands control that window.";

#[derive(Debug, PartialEq)]
enum Parsed {
    Help(&'static str),
    /// Print the status in a readable form.
    Status,
    /// Send the command and print its reply as it is.
    Once(Command),
    /// `mur transcript`, after waiting for new text if `wait` is set.
    Transcript {
        command: Command,
        wait: Option<Duration>,
    },
    Follow {
        format: Format,
        timestamps: Option<bool>,
        from_segment: usize,
        last_secs: Option<f64>,
    },
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let (name, rest) = args.split_first().ok_or("no command")?;
    let help = match name.as_str() {
        "status" => STATUS_HELP,
        "transcript" => TRANSCRIPT_HELP,
        "start" => START_HELP,
        "stop" => STOP_HELP,
        "clear" => CLEAR_HELP,
        "rename-speaker" => RENAME_HELP,
        other => return Err(format!("unknown command: {other}")),
    };
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(Parsed::Help(help));
    }
    let unknown = |a: &str| Err(format!("unknown argument for `mur {name}`: {a}"));
    match name.as_str() {
        "status" => match rest {
            [] => Ok(Parsed::Status),
            [a] if a == "--json" => Ok(Parsed::Once(Command::Status)),
            [a, ..] => unknown(a),
        },
        "start" | "stop" => match rest {
            [] if name == "start" => Ok(Parsed::Once(Command::Start)),
            [] => Ok(Parsed::Once(Command::Stop)),
            [a, ..] => unknown(a),
        },
        "clear" => match rest {
            [] => Ok(Parsed::Once(Command::Clear { force: false })),
            [a] if a == "--force" => Ok(Parsed::Once(Command::Clear { force: true })),
            [a, ..] => unknown(a),
        },
        "rename-speaker" => match rest {
            [speaker, name @ ..] if !name.is_empty() => Ok(Parsed::Once(Command::RenameSpeaker { speaker: speaker.clone(), name: name.join(" ") })),
            _ => Err("expected a speaker id and a name".into()),
        },
        _ => parse_transcript(rest),
    }
}

fn parse_transcript(args: &[String]) -> Result<Parsed, String> {
    let mut format = Format::Text;
    let mut timestamps = None;
    let mut follow = false;
    let mut from = None;
    let mut last = None;
    let mut wait = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned()).ok_or(format!("{flag} needs a value"));
        match flag {
            "--format" => {
                let v = value()?;
                format = Format::parse(&v).ok_or(format!("unknown format: {v} (use text, markdown or json)"))?;
            }
            "--json" => format = Format::Json,
            "--timestamps" => timestamps = Some(true),
            "--no-timestamps" => timestamps = Some(false),
            "-f" | "--follow" => follow = true,
            "--from-segment" => {
                let v = value()?;
                from = Some(v.parse::<usize>().map_err(|_| format!("--from-segment needs a number, not {v}"))?);
            }
            "--last" | "--wait" => {
                let v = value()?;
                let d = parse_duration(&v).ok_or(format!("{flag} needs a duration such as 90s, 5m or 1h, not {v}"))?;
                if flag == "--last" {
                    last = Some(d.as_secs_f64());
                } else {
                    wait = Some(d);
                }
            }
            other => return Err(format!("unknown argument for `mur transcript`: {other}")),
        }
    }
    let from_segment = from.unwrap_or(0);
    if follow {
        if wait.is_some() {
            return Err("--wait and --follow don't go together: --follow already waits".into());
        }
        return Ok(Parsed::Follow { format, timestamps, from_segment, last_secs: last });
    }
    Ok(Parsed::Transcript { command: Command::Transcript { format, timestamps, from_segment, last_secs: last }, wait })
}

/// Runs `mur <command> ...` and returns the exit code.
pub async fn run(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(Parsed::Help(h)) => {
            println!("{h}");
            return 0;
        }
        Ok(p) => p,
        Err(e) => {
            eprintln!("mur: {e}\n\nRun `mur {} --help` for usage.", args[0]);
            return 2;
        }
    };
    let mut conn = match ipc::connect().await {
        Ok(c) => c,
        Err(ConnectError::NotRunning) => {
            eprintln!("{NOT_RUNNING}");
            return 1;
        }
        Err(ConnectError::Io(e)) => {
            eprintln!("mur: couldn't reach murmur at {}: {e}", ipc::endpoint());
            return 1;
        }
    };
    match parsed {
        Parsed::Help(_) => unreachable!("handled above"),
        Parsed::Status => match call(&mut conn, &Command::Status).await {
            Ok(json) => match serde_json::from_str::<Value>(&json) {
                Ok(v) => {
                    print!("{}", format_status(&v));
                    0
                }
                Err(_) => {
                    println!("{json}");
                    0
                }
            },
            Err(code) => code,
        },
        Parsed::Transcript { command, wait } => {
            if let (Some(wait), Command::Transcript { from_segment, .. }) = (wait, &command)
                && let Err(e) = wait_for_new(&mut conn, *from_segment, wait).await
            {
                eprintln!("mur: {e}");
                return 1;
            }
            match call(&mut conn, &command).await {
                Ok(text) if text.is_empty() => {
                    if let Command::Transcript { from_segment, last_secs, .. } = command {
                        match (last_secs, from_segment) {
                            (Some(_), _) => eprintln!("mur: nothing was transcribed in that time."),
                            (None, 0) => eprintln!("mur: the transcript is empty."),
                            (None, n) => eprintln!("mur: nothing from segment {n} on."),
                        }
                    }
                    0
                }
                Ok(text) => {
                    print!("{text}");
                    if !text.ends_with('\n') {
                        println!();
                    }
                    0
                }
                Err(code) => code,
            }
        }
        Parsed::Once(command) => match call(&mut conn, &command).await {
            Ok(text) if text.is_empty() => 0,
            Ok(text) => {
                print!("{text}");
                if !text.ends_with('\n') {
                    println!();
                }
                0
            }
            Err(code) => code,
        },
        Parsed::Follow { format, timestamps, from_segment, last_secs } => {
            let from = match last_secs {
                // Ask which segment the time starts at, then follow from there.
                Some(secs) => {
                    let command = Command::Transcript { format: Format::Json, timestamps: None, from_segment, last_secs: Some(secs) };
                    match call(&mut conn, &command).await.map(|json| serde_json::from_str::<Segments>(&json)) {
                        Ok(Ok(page)) => page.segments.first().map(|s| s.index).unwrap_or(page.next_segment),
                        Ok(Err(e)) => {
                            eprintln!("mur: unexpected reply from murmur: {e}");
                            return 1;
                        }
                        Err(code) => return code,
                    }
                }
                None => from_segment,
            };
            follow(&mut conn, format, timestamps, from).await
        }
    }
}

/// Sends one command. On failure, prints why and returns the exit code.
async fn call(conn: &mut Connection, command: &Command) -> Result<String, i32> {
    match conn.call(command).await {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(e)) => {
            eprintln!("mur: {e}");
            Err(1)
        }
        Err(e) => {
            eprintln!("mur: lost the connection to murmur: {e}");
            Err(1)
        }
    }
}

/// `mur transcript --follow`: prints what's there, then new final segments
/// as they arrive. In-progress text isn't printed, since it can still change.
async fn follow(conn: &mut Connection, format: Format, timestamps: Option<bool>, from: usize) -> i32 {
    let timestamps = match timestamps {
        Some(t) => t,
        None => match call(conn, &Command::Status).await {
            Ok(json) => serde_json::from_str::<Value>(&json).ok().and_then(|v| v["timestamps"].as_bool()).unwrap_or(true),
            Err(code) => return code,
        },
    };
    let mut stream = ExportStream::new(format == Format::Markdown, timestamps);
    let code = tokio::select! {
        code = follow_loop(conn, format, timestamps, from, &mut stream) => code,
        _ = tokio::signal::ctrl_c() => 0,
    };
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(stream.finish().as_bytes());
    let _ = out.flush();
    code
}

async fn follow_loop(conn: &mut Connection, format: Format, timestamps: bool, mut next: usize, stream: &mut ExportStream) -> i32 {
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let command = Command::Transcript { format: Format::Json, timestamps: None, from_segment: next, last_secs: None };
        let reply = match conn.call(&command).await {
            Ok(Ok(json)) => json,
            Ok(Err(e)) => {
                eprintln!("mur: {e}");
                return 1;
            }
            Err(_) => {
                // Closing the window ends the follow; that's not an error.
                print!("{}", stream.finish());
                eprintln!("mur: murmur was closed.");
                *stream = ExportStream::new(format == Format::Markdown, timestamps);
                return 0;
            }
        };
        let Ok(page) = serde_json::from_str::<Segments>(&reply) else {
            eprintln!("mur: unexpected reply from murmur: {reply}");
            return 1;
        };
        if page.next_segment < next {
            // Fewer segments than before: the transcript was cleared. A
            // blank line keeps the new one apart from the old.
            let gap = if stream.finish().is_empty() { "" } else { "\n\n" };
            print!("{gap}");
            let _ = std::io::stdout().flush();
            eprintln!("mur: the transcript was cleared.");
            *stream = ExportStream::new(format == Format::Markdown, timestamps);
            next = 0;
            continue;
        }
        let mut out = std::io::stdout().lock();
        for s in &page.segments {
            let text = if format == Format::Json {
                serde_json::to_string(s).unwrap_or_default() + "\n"
            } else {
                stream.push(s.speaker_id.as_deref(), s.speaker.as_deref(), &s.text, s.start, s.end)
            };
            if out.write_all(text.as_bytes()).is_err() {
                // Nobody reads the output any more (for instance `| head`).
                return 0;
            }
        }
        let _ = out.flush();
        next = page.next_segment;
    }
}

/// `mur status` for people. Reads the JSON loosely, so a window of another
/// version still gets a readable answer.
fn format_status(v: &Value) -> String {
    let str_of = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let num = |k: &str| v[k].as_u64().unwrap_or(0) as usize;
    let mut rows: Vec<(&str, String)> = vec![];

    let state = str_of("state");
    let elapsed = v["elapsed_secs"].as_f64().unwrap_or(0.0);
    rows.push(("State", if state == "idle" || state.is_empty() { "idle".into() } else { format!("{state}, {}", clock(elapsed)) }));

    let summary = str_of("provider_summary");
    let provider = str_of("provider_name");
    rows.push(("Provider", if summary.is_empty() { provider } else { format!("{provider} ({summary})") }));
    rows.push(("Device", str_of("device")));

    let segments = num("segments");
    let transcript = if segments == 0 {
        "empty".to_string()
    } else {
        let words = num("words");
        let mut t = format!("{} word{}", fmt_num(words), if words == 1 { "" } else { "s" });
        let saved = v["saved_path"].as_str();
        match (v["unsaved"].as_bool().unwrap_or(false), saved) {
            (true, Some(p)) => t.push_str(&format!(", changed since it was saved to {p}")),
            (true, None) => t.push_str(", not saved"),
            (false, Some(p)) => t.push_str(&format!(", saved to {p}")),
            (false, None) => {}
        }
        t
    };
    rows.push(("Transcript", transcript));

    let speakers: Vec<String> = v["speakers"]
        .as_array()
        .map(|a| a.iter().map(|s| format!("{} ({})", s["name"].as_str().unwrap_or("?"), s["id"].as_str().unwrap_or("?"))).collect())
        .unwrap_or_default();
    let speakers = match (speakers.is_empty(), v["speaker_labels"].as_str()) {
        (false, _) => speakers.join(", "),
        (true, Some("off")) => "speaker labels are off".into(),
        (true, Some("unsupported")) => "this provider doesn't label speakers".into(),
        (true, _) => "none yet".into(),
    };
    rows.push(("Speakers", speakers));

    let width = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    rows.iter().map(|(k, val)| format!("{k:<width$}  {val}\n")).collect()
}

/// For `mur --help`.
pub fn help_lines() -> &'static str {
    "  status          Recording state, provider, device, word count and speakers
  transcript      Print the transcript, or its last minutes with --last;
                  --follow keeps printing new text
  start, stop     Start or stop recording
  clear           Delete the transcript (--force if it isn't saved)
  rename-speaker  Give a speaker a name"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Parsed, String> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn every_command_parses_and_has_help() {
        for c in COMMANDS {
            assert!(matches!(p(&[c, "--help"]), Ok(Parsed::Help(h)) if h.contains(&format!("mur {c}"))), "{c}");
            assert!(help_lines().contains(c), "mur --help lists {c}");
        }
        assert_eq!(p(&["status"]), Ok(Parsed::Status));
        assert_eq!(p(&["status", "--json"]), Ok(Parsed::Once(Command::Status)));
        assert_eq!(p(&["start"]), Ok(Parsed::Once(Command::Start)));
        assert_eq!(p(&["stop"]), Ok(Parsed::Once(Command::Stop)));
        assert_eq!(p(&["clear"]), Ok(Parsed::Once(Command::Clear { force: false })));
        assert_eq!(p(&["clear", "--force"]), Ok(Parsed::Once(Command::Clear { force: true })));
        assert!(p(&["stop", "now"]).is_err());
    }

    #[test]
    fn transcript_options() {
        let once = |format, timestamps, from_segment| {
            Ok(Parsed::Transcript { command: Command::Transcript { format, timestamps, from_segment, last_secs: None }, wait: None })
        };
        assert_eq!(p(&["transcript"]), once(Format::Text, None, 0));
        assert_eq!(p(&["transcript", "--format", "markdown", "--no-timestamps"]), once(Format::Markdown, Some(false), 0));
        assert_eq!(p(&["transcript", "--format=json", "--from-segment", "4"]), once(Format::Json, None, 4));
        assert_eq!(p(&["transcript", "--json", "--timestamps"]), once(Format::Json, Some(true), 0));
        assert_eq!(p(&["transcript", "--from-segment", "2"]), once(Format::Text, None, 2));
        assert_eq!(
            p(&["transcript", "-f", "--from-segment=2"]),
            Ok(Parsed::Follow { format: Format::Text, timestamps: None, from_segment: 2, last_secs: None })
        );
        assert_eq!(
            p(&["transcript", "--last", "5m", "--json", "--from-segment", "7", "--wait=30s"]),
            Ok(Parsed::Transcript {
                command: Command::Transcript { format: Format::Json, timestamps: None, from_segment: 7, last_secs: Some(300.0) },
                wait: Some(Duration::from_secs(30)),
            })
        );
        assert_eq!(
            p(&["transcript", "-f", "--last", "90"]),
            Ok(Parsed::Follow { format: Format::Text, timestamps: None, from_segment: 0, last_secs: Some(90.0) })
        );
        assert!(p(&["transcript", "-f", "--wait", "5s"]).is_err());
        assert!(p(&["transcript", "--last", "soon"]).is_err());
        assert!(p(&["transcript", "--format", "html"]).is_err());
        assert!(p(&["transcript", "--format"]).is_err());
    }

    #[test]
    fn rename_takes_the_rest_as_the_name() {
        let rename = |speaker: &str, name: &str| Ok(Parsed::Once(Command::RenameSpeaker { speaker: speaker.into(), name: name.into() }));
        assert_eq!(p(&["rename-speaker", "0", "Ann", "Lee"]), rename("0", "Ann Lee"));
        assert_eq!(p(&["rename-speaker", "0", ""]), rename("0", ""), "an empty name resets it");
        assert!(p(&["rename-speaker", "0"]).is_err());
    }

    #[test]
    fn status_reads_well() {
        let v = serde_json::json!({
            "state": "recording", "provider_name": "Deepgram", "provider_summary": "nova-3", "device": "Built-in Microphone",
            "elapsed_secs": 75.4, "segments": 3, "words": 1234, "unsaved": true, "saved_path": null,
            "speakers": [{"id": "0", "name": "Ann"}, {"id": "1", "name": "Speaker 2"}], "speaker_labels": "on",
        });
        assert_eq!(
            format_status(&v),
            "State       recording, 01:15\n\
             Provider    Deepgram (nova-3)\n\
             Device      Built-in Microphone\n\
             Transcript  1,234 words, not saved\n\
             Speakers    Ann (0), Speaker 2 (1)\n"
        );
        let idle = serde_json::json!({"state": "idle", "segments": 0, "speakers": [], "speaker_labels": "off"});
        let s = format_status(&idle);
        assert!(s.contains("State       idle\n") && s.contains("Transcript  empty\n") && s.contains("speaker labels are off"), "{s}");
    }
}
