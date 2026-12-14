# murmur

[![CI](https://github.com/Nat1anWasTaken/murmur/actions/workflows/ci.yml/badge.svg)](https://github.com/Nat1anWasTaken/murmur/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/murmur-tui.svg)](https://crates.io/crates/murmur-tui)

Real-time transcription in your terminal. Talk, and the text appears live, with speaker labels when the provider supports them.

```
 murmur   ● REC 03:12   Deepgram · nova-3 · multi ▾   Mic: MacBook Pro Microphone ▾   Speakers on    ▮▮▮▮▮▮▯▯▯▯▯▯
╭ Transcript ──────────────────────────────────────────────────────────────────────── 412 words · 03:10 ╮
│  Alice   00:00                                                                                        │
│ Okay, let's get started. Thanks everyone for joining the weekly sync.                                 │
│                                                                                                       │
│  Speaker 2   00:03                                                                                    │
│ Happy to be here. I have a quick update before we dig into the roadmap.                               │
╰───────────────────────────────────────────────────────────────────────────────────────────────────────╯
  Space ■ Stop   c Copy   s Save   x Clear   , Settings   ? Help   q Quit                      ● unsaved
```

## Install

```sh
cargo install murmur-tui        # or, from a checkout: cargo install --path .
```

The crate is published as `murmur-tui` (`murmur` was taken on crates.io); the command it installs is `mur`. Then run `mur`. To try the interface without an API key or microphone, run `mur --demo`.

On Linux, building needs the ALSA headers: `sudo apt install libasound2-dev pkg-config` (Debian/Ubuntu) or `sudo dnf install alsa-lib-devel` (Fedora).

On macOS the first recording asks for microphone access for your terminal app. If you denied it, enable it in System Settings → Privacy & Security → Microphone.

## Providers

| Provider | Speaker labels | Notes |
|---|---|---|
| Deepgram | yes | Nova-3 / Nova-2. Language list follows the model; Nova-3 `multi` handles code-switching. Key terms, smart format, endpointing. |
| AssemblyAI | yes | Streaming v3 models, region (US/EU), language steering, key terms, turn detection. |
| Speechmatics | yes | Region, Enhanced/Standard/Melia/Oak, language packs including bilingual ones, max speakers, custom vocabulary. |
| OpenAI | no | Realtime transcription (`gpt-4o-transcribe` and others), server or local VAD, noise reduction. |
| OpenRouter | no | Any transcription model on OpenRouter. It has no streaming API, so speech is cut at pauses and each utterance is transcribed as it ends. The model list can be fetched in the picker. |

Pick the provider with `p` or the provider chip in the header, or in Settings.

## Using it

Everything is clickable: header chips, footer buttons, settings rows and dialog buttons. The keyboard works everywhere too:

| Key | Action |
|---|---|
| Space / Enter | Start or stop. Starting again keeps adding to the same transcript. |
| c | Copy the transcript |
| s | Save to a file (`.md` for Markdown, anything else is plain text) |
| x | Clear |
| r | Rename a speaker (or click its label) |
| p / d | Switch provider / input device |
| l / t | Speaker labels / timestamps on or off |
| , | Settings |
| ↑↓ j k, wheel, PgUp PgDn, g | Scroll; the view stops following live text until you press End or click ↓ Live |
| q / Ctrl+C | Quit. If the transcript isn't saved, you're asked to save or discard it. |

Settings has a page for General, one per provider under **Providers**, and one per feature under **Features**. ↑↓ moves between fields, Enter edits (or opens a list you can filter by typing), ←/→ changes toggles, numbers and lists, Tab or 1–9 switches pages, `t` tests the API key and `v` shows keys. You can paste a key straight onto the API key row. Changes save immediately.

## Command line

While murmur is open, you can drive it from another terminal or a script. These commands do what the MCP tools below do:

```sh
mur status                    # recording state, provider, device, word count, speakers
mur start                     # start recording; mur stop stops it
mur transcript                # print the transcript (--format markdown|json, --no-timestamps)
mur transcript --follow       # keep printing new text as it's transcribed, until Ctrl+C
mur transcript -f --json      # the same as JSON Lines, one segment per line
mur rename-speaker 0 Alice    # speaker ids come from mur status
mur clear                     # refuses unsaved text unless --force is given
```

`mur <command> --help` lists each one's options. They print to stdout and exit with status 1 when murmur refuses or isn't open, so they work in scripts: `mur transcript > notes.txt`, `mur status --json | jq .words`. The window shows a notice when the command line starts or stops a recording. The commands reach the window through a socket in the config directory (`murmur.sock`, mode 0600) or, on Windows, a named pipe for your user that refuses remote clients. If you open a second window, commands still go to the first. MCP's **Allow control** setting doesn't apply here, because these commands come from you.

## MCP server

murmur can act as an [MCP](https://modelcontextprotocol.io) server, so an AI agent (Claude Code, Claude Desktop, Cursor, …) can follow a meeting as it's transcribed, start and stop recording, and name speakers. There are two ways to connect:

| | HTTP | stdio |
|---|---|---|
| Runs | inside the open murmur window | `mur mcp`, started by the agent, with no window |
| Transcript | the same one you see on screen | its own, recorded by that process |
| Turn on | Settings → Features → MCP server → HTTP server | nothing to turn on |
| Address | `http://127.0.0.1:7337/mcp` (port is configurable) | stdin/stdout |

The MCP server page has buttons that copy a ready-made `mcpServers` entry for either one, and `mur mcp config` (stdio) or `mur mcp config --http` prints it. `mur mcp --help` explains all of this, including the tools, so an agent that has only the binary can set itself up. For Claude Code:

```sh
claude mcp add --transport http murmur http://127.0.0.1:7337/mcp   # HTTP, with murmur open
claude mcp add murmur -- mur mcp                                    # stdio
```

Tools: `get_status`, `get_transcript` (text, Markdown, or JSON with `from_segment` for reading only what's new), `start_recording`, `stop_recording`, `clear_transcript` (refuses unsaved text unless `force` is set) and `rename_speaker`. Turn off **Allow control** to keep agents read-only. The HTTP server listens on 127.0.0.1 only and rejects requests whose `Host` isn't a loopback name, so web pages can't reach it. When an agent starts or stops a recording, the window shows a notice.

## Config

Settings live in `~/.config/murmur/config.toml` (or `$XDG_CONFIG_HOME/murmur/config.toml`). The file is written with mode 0600 because it holds API keys. If a key is left empty, the matching environment variable is used: `DEEPGRAM_API_KEY`, `ASSEMBLYAI_API_KEY`, `SPEECHMATICS_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`.

```toml
[general]
provider = "deepgram"
device = ""                       # empty = system default
save_dir = "~/Documents/Transcripts"
export_format = "md"
show_timestamps = true

[providers.deepgram]
api_key = "..."
model = "nova-3"
language = "multi"
diarize = true
keyterms = ["Kubernetes", "murmur"]

[features.mcp]
http_enabled = false
http_port = 7337
allow_control = true
```

Logs go to `~/.config/murmur/murmur.log` (set `MURMUR_LOG=mur=debug` for more detail).

To transcribe system audio (a call or a video), route it through a loopback device such as [BlackHole](https://github.com/ExistentialAudio/BlackHole) and pick that device.

## Development

```sh
cargo test                  # unit tests (message parsing, VAD, resampler, transcript, config, UI wrapping)
cargo test -- --ignored     # network check against Deepgram's handshake
cargo run -- --demo
cargo run -- mcp --demo     # MCP over stdio with the scripted conversation
```

CI (`.github/workflows/ci.yml`) runs rustfmt, clippy with warnings denied, tests and a release build on Linux, macOS and Windows, a check on the minimum supported Rust version (`rust-version` in `Cargo.toml`), and `cargo package`.

Releases are automated with [release-plz](https://release-plz.dev). Every push to `main` updates a release PR that bumps the version and writes `CHANGELOG.md` from the [conventional commit](https://www.conventionalcommits.org) messages since the last release. Merging that PR publishes the new version to crates.io through Trusted Publishing, then tags `vX.Y.Z` and creates a GitHub release.

Each provider implements the `Provider` trait in `src/providers/` and describes its settings as a schema, so the settings screen renders it without provider-specific UI code. Optional features work the same way: a `Feature` in `src/features/` declares its fields and buttons, gets `apply` at startup and whenever its settings change, and gets a page under Features. A field can declare an `Effect` (restart the recording, re-render the transcript) instead of the app matching on key names. Anything outside the UI, like the MCP server or the `mur` commands (`src/cli.rs`, reaching the window through `src/ipc.rs`), changes app state by sending a `Command` through `control::Control` to the event loop.
