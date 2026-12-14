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

In Settings, ↑↓ moves between fields, Enter edits (or opens a list you can filter by typing), ←/→ changes toggles, numbers and lists, Tab switches tabs, `t` tests the API key and `v` shows keys. You can paste a key straight onto the API key row. Changes save immediately.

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
```

Logs go to `~/.config/murmur/murmur.log` (set `MURMUR_LOG=mur=debug` for more detail).

To transcribe system audio (a call or a video), route it through a loopback device such as [BlackHole](https://github.com/ExistentialAudio/BlackHole) and pick that device.

## Development

```sh
cargo test                  # unit tests (message parsing, VAD, resampler, transcript, config, UI wrapping)
cargo test -- --ignored     # network check against Deepgram's handshake
cargo run -- --demo
```

CI (`.github/workflows/ci.yml`) runs rustfmt, clippy with warnings denied, tests and a release build on Linux, macOS and Windows, a check on the minimum supported Rust version (`rust-version` in `Cargo.toml`), and `cargo package`.

Releases are automated with [release-plz](https://release-plz.dev). Every push to `main` updates a release PR that bumps the version and writes `CHANGELOG.md` from the [conventional commit](https://www.conventionalcommits.org) messages since the last release. Merging that PR publishes the new version to crates.io through Trusted Publishing, then tags `vX.Y.Z` and creates a GitHub release.

Each provider implements the `Provider` trait in `src/providers/` and describes its settings as a schema, so the settings screen renders it without provider-specific UI code.
