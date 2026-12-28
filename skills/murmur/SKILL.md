---
name: murmur
description: Read and answer questions about the live transcript in murmur, a terminal app that transcribes a microphone or system audio in real time with speaker labels. Use this when the user asks what was said in the meeting, call, lecture or video they're transcribing right now ("what did she just say?", "summarize the last ten minutes", "what were the action items?", "who brought up the budget?"), wants you to follow along as it's transcribed, or mentions murmur or `mur`. Covers finding murmur's MCP tools, falling back to the `mur` command line when they aren't connected, and reading saved transcripts.
---

# murmur

murmur transcribes speech as it happens. The user usually has a murmur window
open in a terminal while a meeting, call or video plays, and asks you about it.
You can read that transcript in one of two ways: murmur's MCP tools, if this
agent is connected to them, or the `mur` command, which talks to the open
window from any shell.

## 1. Choose a way in

**MCP tools first.** Look at the tools you have for ones from a server named
`murmur`: `get_status`, `get_transcript`, and the control tools
`start_recording`, `stop_recording`, `clear_transcript`, `rename_speaker`.
Clients prefix them (in Claude Code, `mcp__murmur__get_transcript`).

**Otherwise, the command line.** Run `mur status`.
`mur <command> --help` lists every option, and `mur skill show` prints this
skill as the installed `mur` version describes it. If it prints a status, use
the `mur` commands below. If it says murmur isn't open, ask the user to start
`mur` in another terminal (or, for a past meeting, see section 5). If `mur`
isn't installed, say so: `cargo install murmur-tui` installs it.

**Know which transcript the MCP server shows.** murmur serves MCP in two ways,
and they don't read the same transcript:

- HTTP (`http://127.0.0.1:7337/mcp`): served by the open window. Same
  transcript the user sees.
- stdio (`mur mcp`): the agent started its own murmur, which records on its
  own, without a window. Its transcript is separate.

If `get_status` reports `idle` with no segments while the user clearly has a
meeting going, you are probably on stdio. Read the window with `mur transcript`
instead, and tell the user that the HTTP transport reads the window
(`mur mcp --help` explains both). Don't start a recording to "fix" it.

## 2. Read the transcript

| Need | MCP (`get_transcript` unless noted) | Command line |
|---|---|---|
| State, provider, word count, speakers | `get_status` | `mur status` (or `--json`) |
| Whole transcript, readable | no arguments | `mur transcript` |
| Only the last few minutes | `last_seconds: 300` | `mur transcript --last 5m` |
| With times, or without | `timestamps: true` / `false` | `--timestamps` / `--no-timestamps` |
| Structured segments | `format: "json"` | `mur transcript --json` |
| Only segments from N on | `from_segment: N` | `mur transcript --from-segment N` |
| Wait for new text first | `wait_seconds: 30` (at most 300) | `--wait 30s` |

These combine: `mur transcript --json --last 10m` is the last ten minutes as
segments. Durations take `s`, `m` and `h`, such as `90s`, `5m` or `1h30m`.

Text output is paragraphs like `[01:15] Ann: ...`. Times count from when the
recording started, not wall-clock time.

The JSON reply is:

```json
{
  "segments": [
    {"index": 0, "speaker_id": "0", "speaker": "Ann", "start": 75.2, "end": 79.8, "text": "..."}
  ],
  "next_segment": 1,
  "interim": "words still being recognized"
}
```

`speaker_id` stays the same for the whole transcript, `speaker` is its display
name, and both are `null` when the provider doesn't label speakers. `start`
and `end` are seconds. `interim` is text that may still change, and isn't in
`segments` yet.

`get_status` / `mur status --json` gives `state` (`idle`, `connecting`,
`recording`, `stopping`), `elapsed_secs`, `segments`, `words`, `speakers`
(ids and names), `speaker_labels` (`on`, `off`, `unsupported`), `saved_path`
and `unsaved`.

## 3. Answer questions about it

Start with the status, so you know whether it's still recording and how long
the transcript is. Then read what the question needs:

- **About the whole conversation** ("summarize", "what was decided"): read the
  full transcript once with timestamps.
- **About something recent** ("what did he just say", "the last five
  minutes"): use `last_seconds` / `--last`, with a margin (a minute or two for
  "just now"), so you don't read the whole meeting. Use JSON when you need
  `interim`, the words still being recognized, for "what did she *just* say";
  say that part may still change.
- **Follow-up questions in the same conversation**: keep the last
  `next_segment` you got and request from there, so you read only what's new.
  If `next_segment` comes back smaller than what you passed, the transcript was
  cleared; read it again from 0.

When you answer:

- Quote the transcript and give the time (`[12:04]`) and speaker for anything
  specific, so the user can find it.
- Keep what was said apart from what you infer from it.
- Speech recognition makes mistakes, mostly in names, numbers, jargon and
  words that sound alike. When a word looks wrong in context, say what was
  probably meant instead of quoting it as fact.
- Speaker labels come from the provider and can split one person in two or
  merge two people. Names like "Speaker 2" mean nobody has been named yet. If
  the user tells you who a speaker is, you may rename them (see section 4).
- An empty transcript or an `idle` state is an answer too: say that nothing has
  been transcribed yet, or that recording has stopped, instead of guessing.
- Answer in the user's language, even when the transcript is in another one.

### Following along live

To keep up with a recording (for example, "tell me when someone mentions the
deadline"), loop: ask for JSON from your saved `next_segment` with a wait, look
at the new segments, save the new `next_segment`, and repeat.

```sh
mur transcript --json --from-segment 42 --wait 60s
```

```json
{"name": "get_transcript", "arguments": {"format": "json", "from_segment": 42, "wait_seconds": 60}}
```

The wait returns as soon as a new segment arrives, after the time is up, or at
once when nothing is recording, so check the reply instead of assuming there is
new text. Keep the wait under your tool-call timeout. Avoid
`mur transcript --follow` in a shell tool: it doesn't exit until Ctrl+C or the
window closes.

## 4. Changing things

Reading is always safe. Everything else changes what the user sees, so only do
it when the user asks:

- `start_recording` / `mur start` and `stop_recording` / `mur stop`.
- `rename_speaker` / `mur rename-speaker <speaker-id> <name>`: give a speaker
  id a name for the whole transcript. An empty name goes back to "Speaker N".
- `clear_transcript` / `mur clear` deletes the transcript, and it can't be
  recovered. It refuses while there's unsaved text. Never pass `force` /
  `--force` unless the user asked for that explicitly, knowing the text is
  lost.

Over MCP, these tools fail when the user has turned off **Allow control**
(Settings → Features → MCP server). Tell the user rather than working around
it; the `mur` commands aren't meant as a way around that choice.

Recording needs an API key for the provider set in murmur, so a start can fail
for that reason; pass the error on to the user.

## 5. Saved and past transcripts

With auto save on (the default), murmur writes the transcript to a Markdown
file while it records: `<save_dir>/YYYY-MM-DD_HHMM.md`, where `save_dir` is
`~/Documents/Transcripts` unless changed in `~/.config/murmur/config.toml`
(or `$XDG_CONFIG_HOME/murmur/config.toml`). `saved_path` in the status names
the current file. For a meeting that has ended, or when murmur isn't open, read
those files directly.

If the user turned on Save audio, the recording is next to the transcript under
the same name: `.wav`, then `_part2.wav` and so on for each time recording was
started again. If the user saved the transcript under another name or folder,
earlier audio stays in `save_dir`, named after the time recording started.

`config.toml` holds the user's API keys, so don't read the whole file: look up
the one setting with `grep '^save_dir' ~/.config/murmur/config.toml`.

## Setting up the MCP connection

Only if the user asks. `mur mcp --help` explains both transports and prints the
exact commands for this computer; `mur mcp config` (stdio) and
`mur mcp config --http` print an `mcpServers` entry. In Claude Code:

```sh
claude mcp add --transport http murmur http://127.0.0.1:7337/mcp   # the open window; turn on Settings → Features → MCP server → HTTP server
claude mcp add murmur -- mur mcp                                    # stdio: its own recording, no window
```

The command line needs no setup, so it's fine to keep using it.
