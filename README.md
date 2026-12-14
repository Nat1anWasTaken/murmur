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

Streaming providers send audio as you speak and return text live. The rest have no streaming API: murmur cuts speech at pauses and transcribes each piece as it ends ("at each pause" below), so text appears a moment after you stop talking.

| Provider | Mode | Speaker labels | Notes |
|---|---|---|---|
| Deepgram | streaming | yes (Nova) | Nova-3 / Nova-2 and Flux (turn-based). Language list follows the model; Nova-3 `multi` handles code-switching. Key terms, smart format, endpointing, US/EU regions. |
| AssemblyAI | streaming | yes | Streaming v3 models, region (US/EU), language steering, key terms, turn detection. |
| Speechmatics | streaming | yes | Region, Enhanced/Standard/Melia/Oak, language packs including bilingual ones, max speakers, custom vocabulary. |
| Soniox | streaming | yes | Automatic language detection and mid-sentence switching, language hints, context and key terms, live translation, US/EU/JP/IN regions. |
| ElevenLabs | streaming | yes (v3 Live) | Scribe v3 Live and v2 Realtime, key terms, language switching, data-residency regions. |
| Gladia | streaming | no | Solaria-1, code switching, custom vocabulary, audio enhancer, live translation. |
| Rev.ai | streaming | speaker changes (English) | Reverb, nine languages, profanity and filler filters, US/EU. |
| xAI | streaming | yes | Grok Voice Transcribe, key terms, formatting, smart turn detection. |
| Mistral | streaming | yes | Voxtral realtime, context bias, latency control. |
| Cartesia | streaming | no | Ink-2 and Ink preview with turn detection, key terms, language hints. |
| Inworld | streaming | experimental | STT-1, key terms. |
| Meta | streaming | yes | Muse Voice Transcribe, language bias, keywords. |
| Alibaba Cloud | streaming | no | Qwen-Audio streaming, Fun-ASR and Paraformer (Model Studio / DashScope), hotwords and context; strong for Chinese. |
| OpenAI | streaming | no | Realtime transcription (`gpt-live-transcribe` and others), key terms, delay, server or local VAD, noise reduction. |
| OpenRouter | at each pause | no | Any transcription model on OpenRouter; the list can be fetched in the picker. |
| Gemini | at each pause | no | Gemini Transcribe models, or any Gemini model with a prompt. Key terms, verbatim or clean style. |
| Google Cloud | at each pause | no | Speech-to-Text v1 with an API key: `latest_long` and other models, phrase hints, alternative languages. |
| Azure Speech | at each pause | no | Fast transcription by region or endpoint, phrase list, profanity mode. |
| Groq | at each pause | no | Whisper Large v3 and v3 Turbo. Very fast; each request is billed as at least 10 s. |
| Together AI | at each pause | no | Whisper Large v3, Parakeet. |
| DeepInfra | at each pause | no | Whisper, Qwen3-ASR, Voxtral and other open models; the list can be fetched. |
| Self-hosted | at each pause | no | Any OpenAI-compatible server: [speaches](https://speaches.ai), LocalAI, vLLM, or whisper.cpp's `whisper-server` started with `--request-path /v1/audio --inference-path /transcriptions`. Set the server URL; the key is optional. |

Pick the provider with `p` or the provider chip in the header, or in Settings. Providers transcribed at each pause share three settings: the speech threshold, how long a pause ends a piece, and the longest piece to send.

## Using it

Everything is clickable: header chips, footer buttons, settings rows and dialog buttons. The keyboard works everywhere too:

| Key | Action |
|---|---|
| Space / Enter | Start or stop. Starting again keeps adding to the same transcript. |
| c | Copy the transcript |
| s | Save to a file (`.md` for Markdown, anything else is plain text). With auto save on, this picks a different file to keep saving to. |
| x | Clear |
| r | Rename a speaker (or click its label) |
| p / d | Switch provider / input device |
| l / t | Speaker labels / timestamps on or off |
| , | Settings |
| ↑↓ j k, wheel, PgUp PgDn, g | Scroll; the view stops following live text until you press End or click ↓ Live |
| q / Ctrl+C | Quit. If the transcript isn't saved, you're asked to save or discard it. |

Settings has a page for General, one per provider under **Providers**, and one per feature under **Features**. ↑↓ moves between fields, Enter edits (or opens a list you can filter by typing), ←/→ changes toggles, numbers and lists, Tab or 1–9 switches pages, `t` tests the API key and `v` shows keys. You can paste a key straight onto the API key row. Changes save immediately.

**General → Chinese script** converts Chinese text to Traditional or Simplified characters as it arrives, whichever the provider returns, so the screen, copies, saved files and MCP output all agree. The Taiwan, Hong Kong and Mainland options also adjust wording (软件 → 軟體). Switching it converts the transcript you already have. Leave it off for Japanese, since kanji would be converted too.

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

Auto save is on by default. When the first words arrive, the transcript gets a file in the save folder named after when recording started (`2026-12-14_1530.md`, or `2026-12-14_1530-2.md` if that name is taken). It is rewritten every few seconds while there is new text, and again when you stop, clear or quit. Stopping and starting again keeps writing to the same file; clearing starts a new one.

Settings live in `~/.config/murmur/config.toml` (or `$XDG_CONFIG_HOME/murmur/config.toml`). The file is written with mode 0600 because it holds API keys. If a key is left empty, the matching environment variable is used: `DEEPGRAM_API_KEY`, `ASSEMBLYAI_API_KEY`, `SPEECHMATICS_API_KEY`, `SONIOX_API_KEY`, `ELEVENLABS_API_KEY`, `GLADIA_API_KEY`, `REVAI_ACCESS_TOKEN`, `XAI_API_KEY`, `MISTRAL_API_KEY`, `CARTESIA_API_KEY`, `INWORLD_API_KEY`, `META_API_KEY`, `DASHSCOPE_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`, `GEMINI_API_KEY`, `GOOGLE_CLOUD_API_KEY`, `AZURE_SPEECH_KEY`, `GROQ_API_KEY`, `TOGETHER_API_KEY`, `DEEPINFRA_API_KEY`, `STT_SERVER_API_KEY`.

```toml
[general]
provider = "deepgram"
device = ""                       # empty = system default, "@system" = system audio
save_dir = "~/Documents/Transcripts"
export_format = "md"
auto_save = true                  # keep the transcript saved to save_dir as you record
show_timestamps = true
chinese = "off"                   # off, zh-hant, zh-tw, zh-hk, zh-hans or zh-cn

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

To transcribe system audio (a call or a video), press `d` and pick **System audio**. It records whatever plays on your default output, with no extra drivers:

- **macOS** 14.6 or later. The first recording asks to let your terminal app record system audio; if you denied it, enable it in System Settings → Privacy & Security → Screen & System Audio Recording. If the output is a headset that is also your microphone (one device for both), switch the output to another device first. On older macOS, use a loopback device such as [BlackHole](https://github.com/ExistentialAudio/BlackHole) and pick that device.
- **Windows** uses WASAPI loopback.
- **Linux** records the default sink's monitor through PulseAudio or PipeWire (with `pipewire-pulse`). Monitor sources also appear in the device list, so you can pick another output's.

## Development

```sh
cargo test                  # unit tests (message parsing, VAD, resampler, transcript, config, UI wrapping)
cargo test -- --ignored     # network checks (every streaming endpoint and key check answers a fake key with an auth error) and system audio capture (plays a tone)
cargo run -- --demo
cargo run -- mcp --demo     # MCP over stdio with the scripted conversation
```

CI (`.github/workflows/ci.yml`) runs rustfmt, clippy with warnings denied, tests and a release build on Linux, macOS and Windows, system audio capture against a virtual sound card on Linux and Windows, a check on the minimum supported Rust version (`rust-version` in `Cargo.toml`), and `cargo package`.

Releases are automated with [release-plz](https://release-plz.dev). Every push to `main` updates a release PR that bumps the version and writes `CHANGELOG.md` from the [conventional commit](https://www.conventionalcommits.org) messages since the last release. Merging that PR publishes the new version to crates.io through Trusted Publishing, then tags `vX.Y.Z` and creates a GitHub release.

Each provider implements the `Provider` trait in `src/providers/` and describes its settings as a schema (`Field::select`, `Field::toggle`, `Field::tags` and so on), so the settings screen renders it without provider-specific UI code. The schema can depend on current values, so a field can appear only for some models. A provider declares its `mode()` and, if it labels speakers, which Bool field turns that on (`speaker_labels_key`); the `l` key and the MCP status use it. Shared pieces do most of the work:

- `ws.rs` runs a WebSocket session: a streaming provider implements `WsHandler` (what to send per audio chunk and at the end, how to read a message), and `ws::wait_for` waits for a "session started" event.
- `chunked.rs` cuts speech at pauses and runs uploads concurrently while keeping results in order; a batch-only provider implements `Transcribe` for one clip.
- `openai_compat.rs` covers any `/audio/transcriptions` service: adding one is a `Spec` entry with its base URL, models and any extra form fields.
- `phrases.rs` holds final text that arrives in word pieces until a sentence ends.

A test checks every registered provider's schema (unique keys, valid defaults, a key field matching `env_var`). Optional features work the same way: a `Feature` in `src/features/` declares its fields and buttons, gets `apply` at startup and whenever its settings change, and gets a page under Features. A field can declare an `Effect` (restart the recording, re-render the transcript) instead of the app matching on key names. Anything outside the UI, like the MCP server or the `mur` commands (`src/cli.rs`, reaching the window through `src/ipc.rs`), changes app state by sending a `Command` through `control::Control` to the event loop.
