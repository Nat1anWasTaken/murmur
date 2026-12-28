//! Config file at ~/.config/murmur/config.toml (or $XDG_CONFIG_HOME/murmur).
//! It holds API keys, so it's written with mode 0600.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::features::Feature;
use crate::providers::schema::{Choice, Effect, Field, Kind, fill_defaults, get_bool, get_str, get_values};
use crate::providers::{Provider, Settings, fill};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: Settings,
    pub providers: BTreeMap<String, Settings>,
    /// One table per optional feature, e.g. `[features.mcp]`.
    pub features: BTreeMap<String, Settings>,
}

/// Everything that contributes settings: providers and features.
#[derive(Clone)]
pub struct Registry {
    pub providers: Vec<Arc<dyn Provider>>,
    pub features: Vec<Arc<dyn Feature>>,
}

pub fn dir() -> PathBuf {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        return PathBuf::from(x).join("murmur");
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".config").join("murmur")
}

pub fn path() -> PathBuf {
    dir().join("config.toml")
}

pub fn general_schema(providers: &[Arc<dyn Provider>]) -> Vec<Field> {
    vec![
        Field::new(
            "provider",
            "Provider",
            "The service that transcribes your audio. Each has its own page under Providers, with its settings and API key.",
            Kind::Select {
                default: "deepgram",
                options: providers.iter().map(|p| Choice::new(p.id(), p.name())).collect(),
                custom: false,
                dynamic: None,
            },
        )
        .with_effect(Effect::RestartRecording),
        Field::new(
            "device",
            "Input devices",
            "Microphones to record from, and System audio to transcribe what's playing (a call or a video). \
             Pick several to record them together, such as your microphone and the other side of a call.",
            Kind::MultiSelect {
                options: vec![Choice::new("", "System default"), Choice::new(crate::audio::SYSTEM_AUDIO, crate::audio::SYSTEM_AUDIO_LABEL)],
                dynamic: Some("devices"),
            },
        )
        .with_effect(Effect::RestartRecording),
        Field::new(
            "save_dir",
            "Save folder",
            "Where transcripts and audio are saved by default.",
            Kind::Text { default: "~/Documents/Transcripts", placeholder: "~/Documents/Transcripts" },
        ),
        Field::new(
            "export_format",
            "File format",
            "Default format for saved transcripts.",
            Kind::Select {
                default: "md",
                options: Choice::list(&[("md", "Markdown (.md)"), ("txt", "Plain text (.txt)")]),
                custom: false,
                dynamic: None,
            },
        ),
        Field::new(
            "auto_save",
            "Auto save",
            "Keep the transcript saved to its file as you record. The file is named when the first words arrive.",
            Kind::Bool { default: true },
        ),
        Field::new(
            "save_audio",
            "Save audio",
            "Also save what you record as a WAV file next to the transcript, about 115 MB an hour with most providers. \
             Each time you start recording makes a new file. Make sure the people you record agree to it.",
            Kind::Bool { default: false },
        )
        .with_effect(Effect::RestartRecording),
        Field::new("show_timestamps", "Timestamps", "Show the time each paragraph starts.", Kind::Bool { default: true })
            .with_effect(Effect::Rerender),
        Field::new(
            "chinese",
            "Chinese script",
            "Convert Chinese text to Traditional or Simplified characters as it arrives, whatever the provider returns. \
             The regional options also change wording (软件 → 軟體 for Taiwan). Changing this converts the current \
             transcript too. Leave it off when transcribing Japanese, whose kanji would be converted as well.",
            Kind::Select {
                default: "off",
                options: Choice::list(&[
                    ("off", "Off"),
                    ("zh-hant", "Traditional"),
                    ("zh-tw", "Traditional (Taiwan)"),
                    ("zh-hk", "Traditional (Hong Kong)"),
                    ("zh-hans", "Simplified"),
                    ("zh-cn", "Simplified (Mainland China)"),
                ]),
                custom: false,
                dynamic: None,
            },
        )
        .with_effect(Effect::Rerender),
    ]
}

impl Config {
    pub fn load(reg: &Registry) -> (Config, Option<String>) {
        let p = path();
        let (mut cfg, warning) = match std::fs::read_to_string(&p) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(c) => (c, None),
                Err(e) => {
                    let backup = p.with_extension("toml.bak");
                    let _ = std::fs::copy(&p, &backup);
                    (Config::default(), Some(format!("Config file was invalid and has been reset (backup: {}): {e}", backup.display())))
                }
            },
            Err(_) => (Config::default(), None),
        };
        cfg.fill(reg);
        (cfg, warning)
    }

    pub fn fill(&mut self, reg: &Registry) {
        let providers = &reg.providers;
        fill_defaults(&general_schema(providers), &mut self.general);
        if !providers.iter().any(|p| p.id() == get_str(&self.general, "provider")) {
            self.general.insert("provider".into(), providers[0].id().into());
        }
        for p in providers {
            fill(p.as_ref(), self.providers.entry(p.id().to_string()).or_default());
        }
        for f in &reg.features {
            crate::features::fill(f.as_ref(), self.features.entry(f.id().to_string()).or_default());
        }
    }

    pub fn save(&self) -> Result<()> {
        save_to(self, &path())
    }

    pub fn provider_id(&self) -> String {
        get_str(&self.general, "provider")
    }

    /// The inputs to record from: device names, [`crate::audio::SYSTEM_AUDIO`],
    /// or an empty string for the system default. Never empty.
    pub fn devices(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for d in get_values(&self.general, "device") {
            if !v.contains(&d) {
                v.push(d);
            }
        }
        if v.is_empty() {
            v.push(String::new());
        }
        v
    }

    pub fn show_timestamps(&self) -> bool {
        get_bool(&self.general, "show_timestamps")
    }

    /// The Chinese variant transcripts are converted to, if any.
    pub fn chinese(&self) -> Option<zhconv::Variant> {
        use zhconv::Variant::*;
        Some(match get_str(&self.general, "chinese").as_str() {
            "zh-hant" => ZhHant,
            "zh-tw" => ZhTW,
            "zh-hk" => ZhHK,
            "zh-hans" => ZhHans,
            "zh-cn" => ZhCN,
            _ => return None,
        })
    }

    pub fn auto_save(&self) -> bool {
        get_bool(&self.general, "auto_save")
    }

    pub fn save_audio(&self) -> bool {
        get_bool(&self.general, "save_audio")
    }

    pub fn save_dir(&self) -> PathBuf {
        expand_home(&get_str(&self.general, "save_dir"))
    }

    pub fn export_ext(&self) -> String {
        let f = get_str(&self.general, "export_format");
        if f == "txt" { f } else { "md".into() }
    }

    pub fn settings(&self, id: &str) -> Settings {
        self.providers.get(id).cloned().unwrap_or_default()
    }

    pub fn feature(&self, id: &str) -> Settings {
        self.features.get(id).cloned().unwrap_or_default()
    }
}

pub fn expand_home(p: &str) -> PathBuf {
    let p = p.trim();
    if let Some(rest) = p.strip_prefix("~/").or_else(|| (p == "~").then_some(""))
        && let Some(h) = dirs::home_dir()
    {
        return h.join(rest);
    }
    PathBuf::from(p)
}

pub fn tilde(p: &Path) -> String {
    if let Some(h) = dirs::home_dir()
        && let Ok(rest) = p.strip_prefix(&h)
    {
        return format!("~/{}", rest.display());
    }
    p.display().to_string()
}

fn save_to(cfg: &Config, p: &Path) -> Result<()> {
    let dir = p.parent().context("bad config path")?;
    std::fs::create_dir_all(dir).with_context(|| format!("can't create {}", dir.display()))?;
    let text = toml::to_string_pretty(cfg)?;
    let tmp = p.with_extension("toml.tmp");
    write_private(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, p).with_context(|| format!("can't write {}", p.display()))?;
    Ok(())
}

fn write_private(p: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(p).with_context(|| format!("can't write {}", p.display()))?;
    f.write_all(data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        crate::registry(false)
    }

    #[test]
    fn round_trip_with_defaults() {
        let providers = registry();
        let mut cfg = Config::default();
        cfg.fill(&providers);
        assert_eq!(cfg.provider_id(), "deepgram");
        assert_eq!(get_str(&cfg.providers["deepgram"], "model"), "nova-3");
        assert_eq!(get_str(&cfg.providers["deepgram"], "language"), "multi");
        cfg.providers.get_mut("deepgram").unwrap().insert("api_key".into(), "abc".into());

        let dir = std::env::temp_dir().join(format!("murmur-test-{}", std::process::id()));
        let p = dir.join("config.toml");
        save_to(&cfg, &p).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let mut back: Config = toml::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        back.fill(&providers);
        assert_eq!(get_str(&back.providers["deepgram"], "api_key"), "abc");
        assert!(back.show_timestamps());
        assert_eq!(back.chinese(), None, "conversion is off by default");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn partial_config_keeps_values() {
        let providers = registry();
        let mut cfg: Config = toml::from_str("[general]\nprovider = \"speechmatics\"\n[providers.deepgram]\nlanguage = \"ja\"\n").unwrap();
        cfg.fill(&providers);
        assert_eq!(cfg.provider_id(), "speechmatics");
        assert_eq!(get_str(&cfg.providers["deepgram"], "language"), "ja");
        assert_eq!(get_str(&cfg.providers["deepgram"], "model"), "nova-3");
        assert!(!get_bool(&cfg.features["mcp"], "http_enabled"), "features get their defaults too");
    }

    #[test]
    fn device_was_a_single_value() {
        let providers = registry();
        let mut cfg: Config = toml::from_str("[general]\ndevice = \"@system\"\n").unwrap();
        cfg.fill(&providers);
        assert_eq!(cfg.devices(), vec!["@system"]);
        let mut cfg: Config = toml::from_str("[general]\ndevice = \"\"\n").unwrap();
        cfg.fill(&providers);
        assert_eq!(cfg.devices(), vec![""], "the system default");
        let mut cfg: Config = toml::from_str("[general]\ndevice = []\n").unwrap();
        cfg.fill(&providers);
        assert_eq!(cfg.devices(), vec![""], "nothing picked records the system default");
        let mut cfg: Config = toml::from_str("[general]\ndevice = [\"Mic\", \"@system\", \"Mic\"]\n").unwrap();
        cfg.fill(&providers);
        assert_eq!(cfg.devices(), vec!["Mic", "@system"]);
    }

    #[test]
    fn expands_home() {
        let h = dirs::home_dir().unwrap();
        assert_eq!(expand_home("~/x"), h.join("x"));
        assert_eq!(tilde(&h.join("a/b")), "~/a/b");
    }
}
