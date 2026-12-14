# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
