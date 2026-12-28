# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.6](https://github.com/Nat1anWasTaken/murmur/compare/v0.1.5...v0.1.6) - 2026-12-28

### Added

- save the audio as a WAV file next to the transcript

### Fixed

- finish audio files in the background and split them at 4 GB

## [0.1.5](https://github.com/Nat1anWasTaken/murmur/compare/v0.1.4...v0.1.5) - 2026-12-17

### Added

- record from several input devices at once, mixed together

### Other

- describe picking several inputs, such as a mic and system audio

## [0.1.4](https://github.com/Nat1anWasTaken/murmur/compare/v0.1.3...v0.1.4) - 2026-12-14

### Added

- ship an agent skill, installed with mur skill install
- *(cli)* read the last minutes and wait for new text, for agents

### Other

- *(skill)* normalize line endings before the CRLF check
- *(skill)* read the skill's frontmatter by lines, so CRLF checkouts pass
- add a murmur logo to the README header
- restructure README on Best-README-Template with a screenshot
- *(ui)* fold speaker label state into the provider chip

## [0.1.3](https://github.com/Nat1anWasTaken/murmur/compare/v0.1.2...v0.1.3) - 2026-12-14

### Added

- auto save the transcript to one file as you record
- *(ui)* give confirm dialog buttons explicit hotkeys
- *(cli)* control the open window with mur status, transcript, start, stop, clear and rename-speaker

### Other

- Merge remote-tracking branch 'origin/main' into feat/cli-commands

## [0.1.2](https://github.com/Nat1anWasTaken/murmur/compare/v0.1.1...v0.1.2) - 2026-12-14

### Added

- *(audio)* warn when the saved input device isn't available
- *(audio)* record system audio natively

### Fixed

- *(audio)* support 24-bit capture and refuse duplex outputs on macOS

### Other

- Merge pull request #4 from Nat1anWasTaken/feat/native-system-audio
- Merge remote-tracking branch 'origin/main' into feat/native-system-audio
- drop macOS from the system audio job
- on Windows, check only that system audio capture runs
- *(audio)* on Windows, also report the virtual cable's input level
- *(audio)* log playback errors and report played frames in the system audio test

## [0.1.1](https://github.com/Nat1anWasTaken/murmur/compare/v0.1.0...v0.1.1) - 2026-12-14

### Added

- *(providers)* add Alibaba Cloud, Inworld and Meta
- *(providers)* Deepgram Flux and regions, newer OpenAI models
- *(providers)* add batch providers transcribed at each pause
- *(providers)* add xAI, Mistral and Cartesia
- *(providers)* add Soniox, ElevenLabs, Gladia and Rev.ai
- *(general)* convert Chinese transcripts to Traditional or Simplified

### Fixed

- *(providers)* catch rejected Meta and Inworld keys; docs and checks

### Other

- Merge pull request #6 from Nat1anWasTaken/feat/chinese-script-conversion
- *(soniox)* import Utt only in tests
- *(providers)* make adding providers declarative
