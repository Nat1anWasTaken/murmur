//! Application state and behavior. Drawing lives in `ui`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::audio::{self, Capture, Level};
use crate::config::{self, Config, Registry, general_schema};
use crate::control::{self, Client, Command, Format, Request};
use crate::features::{self, Button, Feature, Outcome};
use crate::input::TextInput;
use crate::providers::schema::{self, Choice, Effect, Field, Kind, get_bool, get_float, get_int, get_str};
use crate::providers::{self, Diarization, EventSink, Provider, ProviderEvent, Settings};
use crate::recording::{Recorder, with_suffix};
use crate::transcript::Transcript;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rec {
    Idle,
    Connecting,
    Recording,
    Stopping,
}

pub enum AppEvent {
    KeyTest {
        provider: String,
        result: Result<String, String>,
    },
    Options {
        source: String,
        result: Result<Vec<Choice>, String>,
    },
    /// A toast from a background task, e.g. a feature that failed to start.
    Notice {
        text: String,
        error: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    ToggleRecord,
    Copy,
    Save,
    Clear,
    OpenSettings,
    Help,
    Quit,
    JumpLive,
    RenameSpeaker(String),
    PickProvider,
    PickDevice,
    Tab(usize),
    Item(usize),
    Adjust(usize, i64),
    CloseSettings,
    ModalButton(usize),
    PickerItem(usize),
    PickerRefresh,
    PickerApply,
    /// Swallows clicks inside a modal.
    Nothing,
}

pub struct Toast {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

/// A page of settings and the config table it edits.
#[derive(Debug, Clone, PartialEq)]
pub enum Scope {
    General,
    Provider(String),
    Feature(String),
}

/// A row in the settings sidebar.
pub enum Nav {
    /// A group label; it can't be selected.
    Group(&'static str),
    /// A selectable page. `index` is its position in `App::sections`.
    Page { scope: Scope, index: usize, nested: bool },
}

const TEST_KEY: Button = Button::new("test_key", "t", "Test key", "Checks the API key with a small request to the provider.");
const USE_PROVIDER: Button = Button::new("use_provider", "", "Use this provider", "Make this the provider used when you start recording.");

pub enum ConfirmKind {
    Quit,
    Clear,
}

pub struct Confirm {
    pub title: String,
    pub body: String,
    /// (hotkey, label). A one-character hotkey is matched case-insensitively; "Esc" cancels.
    pub buttons: Vec<(&'static str, &'static str)>,
    pub selected: usize,
    pub kind: ConfirmKind,
}

pub enum InputKind {
    Save { then_quit: bool },
    Rename(String),
}

pub struct InputModal {
    pub title: String,
    pub hint: String,
    pub input: TextInput,
    pub kind: InputKind,
    pub error: Option<String>,
    /// Path the user already confirmed overwriting.
    pub overwrite_ok: Option<PathBuf>,
}

pub enum PickerKind {
    Provider,
    Field { scope: Scope, key: String, source: Option<&'static str> },
    Speaker,
}

pub struct Picker {
    pub title: String,
    pub items: Vec<Choice>,
    pub filter: TextInput,
    pub selected: usize,
    pub offset: usize,
    pub kind: PickerKind,
    pub custom: bool,
    pub loading: bool,
    pub current: String,
    pub refreshable: bool,
    /// Several items can be checked; `checked` holds their values until applied.
    pub multi: bool,
    pub checked: Vec<String>,
}

impl Picker {
    /// Items matching the filter, plus a custom entry if allowed.
    pub fn visible(&self) -> Vec<Choice> {
        let f = self.filter.value.trim().to_lowercase();
        let mut v: Vec<Choice> = self
            .items
            .iter()
            .filter(|c| f.is_empty() || c.label.to_lowercase().contains(&f) || c.value.to_lowercase().contains(&f))
            .cloned()
            .collect();
        let raw = self.filter.value.trim();
        if self.custom && !raw.is_empty() && !self.items.iter().any(|c| c.value == raw) {
            v.push(Choice::new(raw, format!("Use \"{raw}\"")));
        }
        v
    }
}

pub enum Modal {
    Help,
    Confirm(Confirm),
    Input(InputModal),
    Picker(Picker),
}

#[derive(Debug, Clone)]
pub enum Item {
    Field(Field),
    Button(Button),
}

#[derive(Default)]
pub struct SettingsState {
    pub tab: usize,
    pub focus: usize,
    pub editing: Option<TextInput>,
    pub status: Option<(String, bool)>,
    pub offset: usize,
    pub testing: bool,
    pub reveal: bool,
}

enum StartError {
    NoKey(Arc<dyn Provider>),
    Other(String),
}

struct Session {
    id: u64,
    capture: Option<Capture>,
    recorder: Option<Recorder>,
    dummy: Option<mpsc::Sender<Vec<i16>>>,
    task: JoinHandle<()>,
    stop_at: Option<Instant>,
}

/// Hit-test regions, rebuilt on every draw.
#[derive(Default)]
pub struct Hits {
    pub list: Vec<(Rect, Action)>,
    /// Index where the modal's regions start; clicks only go to those while a modal is open.
    pub modal_start: Option<usize>,
    pub modal_area: Option<Rect>,
}

impl Hits {
    pub fn add(&mut self, r: Rect, a: Action) {
        if r.width > 0 && r.height > 0 {
            self.list.push((r, a));
        }
    }

    fn find(&self, x: u16, y: u16) -> Option<Action> {
        let start = self.modal_start.unwrap_or(0);
        self.list[start..].iter().rev().find(|(r, _)| r.contains((x, y).into())).map(|(_, a)| a.clone())
    }
}

pub struct RenderCache {
    pub key: (u64, u16, bool),
    pub lines: Vec<crate::ui::TLine>,
}

pub struct App {
    pub cfg: Config,
    pub providers: Vec<Arc<dyn Provider>>,
    pub features: Vec<Arc<dyn Feature>>,
    /// Set once features run; headless mode and tests leave it empty.
    feature_ctx: Option<features::Context>,
    pub demo: bool,
    pub transcript: Transcript,
    pub rec: Rec,
    session: Option<Session>,
    /// Audio files still being finished; quitting waits for them.
    finishing: Vec<std::thread::JoinHandle<()>>,
    next_session: u64,
    restart_pending: bool,
    rec_total: Duration,
    rec_since: Option<Instant>,
    pub level: Level,
    /// What the running capture records from.
    pub capture_devices: Vec<String>,
    pub scroll: usize,
    pub follow: bool,
    pub view_height: usize,
    pub settings: Option<SettingsState>,
    pub modal: Option<Modal>,
    pub toasts: Vec<Toast>,
    pub hits: Hits,
    pub mouse: Option<(u16, u16)>,
    pub option_cache: HashMap<&'static str, Vec<Choice>>,
    pub saved_path: Option<PathBuf>,
    /// When the current transcript's first recording started; names its file.
    started_at: Option<chrono::DateTime<chrono::Local>>,
    /// Where the current transcript's audio is saved, without the extension,
    /// so a transcript saved later gets the same name.
    audio_base: Option<PathBuf>,
    last_autosave: Option<Instant>,
    /// Set after an auto save fails, so the error shows once rather than every few seconds.
    autosave_failed: bool,
    pub cache: Option<RenderCache>,
    pub quit: bool,
    pub tick: u64,
    pub devices: Vec<String>,
    pub default_device: Option<String>,
    pub settings_value_x: u16,
    pub last_mouse_move: bool,
    events: mpsc::UnboundedSender<AppEvent>,
    provider_tx: providers::EventTx,
    clipboard: Option<arboard::Clipboard>,
}

/// How often unsaved text is written to the transcript's file.
const AUTOSAVE_EVERY: Duration = Duration::from_secs(3);

pub fn ctrl_c(k: &KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char('c'))
}

impl App {
    pub fn new(cfg: Config, reg: Registry, demo: bool, events: mpsc::UnboundedSender<AppEvent>, provider_tx: providers::EventTx) -> Self {
        let mut transcript = Transcript::default();
        transcript.set_chinese(cfg.chinese());
        Self {
            cfg,
            providers: reg.providers,
            features: reg.features,
            feature_ctx: None,
            demo,
            transcript,
            rec: Rec::Idle,
            session: None,
            finishing: vec![],
            next_session: 1,
            restart_pending: false,
            rec_total: Duration::ZERO,
            rec_since: None,
            level: Level::default(),
            capture_devices: vec![],
            scroll: 0,
            follow: true,
            view_height: 10,
            settings: None,
            modal: None,
            toasts: vec![],
            hits: Hits::default(),
            mouse: None,
            option_cache: HashMap::new(),
            saved_path: None,
            started_at: None,
            audio_base: None,
            last_autosave: None,
            autosave_failed: false,
            cache: None,
            quit: false,
            tick: 0,
            devices: vec![],
            default_device: if demo { Some("Demo microphone".into()) } else { audio::default_input_name() },
            settings_value_x: 0,
            last_mouse_move: false,
            events,
            provider_tx,
            clipboard: None,
        }
    }

    /// Start the features and re-apply them whenever their settings change.
    pub fn start_features(&mut self, ctx: features::Context) {
        for f in &self.features {
            f.apply(&self.cfg.feature(f.id()), &ctx);
        }
        self.feature_ctx = Some(ctx);
    }

    pub fn stop_features(&mut self) {
        for f in &self.features {
            f.shutdown();
        }
    }

    // ---------- small helpers ----------

    pub fn provider(&self) -> Arc<dyn Provider> {
        let id = self.cfg.provider_id();
        self.providers.iter().find(|p| p.id() == id).cloned().unwrap_or_else(|| self.providers[0].clone())
    }

    pub fn provider_by_id(&self, id: &str) -> Option<Arc<dyn Provider>> {
        self.providers.iter().find(|p| p.id() == id).cloned()
    }

    pub fn feature_by_id(&self, id: &str) -> Option<Arc<dyn Feature>> {
        self.features.iter().find(|f| f.id() == id).cloned()
    }

    pub fn provider_settings(&self, id: &str) -> Settings {
        self.cfg.settings(id)
    }

    pub fn has_key(&self, p: &dyn Provider) -> bool {
        match p.env_var() {
            Some(env) if p.key_required() => providers::key_from(&self.cfg.settings(p.id()), env).is_some(),
            _ => true,
        }
    }

    pub fn diarization(&self) -> Diarization {
        let p = self.provider();
        p.diarization(&self.cfg.settings(p.id()))
    }

    pub fn elapsed(&self) -> Duration {
        self.rec_total + self.rec_since.map(|s| s.elapsed()).unwrap_or_default()
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        self.push_toast(text.into(), false);
    }

    pub fn toast_err(&mut self, text: impl Into<String>) {
        self.push_toast(text.into(), true);
    }

    fn push_toast(&mut self, text: String, error: bool) {
        if error {
            tracing::warn!("{text}");
        }
        self.toasts.retain(|t| t.text != text);
        self.toasts.push(Toast { text, error, at: Instant::now() });
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    /// Selectable settings pages in sidebar order: General, then each
    /// provider that has settings, then each feature.
    pub fn sections(&self) -> Vec<Scope> {
        let mut v = vec![Scope::General];
        v.extend(self.providers.iter().filter(|p| p.mode() != providers::Mode::Local).map(|p| Scope::Provider(p.id().into())));
        v.extend(self.features.iter().map(|f| Scope::Feature(f.id().into())));
        v
    }

    /// The sidebar: pages grouped under Providers and Features.
    pub fn nav(&self) -> Vec<Nav> {
        let mut v = vec![];
        let mut group = None;
        for (index, scope) in self.sections().into_iter().enumerate() {
            let g = match scope {
                Scope::General => None,
                Scope::Provider(_) => Some("Providers"),
                Scope::Feature(_) => Some("Features"),
            };
            if let Some(name) = g
                && g != group
            {
                v.push(Nav::Group(name));
            }
            group = g;
            v.push(Nav::Page { scope, index, nested: g.is_some() });
        }
        v
    }

    pub fn tab_scope(&self, tab: usize) -> Scope {
        self.sections().get(tab).cloned().unwrap_or(Scope::General)
    }

    pub fn scope_table(&self, scope: &Scope) -> Settings {
        match scope {
            Scope::General => self.cfg.general.clone(),
            Scope::Provider(id) => self.cfg.settings(id),
            Scope::Feature(id) => self.cfg.feature(id),
        }
    }

    pub fn scope_fields(&self, scope: &Scope) -> Vec<Field> {
        let t = self.scope_table(scope);
        match scope {
            Scope::General => general_schema(&self.providers),
            Scope::Provider(id) => self.provider_by_id(id).map(|p| p.schema(&t)).unwrap_or_default(),
            Scope::Feature(id) => self.feature_by_id(id).map(|f| f.schema(&t)).unwrap_or_default(),
        }
    }

    pub fn scope_buttons(&self, scope: &Scope) -> Vec<Button> {
        match scope {
            Scope::General => vec![],
            Scope::Provider(id) if *id == self.cfg.provider_id() => vec![TEST_KEY],
            Scope::Provider(_) => vec![TEST_KEY, USE_PROVIDER],
            Scope::Feature(id) => self.feature_by_id(id).map(|f| f.buttons(&self.cfg.feature(id))).unwrap_or_default(),
        }
    }

    pub fn items(&self, tab: usize) -> Vec<Item> {
        let scope = self.tab_scope(tab);
        let mut v: Vec<Item> = self.scope_fields(&scope).into_iter().map(Item::Field).collect();
        v.extend(self.scope_buttons(&scope).into_iter().map(Item::Button));
        v
    }

    /// Select options with any fetched ones merged in.
    pub fn options_for(&self, f: &Field) -> Vec<Choice> {
        let (Kind::Select { options, dynamic, .. } | Kind::MultiSelect { options, dynamic }) = &f.kind else { return vec![] };
        let mut v = options.clone();
        if let Some(src) = dynamic {
            let extra: Vec<Choice> = match *src {
                "devices" => self.devices.iter().map(|d| Choice::same(d)).collect(),
                other => self.option_cache.get(other).cloned().unwrap_or_default(),
            };
            for c in extra {
                if !v.iter().any(|x| x.value == c.value) {
                    v.push(c);
                }
            }
        }
        v
    }

    pub fn device_label(&self) -> String {
        if !self.capture_devices.is_empty() {
            return self.capture_devices.join(" + ");
        }
        let names: Vec<String> = self
            .cfg
            .devices()
            .into_iter()
            .map(|d| match d.as_str() {
                audio::SYSTEM_AUDIO => audio::SYSTEM_AUDIO_LABEL.into(),
                "" => self.default_device.clone().unwrap_or_else(|| "System default".into()),
                _ => d,
            })
            .collect();
        names.join(" + ")
    }

    fn save_config(&mut self) {
        if self.demo {
            return;
        }
        if let Err(e) = self.cfg.save() {
            self.toast_err(format!("Couldn't save settings: {e:#}"));
        }
    }

    // ---------- events ----------

    pub fn on_term(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.on_key(k),
            Event::Mouse(m) => self.on_mouse(m),
            Event::Paste(s) => self.on_paste(&s),
            _ => {}
        }
    }

    pub fn on_tick(&mut self) {
        self.tick += 1;
        if self.demo && self.rec == Rec::Recording {
            // Fake a speech-like level so the meter moves in the demo.
            let t = self.tick as f32;
            let v = 0.02 + 0.08 * ((t * 0.7).sin().abs() * (t * 0.23).cos().abs());
            self.level.set(v);
        }
        let now = Instant::now();
        self.toasts.retain(|t| now.duration_since(t.at) < Duration::from_secs(if t.error { 8 } else { 4 }));
        if let Some(s) = &self.session
            && s.stop_at.is_some_and(|t| t.elapsed() > Duration::from_secs(12))
        {
            s.task.abort();
            self.session_ended();
        }
        if self.last_autosave.is_none_or(|t| t.elapsed() >= AUTOSAVE_EVERY) {
            self.autosave();
        }
    }

    pub fn on_app_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::KeyTest { provider, result } => {
                if let Some(st) = &mut self.settings {
                    st.testing = false;
                    let name = self.providers.iter().find(|p| p.id() == provider).map(|p| p.name()).unwrap_or("");
                    st.status = Some(match result {
                        Ok(m) => (format!("✓ {name}: {m}"), false),
                        Err(e) => (format!("✗ {name}: {e}"), true),
                    });
                }
            }
            AppEvent::Notice { text, error } => self.push_toast(text, error),
            AppEvent::Options { source, result } => match result {
                Ok(list) => {
                    self.option_cache.insert(leak(source.clone()), list);
                    self.refresh_picker_items(&source);
                }
                Err(e) => {
                    if let Some(Modal::Picker(p)) = &mut self.modal {
                        p.loading = false;
                    }
                    self.toast_err(format!("Couldn't load the list: {e}"));
                }
            },
        }
    }

    pub fn on_provider_event(&mut self, id: u64, ev: ProviderEvent) {
        if self.session.as_ref().map(|s| s.id) != Some(id) {
            return;
        }
        match ev {
            ProviderEvent::Connected => {
                if self.rec == Rec::Connecting {
                    self.rec = Rec::Recording;
                    self.rec_since = Some(Instant::now());
                }
            }
            ProviderEvent::Interim(u) => self.transcript.set_interim(u),
            ProviderEvent::Final(u) => self.transcript.push(u),
            ProviderEvent::Info(s) => self.toast(s),
            ProviderEvent::Error(s) => self.toast_err(s),
            ProviderEvent::Ended => self.session_ended(),
        }
    }

    // ---------- recording ----------

    pub fn toggle_record(&mut self) {
        match self.rec {
            Rec::Idle => self.start(),
            Rec::Connecting | Rec::Recording => self.stop(),
            Rec::Stopping => {}
        }
    }

    pub fn start(&mut self) {
        match self.try_start() {
            Ok(()) => {}
            Err(StartError::NoKey(p)) => {
                self.toast_err(format!("Add your {} API key to start", p.name()));
                self.open_settings_at(Scope::Provider(p.id().to_string()));
            }
            Err(StartError::Other(e)) => self.toast_err(e),
        }
    }

    fn try_start(&mut self) -> Result<(), StartError> {
        if self.session.is_some() {
            return Ok(());
        }
        let p = self.provider();
        if !self.has_key(p.as_ref()) {
            return Err(StartError::NoKey(p));
        }
        let settings = self.cfg.settings(p.id());
        let (tx, rx) = mpsc::channel::<Vec<i16>>(400);
        let first = self.started_at.is_none();
        if first {
            self.started_at = Some(chrono::Local::now());
        }
        let recorder = if p.needs_audio() { self.start_recorder(p.sample_rate()) } else { None };
        let (capture, dummy) = if p.needs_audio() {
            let tap = recorder.as_ref().map(Recorder::tap);
            match Capture::start(&self.cfg.devices(), p.sample_rate(), tx, tap, self.level.clone()) {
                Ok(c) => (Some(c), None),
                Err(e) => {
                    if first {
                        // Nothing was recorded, so the next try gets its own time and name.
                        self.started_at = None;
                        self.audio_base = None;
                    }
                    return Err(StartError::Other(format!("Microphone: {e:#}")));
                }
            }
        } else {
            (None, Some(tx))
        };
        if let Some(c) = capture.as_ref().filter(|c| !c.missing.is_empty()) {
            let missing = c.missing.iter().map(|d| format!("\"{d}\"")).collect::<Vec<_>>().join(", ");
            let verb = if c.missing.len() == 1 { "isn't" } else { "aren't" };
            self.toast_err(format!("{missing} {verb} available; recording from {}", c.devices.join(" + ")));
        }
        self.capture_devices = capture.as_ref().map(|c| c.devices.clone()).unwrap_or_default();
        if let Some(r) = &recorder {
            self.toast(format!("Saving audio to {}", config::tilde(&r.path)));
        }
        let id = self.next_session;
        self.next_session += 1;
        let base = self.elapsed().as_secs_f64().max(self.transcript.duration());
        let sink = EventSink::new(self.provider_tx.clone(), id, base, p.sample_rate());
        let task = tokio::spawn(providers::run_session(p, settings, rx, sink));
        self.session = Some(Session { id, capture, recorder, dummy, task, stop_at: None });
        self.rec = Rec::Connecting;
        self.follow = true;
        Ok(())
    }

    /// Starts saving audio if that's turned on. Failing to is no reason not to transcribe.
    fn start_recorder(&mut self, rate: u32) -> Option<Recorder> {
        if !self.cfg.save_audio() {
            return None;
        }
        let base = self.audio_base();
        let events = self.events.clone();
        let failed = move |path: &std::path::Path, e: std::io::Error| {
            let text = format!("Couldn't save audio to {}: {e}", config::tilde(path));
            tracing::error!("{text}");
            let _ = events.send(AppEvent::Notice { text, error: true });
        };
        match Recorder::start(&base, rate, failed) {
            Ok(r) => {
                self.audio_base = Some(base);
                Some(r)
            }
            Err(e) => {
                self.toast_err(format!("Couldn't save audio in {}: {e}", config::tilde(&self.cfg.save_dir())));
                None
            }
        }
    }

    /// Where to save audio, without the extension: next to the transcript, under the same name.
    fn audio_base(&self) -> PathBuf {
        match (&self.saved_path, &self.audio_base) {
            (Some(p), _) => p.with_file_name(p.file_stem().unwrap_or_default()),
            (None, Some(b)) => b.clone(),
            (None, None) => self.new_base_in(&self.cfg.save_dir()),
        }
    }

    /// Whether the running recording's audio is being saved.
    pub fn saving_audio(&self) -> bool {
        self.session.as_ref().and_then(|s| s.recorder.as_ref()).is_some_and(Recorder::is_saving)
    }

    pub fn stop(&mut self) {
        if let Some(s) = &mut self.session {
            // Closing the audio channel tells the provider to flush and finish.
            s.capture.take();
            s.dummy.take();
            let recorder = s.recorder.take();
            s.stop_at = Some(Instant::now());
            self.rec = Rec::Stopping;
            if let Some(t) = self.rec_since.take() {
                self.rec_total += t.elapsed();
            }
            self.level.set(0.0);
            self.finish_recorder(recorder);
        }
    }

    /// Finishes an audio file without holding up the window, however slow the disk is.
    fn finish_recorder(&mut self, recorder: Option<Recorder>) {
        self.finishing.retain(|t| !t.is_finished());
        self.finishing.extend(recorder.and_then(Recorder::finish));
    }

    fn session_ended(&mut self) {
        if let Some(t) = self.rec_since.take() {
            self.rec_total += t.elapsed();
        }
        if let Some(mut s) = self.session.take() {
            s.capture.take();
            self.finish_recorder(s.recorder.take());
        }
        self.capture_devices.clear();
        self.transcript.set_interim(vec![]);
        self.rec = Rec::Idle;
        self.level.set(0.0);
        self.autosave();
        if std::mem::take(&mut self.restart_pending) {
            self.start();
        }
    }

    /// Apply a provider/device change to a running session.
    fn restart_if_recording(&mut self) {
        if matches!(self.rec, Rec::Connecting | Rec::Recording) {
            self.restart_pending = true;
            self.stop();
        }
    }

    /// Ends the session at once and waits for audio files to be complete.
    pub fn abort(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.capture.take();
            s.task.abort();
            self.finish_recorder(s.recorder.take());
        }
        for t in self.finishing.drain(..) {
            let _ = t.join();
        }
    }

    // ---------- transcript actions ----------

    pub fn copy(&mut self) {
        if self.transcript.is_empty() {
            self.toast("Nothing to copy yet");
            return;
        }
        let text = self.transcript.export(false, self.cfg.show_timestamps());
        let words = self.transcript.word_count();
        self.copy_text(text);
        self.toast(format!("Copied {} word{}", fmt_num(words), if words == 1 { "" } else { "s" }));
    }

    fn copy_text(&mut self, text: String) {
        if self.clipboard.is_none() {
            self.clipboard = arboard::Clipboard::new().ok();
        }
        let ok = self.clipboard.as_mut().map(|c| c.set_text(text.clone()).is_ok()).unwrap_or(false);
        if !ok {
            // Terminal clipboard (OSC 52), works over SSH in most terminals.
            use base64::Engine;
            use std::io::Write;
            let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
            let mut out = std::io::stdout();
            let _ = write!(out, "\x1b]52;c;{b64}\x07");
            let _ = out.flush();
        }
    }

    pub fn open_save(&mut self, then_quit: bool) {
        if self.transcript.is_empty() {
            self.toast("Nothing to save yet");
            if then_quit {
                self.quit = true;
            }
            return;
        }
        let path = self.saved_path.clone().unwrap_or_else(|| self.new_file_in(&self.cfg.save_dir()));
        self.modal = Some(Modal::Input(InputModal {
            title: "Save transcript".into(),
            hint: "Ends in .md for Markdown, anything else saves plain text.".into(),
            input: TextInput::new(config::tilde(&path)),
            kind: InputKind::Save { then_quit },
            error: None,
            overwrite_ok: self.saved_path.clone(),
        }));
    }

    fn save_to(&mut self, raw: &str, then_quit: bool) {
        let mut path = config::expand_home(raw);
        if raw.trim().is_empty() {
            self.set_input_error("Enter a file path");
            return;
        }
        if path.is_dir() {
            path = self.new_file_in(&path);
        }
        if path.exists() {
            let confirmed = matches!(&self.modal, Some(Modal::Input(m)) if m.overwrite_ok.as_ref() == Some(&path));
            if !confirmed {
                if let Some(Modal::Input(m)) = &mut self.modal {
                    m.overwrite_ok = Some(path.clone());
                    m.error = Some("File exists. Press Enter again to overwrite.".into());
                }
                return;
            }
        }
        match self.write_transcript(&path) {
            Ok(()) => {
                self.autosave_failed = false;
                self.modal = None;
                self.transcript.dirty = false;
                self.toast(format!("Saved to {}", config::tilde(&path)));
                self.saved_path = Some(path);
                if then_quit {
                    self.quit = true;
                }
            }
            Err(e) => self.set_input_error(&format!("Couldn't save: {e}")),
        }
    }

    /// A file in `dir` named after when the transcript started, never one that exists.
    fn new_file_in(&self, dir: &std::path::Path) -> PathBuf {
        let ext = format!(".{}", self.cfg.export_ext());
        self.audio_base
            .as_ref()
            .filter(|b| b.parent() == Some(dir))
            .map(|b| with_suffix(b, &ext))
            .filter(|p| !p.exists())
            .unwrap_or_else(|| with_suffix(&self.new_base_in(dir), &ext))
    }

    /// A path in `dir`, without an extension, that no transcript or audio file uses.
    fn new_base_in(&self, dir: &std::path::Path) -> PathBuf {
        let stem = self.started_at.unwrap_or_else(chrono::Local::now).format("%Y-%m-%d_%H%M").to_string();
        (1..)
            .map(|n| dir.join(if n == 1 { stem.clone() } else { format!("{stem}-{n}") }))
            .find(|b| [".md", ".txt", ".wav"].iter().all(|ext| !with_suffix(b, ext).exists()))
            .expect("some name is free")
    }

    /// Writes the transcript to `path`: Markdown for .md, plain text otherwise.
    /// Goes through a temporary file, so a crash never leaves half a transcript.
    fn write_transcript(&self, path: &std::path::Path) -> std::io::Result<()> {
        let markdown = path.extension().is_some_and(|e| e == "md" || e == "markdown");
        let text = self.transcript.export(markdown, self.cfg.show_timestamps());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = path.with_file_name(format!(".{name}.tmp"));
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }

    /// Saves unsaved text to the transcript's file when auto save is on.
    /// The first save picks the file; later ones keep writing to it.
    pub fn autosave(&mut self) {
        self.last_autosave = Some(Instant::now());
        if !self.cfg.auto_save() || !self.transcript.dirty || self.transcript.is_empty() {
            return;
        }
        let first = self.saved_path.is_none();
        let path = self.saved_path.clone().unwrap_or_else(|| self.new_file_in(&self.cfg.save_dir()));
        match self.write_transcript(&path) {
            Ok(()) => {
                self.transcript.dirty = false;
                self.autosave_failed = false;
                if first {
                    self.toast(format!("Auto saving to {}", config::tilde(&path)));
                }
                self.saved_path = Some(path);
            }
            Err(e) => {
                if !std::mem::replace(&mut self.autosave_failed, true) {
                    self.toast_err(format!("Couldn't auto save to {}: {e}", config::tilde(&path)));
                }
            }
        }
    }

    fn set_input_error(&mut self, e: &str) {
        if let Some(Modal::Input(m)) = &mut self.modal {
            m.error = Some(e.to_string());
        }
    }

    pub fn request_clear(&mut self) {
        if self.transcript.is_empty() && self.transcript.interim.is_empty() {
            return;
        }
        self.autosave();
        if self.transcript.dirty {
            self.modal = Some(Modal::Confirm(Confirm {
                title: "Clear transcript?".into(),
                body: "The current transcript hasn't been saved. Clearing it can't be undone.".into(),
                buttons: vec![("c", "Clear"), ("Esc", "Cancel")],
                selected: 1,
                kind: ConfirmKind::Clear,
            }));
        } else {
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.transcript.clear();
        self.saved_path = None;
        self.audio_base = None;
        self.started_at = if self.session.is_some() { Some(chrono::Local::now()) } else { None };
        self.switch_recorder();
        self.scroll = 0;
        self.follow = true;
        if self.session.is_none() {
            self.rec_total = Duration::ZERO;
        }
        self.toast("Transcript cleared");
    }

    /// Gives the new transcript its own audio file. The old one is kept.
    fn switch_recorder(&mut self) {
        let base = self.audio_base();
        let Some(r) = self.session.as_mut().and_then(|s| s.recorder.as_mut()) else {
            return;
        };
        match r.switch(&base) {
            Ok(()) => self.audio_base = Some(base),
            Err(e) => self.toast_err(format!("Couldn't start a new audio file, so audio still goes to the old one: {e}")),
        }
    }

    pub fn request_quit(&mut self) {
        self.autosave();
        if self.transcript.dirty && !self.transcript.is_empty() {
            let words = self.transcript.word_count();
            self.modal = Some(Modal::Confirm(Confirm {
                title: "Save before quitting?".into(),
                body: format!("Your transcript ({} words) hasn't been saved.", fmt_num(words)),
                buttons: vec![("s", "Save"), ("d", "Discard"), ("Esc", "Cancel")],
                selected: 0,
                kind: ConfirmKind::Quit,
            }));
        } else {
            self.quit = true;
        }
    }

    pub fn rename_speaker(&mut self, key: String) {
        let current = self.transcript.speaker_name(&key);
        self.modal = Some(Modal::Input(InputModal {
            title: format!("Rename {current}"),
            hint: "Applies to the whole transcript. Leave empty to reset.".into(),
            input: TextInput::new(current),
            kind: InputKind::Rename(key),
            error: None,
            overwrite_ok: None,
        }));
    }

    fn pick_speaker(&mut self) {
        let speakers = self.transcript.speakers().to_vec();
        match speakers.len() {
            0 => self.toast("No speakers yet. Speaker labels appear once people talk."),
            1 => self.rename_speaker(speakers[0].clone()),
            _ => {
                let items = speakers.iter().map(|k| Choice::new(k.clone(), self.transcript.speaker_name(k))).collect();
                self.open_picker("Rename which speaker?", items, PickerKind::Speaker, String::new(), false, false);
            }
        }
    }

    fn toggle_diarization(&mut self) {
        let p = self.provider();
        let Some(key) = p.speaker_labels_key() else {
            self.toast(format!("{} doesn't label speakers in real time", p.name()));
            return;
        };
        let scope = Scope::Provider(p.id().to_string());
        let on = !get_bool(&self.cfg.settings(p.id()), key);
        self.set_value(&scope, key, on.into());
        let note = if matches!(self.rec, Rec::Recording | Rec::Connecting) { " (from the next start)" } else { "" };
        self.toast(format!("Speaker labels {}{note}", if on { "on" } else { "off" }));
    }

    // ---------- commands from MCP clients and `mur` commands ----------

    pub fn on_command(&mut self, req: Request) {
        let reply = self.run_command(req.from, req.command);
        let _ = req.reply.send(reply);
    }

    fn run_command(&mut self, from: Client, c: Command) -> control::Reply {
        let by = match from {
            Client::Mcp => "by an MCP client",
            Client::Cli => "from the command line",
        };
        match c {
            Command::Status => Ok(to_json(&self.status())),
            Command::Transcript { format, timestamps, from_segment, last_secs } => {
                let ts = timestamps.unwrap_or_else(|| self.cfg.show_timestamps());
                let start = match last_secs {
                    Some(secs) => from_segment.max(self.first_segment_within(secs)),
                    None => from_segment,
                };
                if format == Format::Json {
                    return Ok(to_json(&self.segments(start)));
                }
                let text = self.transcript.export_from(start, format == Format::Markdown, ts);
                Ok(match text {
                    // `mur transcript` prints nothing, so its output stays the transcript.
                    _ if from == Client::Cli => text,
                    _ if self.transcript.is_empty() => "The transcript is empty.".into(),
                    t if t.is_empty() && last_secs.is_some() => "Nothing was transcribed in that time.".into(),
                    t if t.is_empty() => "No segments from there on.".into(),
                    t => t,
                })
            }
            Command::Start => {
                match self.rec {
                    Rec::Idle => {}
                    Rec::Stopping => return Err("murmur is still finishing the previous recording. Try again in a moment.".into()),
                    Rec::Connecting | Rec::Recording => return Ok("Already recording.".into()),
                }
                match self.try_start() {
                    Ok(()) => {
                        let p = self.provider();
                        self.toast(format!("Recording started {by}"));
                        Ok(format!("Recording with {} ({}) from {}.", p.name(), p.summary(&self.cfg.settings(p.id())), self.device_label()))
                    }
                    Err(StartError::NoKey(p)) => {
                        let env = p.env_var().map(|e| format!(" or set ${e}")).unwrap_or_default();
                        Err(match from {
                            Client::Mcp => format!("There's no {} API key. The user has to add one in murmur's settings{env}.", p.name()),
                            Client::Cli => format!("There's no {} API key. Add one in murmur's settings (press ,){env}.", p.name()),
                        })
                    }
                    Err(StartError::Other(e)) => Err(e),
                }
            }
            Command::Stop => {
                if self.session.is_none() || self.rec == Rec::Stopping {
                    return Ok("Not recording.".into());
                }
                self.stop();
                self.toast(format!("Recording stopped {by}"));
                Ok("Stopping. The provider finalizes the last words before the session ends.".into())
            }
            Command::Clear { force } => {
                self.autosave();
                if self.transcript.dirty && !self.transcript.is_empty() && !force {
                    let words = self.transcript.word_count();
                    let how = match from {
                        Client::Mcp => "Pass force: true",
                        Client::Cli => "Run `mur clear --force`",
                    };
                    return Err(format!("The transcript has {} unsaved words. {how} to delete it anyway.", fmt_num(words)));
                }
                self.clear();
                Ok("Cleared the transcript.".into())
            }
            Command::RenameSpeaker { speaker, name } => {
                if !self.transcript.speakers().contains(&speaker) {
                    let known = self.transcript.speakers().join(", ");
                    let known = if known.is_empty() { "none yet".into() } else { known };
                    return Err(format!("No speaker with id \"{speaker}\". Known ids: {known}."));
                }
                self.transcript.rename(&speaker, &name);
                Ok(format!("{speaker} is now shown as {}.", self.transcript.speaker_name(&speaker)))
            }
        }
    }

    fn status(&self) -> control::Status {
        let p = self.provider();
        let s = self.cfg.settings(p.id());
        let t = &self.transcript;
        control::Status {
            state: match self.rec {
                Rec::Idle => "idle",
                Rec::Connecting => "connecting",
                Rec::Recording => "recording",
                Rec::Stopping => "stopping",
            },
            provider: p.id().into(),
            provider_name: p.name().into(),
            provider_summary: p.summary(&s),
            device: self.device_label(),
            elapsed_secs: (self.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            segments: t.segments.len(),
            words: t.word_count(),
            speakers: t.speakers().iter().map(|k| control::Speaker { id: k.clone(), name: t.speaker_name(k) }).collect(),
            speaker_labels: match self.diarization() {
                Diarization::On => "on",
                Diarization::Off => "off",
                Diarization::Unsupported => "unsupported",
            },
            unsaved: t.dirty && !t.is_empty(),
            saved_path: self.saved_path.as_deref().map(config::tilde),
            timestamps: self.cfg.show_timestamps(),
        }
    }

    /// The first segment that ends within the last `secs` of recording time.
    /// Counted back from now while recording, so silence counts too.
    fn first_segment_within(&self, secs: f64) -> usize {
        let segments = &self.transcript.segments;
        let latest = segments.last().map(|u| u.end).unwrap_or(0.0).max(self.elapsed().as_secs_f64());
        let cutoff = latest - secs.max(0.0);
        segments.iter().position(|u| u.end >= cutoff).unwrap_or(segments.len())
    }

    fn segments(&self, from: usize) -> control::Segments {
        let t = &self.transcript;
        let segments = t
            .segments
            .iter()
            .enumerate()
            .skip(from)
            .map(|(index, u)| control::Segment {
                index,
                speaker_id: u.speaker.clone(),
                speaker: u.speaker.as_deref().map(|k| t.speaker_name(k)),
                start: (u.start * 100.0).round() / 100.0,
                end: (u.end * 100.0).round() / 100.0,
                text: u.text.trim().to_string(),
            })
            .collect();
        let interim = t.interim.iter().map(|u| u.text.trim()).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
        control::Segments { segments, next_segment: t.segments.len(), interim }
    }

    // ---------- pickers ----------

    fn open_picker(&mut self, title: &str, items: Vec<Choice>, kind: PickerKind, current: String, custom: bool, refreshable: bool) {
        let selected = items.iter().position(|c| c.value == current).unwrap_or(0);
        self.modal = Some(Modal::Picker(Picker {
            title: title.into(),
            items,
            filter: TextInput::default(),
            selected,
            offset: selected.saturating_sub(5),
            kind,
            custom,
            loading: false,
            current,
            refreshable,
            multi: false,
            checked: vec![],
        }));
    }

    fn pick_provider(&mut self) {
        let items = self
            .providers
            .iter()
            .map(|p| {
                let s = self.cfg.settings(p.id());
                let key = if self.has_key(p.as_ref()) { "" } else { "  · no key" };
                Choice::new(p.id(), format!("{}  ({}){key}", p.name(), p.summary(&s)))
            })
            .collect();
        self.open_picker("Provider", items, PickerKind::Provider, self.cfg.provider_id(), false, false);
    }

    /// Device enumeration is slow, so it's cached and refreshed when a list opens.
    pub fn refresh_devices(&mut self) {
        self.devices = audio::list_input_devices();
        self.default_device = audio::default_input_name();
    }

    fn pick_device(&mut self) {
        self.refresh_devices();
        if let Some(f) = self.scope_fields(&Scope::General).into_iter().find(|f| f.key == "device") {
            self.open_field_picker(Scope::General, &f);
        }
    }

    fn open_field_picker(&mut self, scope: Scope, f: &Field) {
        if let Kind::MultiSelect { dynamic, .. } = &f.kind {
            let kind = PickerKind::Field { scope: scope.clone(), key: f.key.to_string(), source: *dynamic };
            let checked = schema::get_values(&self.scope_table(&scope), f.key);
            self.open_picker(f.label, self.options_for(f), kind, String::new(), false, false);
            if let Some(Modal::Picker(p)) = &mut self.modal {
                p.multi = true;
                p.checked = checked;
                p.selected = p.items.iter().position(|c| p.checked.contains(&c.value)).unwrap_or(0);
                p.offset = p.selected.saturating_sub(5);
            }
            return;
        }
        let Kind::Select { custom, dynamic, .. } = &f.kind else { return };
        let current = get_str(&self.scope_table(&scope), f.key);
        let items = self.options_for(f);
        let source = *dynamic;
        let refreshable = source.is_some_and(|s| s != "devices");
        self.open_picker(f.label, items, PickerKind::Field { scope: scope.clone(), key: f.key.to_string(), source }, current, *custom, refreshable);
        if let Some(src) = source.filter(|s| *s != "devices" && !self.option_cache.contains_key(s)) {
            self.fetch_options(src, &scope);
        }
    }

    fn fetch_options(&mut self, source: &'static str, scope: &Scope) {
        let Scope::Provider(id) = scope else { return };
        let Some(p) = self.provider_by_id(id) else { return };
        if let Some(Modal::Picker(pk)) = &mut self.modal {
            pk.loading = true;
        }
        let s = self.cfg.settings(id);
        let tx = self.events.clone();
        tokio::spawn(async move {
            let result = p.fetch_options(source, &s).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(AppEvent::Options { source: source.to_string(), result });
        });
    }

    fn refresh_picker_items(&mut self, source: &str) {
        let field = match &self.modal {
            Some(Modal::Picker(Picker { kind: PickerKind::Field { scope, key, source: Some(s) }, .. })) if *s == source => {
                self.scope_fields(scope).into_iter().find(|f| f.key == key)
            }
            _ => None,
        };
        if let Some(f) = field {
            let items = self.options_for(&f);
            if let Some(Modal::Picker(p)) = &mut self.modal {
                p.items = items;
                p.loading = false;
                p.selected = p.items.iter().position(|c| c.value == p.current).unwrap_or(0);
            }
        }
    }

    fn picker_choose(&mut self, idx: usize) {
        if let Some(Modal::Picker(p)) = &mut self.modal
            && p.multi
        {
            if let Some(c) = p.visible().get(idx) {
                p.selected = idx;
                match p.checked.iter().position(|v| *v == c.value) {
                    Some(i) => _ = p.checked.remove(i),
                    None => p.checked.push(c.value.clone()),
                }
            }
            return;
        }
        let Some(Modal::Picker(p)) = self.modal.take() else { return };
        let Some(choice) = p.visible().get(idx).cloned() else {
            self.modal = Some(Modal::Picker(p));
            return;
        };
        match p.kind {
            PickerKind::Provider => self.set_value(&Scope::General, "provider", choice.value.into()),
            PickerKind::Field { scope, key, .. } => self.set_value(&scope, &key, choice.value.into()),
            PickerKind::Speaker => self.rename_speaker(choice.value),
        }
    }

    /// Save a multi-select picker's checked items, in the list's order.
    fn picker_apply(&mut self) {
        let Some(Modal::Picker(p)) = self.modal.take() else { return };
        let PickerKind::Field { scope, key, .. } = &p.kind else { return };
        let mut values: Vec<String> = p.items.iter().filter(|c| p.checked.contains(&c.value)).map(|c| c.value.clone()).collect();
        // Keep a checked value that is no longer listed, such as an unplugged device.
        let unlisted: Vec<String> = p.checked.iter().filter(|v| !values.contains(v)).cloned().collect();
        values.extend(unlisted);
        let v = toml::Value::Array(values.into_iter().map(toml::Value::String).collect());
        self.set_value(scope, key, v);
    }

    // ---------- settings ----------

    pub fn open_settings(&mut self) {
        self.refresh_devices();
        let active = Scope::Provider(self.cfg.provider_id());
        let tab = self.sections().iter().position(|s| *s == active).unwrap_or(0);
        self.settings = Some(SettingsState { tab, ..Default::default() });
    }

    fn open_settings_at(&mut self, scope: Scope) {
        let tab = self.sections().iter().position(|s| *s == scope);
        self.settings = Some(SettingsState { tab: tab.unwrap_or(0), ..Default::default() });
        // Start typing the key right away.
        if let Some(Item::Field(f)) = self.items(tab.unwrap_or(0)).first()
            && matches!(f.kind, Kind::Secret { .. })
        {
            self.begin_edit(0);
        }
    }

    pub fn set_value(&mut self, scope: &Scope, key: &str, v: toml::Value) {
        let changed = self.scope_table(scope).get(key) != Some(&v);
        let effect =
            if changed { self.scope_fields(scope).iter().find(|f| f.key == key).map(|f| f.effect).unwrap_or_default() } else { Effect::None };
        match scope {
            Scope::General => {
                self.cfg.general.insert(key.into(), v);
                if key == "chinese" {
                    self.transcript.set_chinese(self.cfg.chinese());
                }
            }
            Scope::Provider(id) => {
                let p = self.provider_by_id(id);
                let t = self.cfg.providers.entry(id.clone()).or_default();
                t.insert(key.into(), v);
                if let Some(p) = p {
                    providers::fill(p.as_ref(), t);
                }
            }
            Scope::Feature(id) => {
                let f = self.feature_by_id(id);
                let t = self.cfg.features.entry(id.clone()).or_default();
                t.insert(key.into(), v);
                if let Some(f) = f {
                    features::fill(f.as_ref(), t);
                    if let Some(ctx) = &self.feature_ctx {
                        f.apply(t, ctx);
                    }
                }
            }
        }
        let restart = effect == Effect::RestartRecording;
        if effect == Effect::Rerender {
            self.cache = None;
        }
        self.save_config();
        if let Some(st) = &mut self.settings {
            let pending = matches!(self.rec, Rec::Recording | Rec::Connecting) && matches!(scope, Scope::Provider(_)) && !restart;
            let note = if pending { " · applies from the next start" } else { "" };
            st.status = Some((format!("Saved{note}"), false));
        }
        if restart {
            self.restart_if_recording();
        }
    }

    fn settings_focus_item(&self) -> Option<(Scope, Item)> {
        let st = self.settings.as_ref()?;
        let items = self.items(st.tab);
        items.get(st.focus).cloned().map(|i| (self.tab_scope(st.tab), i))
    }

    fn begin_edit(&mut self, idx: usize) {
        let Some(st) = &self.settings else { return };
        let scope = self.tab_scope(st.tab);
        let Some(Item::Field(f)) = self.items(st.tab).get(idx).cloned() else { return };
        let t = self.scope_table(&scope);
        let text = match &f.kind {
            Kind::Tags { .. } => schema::get_list(&t, f.key).join(", "),
            _ => schema::display_value(&f, &t),
        };
        if let Some(st) = &mut self.settings {
            st.focus = idx;
            st.editing = Some(TextInput::new(text));
        }
    }

    fn commit_edit(&mut self) {
        let Some(st) = &mut self.settings else { return };
        let Some(input) = st.editing.take() else { return };
        let Some((scope, Item::Field(f))) = self.settings_focus_item() else { return };
        let raw = input.value.trim().to_string();
        let v: Result<toml::Value, String> = match &f.kind {
            Kind::Secret { .. } | Kind::Text { .. } | Kind::Select { .. } => Ok(raw.into()),
            Kind::MultiSelect { .. } => return,
            Kind::Tags { .. } => Ok(schema::parse_tags(&raw)),
            Kind::Int { min, max, .. } => {
                raw.parse::<i64>().map(|n| n.clamp(*min, *max).into()).map_err(|_| format!("\"{raw}\" isn't a whole number"))
            }
            Kind::Float { min, max, .. } => raw.parse::<f64>().map(|n| n.clamp(*min, *max).into()).map_err(|_| format!("\"{raw}\" isn't a number")),
            Kind::Bool { .. } => return,
        };
        match v {
            Ok(v) => {
                if self.scope_table(&scope).get(f.key) != Some(&v) {
                    self.set_value(&scope, f.key, v);
                }
            }
            Err(e) => {
                if let Some(st) = &mut self.settings {
                    st.status = Some((e, true));
                }
            }
        }
    }

    /// Enter/click on a settings row.
    fn activate(&mut self, idx: usize) {
        let Some(st) = &mut self.settings else { return };
        st.focus = idx;
        let Some((scope, item)) = self.settings_focus_item() else { return };
        match item {
            Item::Field(f) => match &f.kind {
                Kind::Bool { .. } => {
                    let v = !get_bool(&self.scope_table(&scope), f.key);
                    self.set_value(&scope, f.key, v.into());
                }
                Kind::Select { .. } | Kind::MultiSelect { .. } => self.open_field_picker(scope, &f),
                _ => self.begin_edit(idx),
            },
            Item::Button(b) => self.press(&scope, b.id),
        }
    }

    fn press(&mut self, scope: &Scope, id: &str) {
        match (scope, id) {
            (Scope::Provider(_), "test_key") => self.test_key(),
            (Scope::Provider(pid), "use_provider") => {
                let name = self.provider_by_id(pid).map(|p| p.name()).unwrap_or_default();
                self.set_value(&Scope::General, "provider", pid.clone().into());
                self.set_status(format!("{name} is now the active provider"), false);
            }
            (Scope::Feature(fid), _) => {
                let Some(f) = self.feature_by_id(fid) else { return };
                match f.press(id, &self.cfg.feature(fid)) {
                    Ok(Outcome::Message(m)) => self.set_status(m, false),
                    Ok(Outcome::Copy { text, message }) => {
                        self.copy_text(text);
                        self.set_status(message, false);
                    }
                    Err(e) => self.set_status(e, true),
                }
            }
            _ => {}
        }
    }

    fn set_status(&mut self, text: String, error: bool) {
        if let Some(st) = &mut self.settings {
            st.status = Some((text, error));
        }
    }

    /// Left/right on a settings row.
    fn adjust(&mut self, dir: i64) {
        let Some((scope, Item::Field(f))) = self.settings_focus_item() else { return };
        let t = self.scope_table(&scope);
        let v: toml::Value = match &f.kind {
            Kind::Bool { .. } => (!get_bool(&t, f.key)).into(),
            Kind::Int { min, max, step, .. } => (get_int(&t, f.key) + dir * step).clamp(*min, *max).into(),
            Kind::Float { min, max, step, .. } => {
                let x = get_float(&t, f.key) + dir as f64 * step;
                ((x.clamp(*min, *max) * 100.0).round() / 100.0).into()
            }
            Kind::Select { .. } => {
                let opts = self.options_for(&f);
                if opts.is_empty() {
                    return;
                }
                let cur = get_str(&t, f.key);
                let i = opts.iter().position(|c| c.value == cur).map(|i| i as i64).unwrap_or(-1);
                let n = opts.len() as i64;
                let next = (i + dir).rem_euclid(n) as usize;
                opts[next].value.clone().into()
            }
            _ => return,
        };
        self.set_value(&scope, f.key, v);
    }

    fn test_key(&mut self) {
        let Some(st) = &self.settings else { return };
        let Scope::Provider(id) = self.tab_scope(st.tab) else { return };
        let Some(p) = self.provider_by_id(&id) else { return };
        let s = self.cfg.settings(&id);
        if let Some(st) = &mut self.settings {
            st.testing = true;
            st.status = Some((format!("Testing {} key…", p.name()), false));
        }
        let tx = self.events.clone();
        tokio::spawn(async move {
            let result = p.test_key(&s).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(AppEvent::KeyTest { provider: id, result });
        });
    }

    fn settings_move(&mut self, d: i64) {
        let Some(st) = &self.settings else { return };
        let n = self.items(st.tab).len() as i64;
        if n == 0 {
            return;
        }
        if let Some(st) = &mut self.settings {
            st.focus = (st.focus as i64 + d).clamp(0, n - 1) as usize;
        }
    }

    fn settings_tab(&mut self, tab: usize) {
        self.commit_edit();
        let n = self.sections().len();
        if let Some(st) = &mut self.settings {
            st.tab = tab % n;
            st.focus = 0;
            st.offset = 0;
            st.status = None;
            st.reveal = false;
        }
    }

    fn close_settings(&mut self) {
        self.commit_edit();
        self.settings = None;
    }

    // ---------- input dispatch ----------

    fn on_paste(&mut self, s: &str) {
        let s = s.trim_end_matches(['\n', '\r']);
        match &mut self.modal {
            Some(Modal::Input(m)) => m.input.insert_str(s),
            Some(Modal::Picker(p)) => {
                p.filter.insert_str(s);
                p.selected = 0;
                p.offset = 0;
            }
            Some(_) => {}
            None => {
                if let Some(st) = &mut self.settings {
                    if let Some(e) = &mut st.editing {
                        e.insert_str(s.trim());
                    } else if let Some((_, Item::Field(f))) = self.settings_focus_item() {
                        // Pasting onto a text field starts editing it with the pasted text.
                        if matches!(f.kind, Kind::Secret { .. } | Kind::Text { .. } | Kind::Tags { .. })
                            && let Some(st) = &mut self.settings
                        {
                            st.editing = Some(TextInput::new(s.trim()));
                        }
                    }
                }
            }
        }
    }

    fn on_key(&mut self, k: KeyEvent) {
        self.last_mouse_move = false;
        if self.modal.is_some() {
            return self.modal_key(k);
        }
        if self.settings.is_some() {
            return self.settings_key(k);
        }
        if ctrl_c(&k) {
            return self.request_quit();
        }
        match k.code {
            KeyCode::Char(' ') | KeyCode::Enter => self.toggle_record(),
            KeyCode::Char('c') | KeyCode::Char('y') => self.copy(),
            KeyCode::Char('s') => self.open_save(false),
            KeyCode::Char('x') => self.request_clear(),
            KeyCode::Char(',') | KeyCode::Char('o') => self.open_settings(),
            KeyCode::Char('?') | KeyCode::Char('h') | KeyCode::F(1) => self.modal = Some(Modal::Help),
            KeyCode::Char('q') | KeyCode::Esc => self.request_quit(),
            KeyCode::Char('p') => self.pick_provider(),
            KeyCode::Char('d') => self.pick_device(),
            KeyCode::Char('r') => self.pick_speaker(),
            KeyCode::Char('l') => self.toggle_diarization(),
            KeyCode::Char('t') => {
                let on = !self.cfg.show_timestamps();
                self.set_value(&Scope::General, "show_timestamps", on.into());
                self.toast(if on { "Timestamps on" } else { "Timestamps off" });
            }
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1),
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll_by(-(self.view_height as i64 - 2).max(1)),
            KeyCode::PageDown | KeyCode::Char('f') => self.scroll_by((self.view_height as i64 - 2).max(1)),
            KeyCode::Home | KeyCode::Char('g') => {
                self.scroll = 0;
                self.follow = false;
            }
            KeyCode::End | KeyCode::Char('G') => self.follow = true,
            _ => {}
        }
    }

    pub fn total_lines(&self) -> usize {
        self.cache.as_ref().map(|c| c.lines.len()).unwrap_or(0)
    }

    pub fn max_scroll(&self) -> usize {
        self.total_lines().saturating_sub(self.view_height)
    }

    fn scroll_by(&mut self, d: i64) {
        let max = self.max_scroll();
        let cur = if self.follow { max } else { self.scroll.min(max) };
        let next = (cur as i64 + d).clamp(0, max as i64) as usize;
        self.scroll = next;
        self.follow = next >= max;
    }

    fn settings_key(&mut self, k: KeyEvent) {
        if ctrl_c(&k) {
            return self.request_quit();
        }
        let editing = self.settings.as_ref().is_some_and(|s| s.editing.is_some());
        if editing {
            match k.code {
                KeyCode::Enter => self.commit_edit(),
                KeyCode::Tab | KeyCode::Down => {
                    self.commit_edit();
                    self.settings_move(1);
                }
                KeyCode::BackTab | KeyCode::Up => {
                    self.commit_edit();
                    self.settings_move(-1);
                }
                KeyCode::Esc => {
                    if let Some(st) = &mut self.settings {
                        st.editing = None;
                    }
                }
                _ => {
                    if let Some(e) = self.settings.as_mut().and_then(|s| s.editing.as_mut()) {
                        e.handle(&k);
                    }
                }
            }
            return;
        }
        let tab = self.settings.as_ref().map(|s| s.tab).unwrap_or(0);
        let n = self.sections().len();
        match k.code {
            KeyCode::Esc | KeyCode::Char(',') | KeyCode::Char('q') => self.close_settings(),
            KeyCode::Up | KeyCode::Char('k') => self.settings_move(-1),
            KeyCode::Down | KeyCode::Char('j') => self.settings_move(1),
            KeyCode::Home => self.settings_move(-1000),
            KeyCode::End => self.settings_move(1000),
            KeyCode::Tab | KeyCode::Char(']') => self.settings_tab(tab + 1),
            KeyCode::BackTab | KeyCode::Char('[') => self.settings_tab(tab + n - 1),
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i < n {
                    self.settings_tab(i);
                }
            }
            KeyCode::Left | KeyCode::Char('h') => self.adjust(-1),
            KeyCode::Right | KeyCode::Char('l') => self.adjust(1),
            KeyCode::Enter | KeyCode::Char(' ') => {
                let f = self.settings.as_ref().map(|s| s.focus).unwrap_or(0);
                self.activate(f);
            }
            KeyCode::Char('v') => {
                if let Some(st) = &mut self.settings {
                    st.reveal = !st.reveal;
                }
            }
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Char(c) => {
                // Button shortcuts on the current page, e.g. t for Test key.
                let items = self.items(tab);
                let hit = items.iter().position(|i| matches!(i, Item::Button(b) if !b.key.is_empty() && b.key.starts_with(c)));
                if let Some(i) = hit {
                    self.activate(i);
                }
            }
            _ => {}
        }
    }

    fn modal_key(&mut self, k: KeyEvent) {
        let Some(modal) = &mut self.modal else { return };
        match modal {
            Modal::Help => {
                if ctrl_c(&k) {
                    self.modal = None;
                    return self.request_quit();
                }
                self.modal = None;
            }
            Modal::Confirm(c) => {
                let n = c.buttons.len();
                match k.code {
                    KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => c.selected = (c.selected + n - 1) % n,
                    KeyCode::Right | KeyCode::Tab | KeyCode::Char('l') => c.selected = (c.selected + 1) % n,
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let i = c.selected;
                        self.confirm_button(i);
                    }
                    KeyCode::Esc => self.modal = None,
                    KeyCode::Char('c') if ctrl_c(&k) => {
                        // Second Ctrl+C on the quit prompt: quit without saving.
                        if matches!(c.kind, ConfirmKind::Quit) {
                            self.quit = true;
                        } else {
                            self.modal = None;
                        }
                    }
                    KeyCode::Char(ch) => {
                        let ch = ch.to_ascii_lowercase();
                        if let Some(i) = c.buttons.iter().position(|(key, _)| key.len() == 1 && key.eq_ignore_ascii_case(&ch.to_string())) {
                            self.confirm_button(i);
                        }
                    }
                    _ => {}
                }
            }
            Modal::Input(m) => match k.code {
                KeyCode::Enter => self.input_submit(),
                KeyCode::Esc => self.modal = None,
                _ if ctrl_c(&k) => self.modal = None,
                _ => {
                    if m.input.handle(&k) {
                        m.error = None;
                    }
                }
            },
            Modal::Picker(p) => {
                let n = p.visible().len();
                let page = 8;
                match k.code {
                    KeyCode::Esc => self.modal = None,
                    _ if ctrl_c(&k) => self.modal = None,
                    KeyCode::Enter if p.multi => self.picker_apply(),
                    KeyCode::Char(' ') if p.multi => {
                        let i = p.selected;
                        self.picker_choose(i);
                    }
                    KeyCode::Enter => {
                        let i = p.selected;
                        self.picker_choose(i);
                    }
                    KeyCode::Up => p.selected = p.selected.saturating_sub(1),
                    KeyCode::Down => p.selected = (p.selected + 1).min(n.saturating_sub(1)),
                    KeyCode::PageUp => p.selected = p.selected.saturating_sub(page),
                    KeyCode::PageDown => p.selected = (p.selected + page).min(n.saturating_sub(1)),
                    KeyCode::Char('r') if k.modifiers.contains(KeyModifiers::CONTROL) => self.picker_refresh(),
                    _ => {
                        if p.filter.handle(&k) {
                            p.selected = 0;
                            p.offset = 0;
                        }
                    }
                }
            }
        }
    }

    fn picker_refresh(&mut self) {
        let target = match &self.modal {
            Some(Modal::Picker(Picker { kind: PickerKind::Field { scope, source: Some(src), .. }, refreshable: true, .. })) => {
                Some((scope.clone(), *src))
            }
            _ => None,
        };
        if let Some((scope, src)) = target {
            self.fetch_options(src, &scope);
        }
    }

    fn confirm_button(&mut self, i: usize) {
        let Some(Modal::Confirm(c)) = self.modal.take() else { return };
        match (c.kind, c.buttons.get(i).map(|(_, label)| *label)) {
            (ConfirmKind::Quit, Some("Save")) => self.open_save(true),
            (ConfirmKind::Quit, Some("Discard")) => self.quit = true,
            (ConfirmKind::Clear, Some("Clear")) => self.clear(),
            _ => {}
        }
    }

    fn input_submit(&mut self) {
        let Some(Modal::Input(m)) = &self.modal else { return };
        let value = m.input.value.clone();
        match &m.kind {
            InputKind::Save { then_quit } => {
                let tq = *then_quit;
                self.save_to(&value, tq);
            }
            InputKind::Rename(key) => {
                let key = key.clone();
                self.transcript.rename(&key, &value);
                self.modal = None;
            }
        }
    }

    pub fn mouse_moved_recently(&self) -> bool {
        self.last_mouse_move
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        self.mouse = Some((m.column, m.row));
        self.last_mouse_move = matches!(m.kind, MouseEventKind::Moved);
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let d: i64 = if m.kind == MouseEventKind::ScrollUp { -1 } else { 1 };
                if let Some(Modal::Picker(p)) = &mut self.modal {
                    let n = p.visible().len();
                    p.selected = (p.selected as i64 + d).clamp(0, n.saturating_sub(1) as i64) as usize;
                } else if self.modal.is_some() {
                } else if self.settings.is_some() {
                    self.settings_move(d);
                } else {
                    self.scroll_by(d * 3);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self.hits.find(m.column, m.row);
                match hit {
                    Some(a) => self.perform(a, m.column),
                    None => {
                        let outside = self.hits.modal_area.is_some_and(|r| !r.contains((m.column, m.row).into()));
                        if outside && matches!(self.modal, Some(Modal::Help | Modal::Picker(_) | Modal::Input(_))) {
                            self.modal = None;
                        } else if self.modal.is_none()
                            && let Some(st) = &mut self.settings
                            && st.editing.is_some()
                        {
                            self.commit_edit();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub fn perform(&mut self, a: Action, col: u16) {
        match a {
            Action::ToggleRecord => self.toggle_record(),
            Action::Copy => self.copy(),
            Action::Save => self.open_save(false),
            Action::Clear => self.request_clear(),
            Action::OpenSettings => self.open_settings(),
            Action::Help => self.modal = Some(Modal::Help),
            Action::Quit => self.request_quit(),
            Action::JumpLive => self.follow = true,
            Action::RenameSpeaker(k) => self.rename_speaker(k),
            Action::PickProvider => self.pick_provider(),
            Action::PickDevice => self.pick_device(),
            Action::Tab(i) => self.settings_tab(i),
            Action::Item(i) => {
                let editing_this = self.settings.as_ref().is_some_and(|s| s.editing.is_some() && s.focus == i);
                if editing_this {
                    // Click inside the field being edited moves the cursor.
                    let start = self.settings_value_x;
                    if let Some(e) = self.settings.as_mut().and_then(|s| s.editing.as_mut()) {
                        e.click(col.saturating_sub(start) as usize, 0);
                    }
                    return;
                }
                self.commit_edit();
                self.activate(i);
            }
            Action::Adjust(i, d) => {
                self.commit_edit();
                if let Some(st) = &mut self.settings {
                    st.focus = i;
                }
                self.adjust(d);
            }
            Action::CloseSettings => self.close_settings(),
            Action::ModalButton(i) => match &self.modal {
                Some(Modal::Confirm(_)) => self.confirm_button(i),
                Some(Modal::Input(_)) => {
                    if i == 0 {
                        self.input_submit()
                    } else {
                        self.modal = None
                    }
                }
                _ => self.modal = None,
            },
            Action::PickerItem(i) => self.picker_choose(i),
            Action::PickerRefresh => self.picker_refresh(),
            Action::PickerApply => self.picker_apply(),
            Action::Nothing => {}
        }
    }
}

fn to_json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn leak(s: String) -> &'static str {
    // Option sources are a handful of fixed names; this runs once per name.
    Box::leak(s.into_boxed_str())
}

pub fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        let reg = crate::registry(true);
        let mut cfg = Config::default();
        cfg.fill(&reg);
        let (tx, _rx) = mpsc::unbounded_channel();
        let (ptx, _prx) = mpsc::unbounded_channel();
        let mut a = App::new(cfg, reg, true, tx, ptx);
        a.cfg.general.insert("provider".into(), "demo".into());
        // Tests must not write into the real save folder.
        a.cfg.general.insert("auto_save".into(), false.into());
        a
    }

    #[test]
    fn auto_save_keeps_one_file_per_transcript() {
        let dir = std::env::temp_dir().join(format!("murmur-autosave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut a = app();
        a.cfg.general.insert("auto_save".into(), true.into());
        a.cfg.general.insert("save_dir".into(), dir.to_string_lossy().into_owned().into());
        a.started_at = Some(chrono::Local::now());
        let stem = a.started_at.unwrap().format("%Y-%m-%d_%H%M").to_string();

        a.autosave();
        assert!(a.saved_path.is_none(), "nothing to save yet");

        a.transcript.push(vec![providers::Utt::new(None, "hello", 0.0, 1.0)]);
        a.autosave();
        let first = a.saved_path.clone().unwrap();
        assert_eq!(first, dir.join(format!("{stem}.md")));
        assert!(!a.transcript.dirty);

        a.transcript.push(vec![providers::Utt::new(None, "world", 1.0, 2.0)]);
        a.autosave();
        assert_eq!(a.saved_path.as_ref(), Some(&first));
        let text = std::fs::read_to_string(&first).unwrap();
        assert!(text.contains("hello") && text.contains("world"), "{text}");
        assert!(!dir.join(format!(".{stem}.md.tmp")).exists());

        // Clearing starts a new file, without overwriting the old one.
        a.request_clear();
        assert!(a.modal.is_none(), "saved text clears without asking");
        a.started_at = Some(chrono::Local::now());
        let stem2 = a.started_at.unwrap().format("%Y-%m-%d_%H%M").to_string();
        a.transcript.push(vec![providers::Utt::new(None, "again", 0.0, 1.0)]);
        a.request_quit();
        assert!(a.quit, "quitting saves first, so there's nothing to ask");
        let second = a.saved_path.clone().unwrap();
        assert_ne!(second, first);
        if stem2 == stem {
            assert_eq!(second, dir.join(format!("{stem}-2.md")));
        }
        assert!(std::fs::read_to_string(&first).unwrap().contains("world"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn audio_and_transcript_share_a_name() {
        let dir = std::env::temp_dir().join(format!("murmur-saveaudio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut a = app();
        assert!(a.start_recorder(16_000).is_none(), "off by default");
        a.cfg.general.insert("save_audio".into(), true.into());
        a.cfg.general.insert("auto_save".into(), true.into());
        a.cfg.general.insert("save_dir".into(), dir.to_string_lossy().into_owned().into());
        a.started_at = Some(chrono::Local::now());
        let stem = a.started_at.unwrap().format("%Y-%m-%d_%H%M").to_string();
        // An earlier transcript already has this minute's name.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{stem}.txt")), "").unwrap();

        // The audio file comes first; the transcript takes its name.
        let r = a.start_recorder(16_000).unwrap();
        r.tap().push(&[1; 800]);
        assert_eq!(r.path, dir.join(format!("{stem}-2.wav")));
        a.transcript.push(vec![providers::Utt::new(None, "hello", 0.0, 1.0)]);
        a.autosave();
        assert_eq!(a.saved_path, Some(dir.join(format!("{stem}-2.md"))));
        drop(r);

        // Recording again adds a part.
        let r = a.start_recorder(16_000).unwrap();
        r.tap().push(&[2; 800]);
        assert_eq!(r.path, dir.join(format!("{stem}-2_part2.wav")));

        // Clearing while recording moves on to a new name and keeps the old audio.
        let tap = r.tap();
        let task = tokio::runtime::Builder::new_current_thread().build().unwrap().spawn(async {});
        a.session = Some(Session { id: 1, capture: None, recorder: Some(r), dummy: None, task, stop_at: None });
        assert!(a.saving_audio());
        a.request_clear();
        tap.push(&[3; 800]);
        let third = a.session.as_ref().unwrap().recorder.as_ref().unwrap().path.clone();
        a.stop();
        assert!(!a.saving_audio());
        a.abort();
        a.transcript.push(vec![providers::Utt::new(None, "again", 0.0, 1.0)]);
        a.autosave();
        assert_eq!(a.saved_path, Some(third.with_extension("md")));
        for (path, v) in [(dir.join(format!("{stem}-2.wav")), 1), (dir.join(format!("{stem}-2_part2.wav")), 2), (third, 3)] {
            assert_eq!(std::fs::read(path).unwrap(), providers::vad::wav(&[v; 800], 16_000));
        }

        // A transcript saved elsewhere under another name takes later audio with it.
        a.saved_path = Some(dir.join("sub").join("team.sync.md"));
        assert_eq!(a.audio_base(), dir.join("sub").join("team.sync"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn numbers() {
        assert_eq!(fmt_num(1204), "1,204");
        assert_eq!(fmt_num(12), "12");
        assert_eq!(fmt_num(1234567), "1,234,567");
    }

    #[test]
    fn quit_prompts_when_unsaved() {
        let mut a = app();
        a.request_quit();
        assert!(a.quit);
        let mut a = app();
        a.transcript.push(vec![providers::Utt::new(None, "hello", 0.0, 1.0)]);
        a.request_quit();
        assert!(!a.quit);
        assert!(matches!(a.modal, Some(Modal::Confirm(_))));
        a.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert!(a.quit);
    }

    #[test]
    fn clear_confirm_keys_are_unambiguous() {
        let mut a = app();
        a.transcript.push(vec![providers::Utt::new(None, "hello", 0.0, 1.0)]);
        a.request_clear();
        a.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(a.modal.is_none());
        assert!(!a.transcript.is_empty(), "Esc cancels");
        a.request_clear();
        a.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(a.transcript.is_empty(), "c clears");
    }

    #[test]
    fn settings_edit_and_adjust() {
        let mut a = app();
        a.settings = Some(SettingsState { tab: 1, ..Default::default() }); // Deepgram
        let items = a.items(1);
        let ep = items.iter().position(|i| matches!(i, Item::Field(f) if f.key == "endpointing")).unwrap();
        a.settings.as_mut().unwrap().focus = ep;
        a.adjust(1);
        assert_eq!(get_int(&a.cfg.settings("deepgram"), "endpointing"), 350);
        a.begin_edit(ep);
        let e = a.settings.as_mut().unwrap().editing.as_mut().unwrap();
        *e = TextInput::new("99999");
        a.commit_edit();
        assert_eq!(get_int(&a.cfg.settings("deepgram"), "endpointing"), 5000);
        // Switching model to an English-only variant resets the language.
        a.set_value(&Scope::Provider("deepgram".into()), "model", "nova-2-meeting".into());
        assert_eq!(get_str(&a.cfg.settings("deepgram"), "language"), "en");
    }

    #[test]
    fn picker_filters_and_custom() {
        let mut a = app();
        a.settings = Some(SettingsState { tab: 1, ..Default::default() });
        let f = a.scope_fields(&Scope::Provider("deepgram".into())).into_iter().find(|f| f.key == "language").unwrap();
        a.open_field_picker(Scope::Provider("deepgram".into()), &f);
        let Some(Modal::Picker(p)) = &mut a.modal else { panic!() };
        p.filter = TextInput::new("japan");
        let v = p.visible();
        assert_eq!(v[0].value, "ja");
        assert_eq!(v.len(), 2, "match plus the custom entry");
        p.filter = TextInput::new("xx-YY");
        let v = p.visible();
        assert_eq!(v.last().unwrap().value, "xx-YY");
        a.picker_choose(v.len() - 1);
        assert_eq!(get_str(&a.cfg.settings("deepgram"), "language"), "xx-YY");
    }

    #[test]
    fn device_picker_checks_several() {
        let mut a = app();
        a.devices = vec!["Mic A".into(), "Mic B".into()];
        let f = a.scope_fields(&Scope::General).into_iter().find(|f| f.key == "device").unwrap();
        a.open_field_picker(Scope::General, &f);
        let Some(Modal::Picker(p)) = &a.modal else { panic!() };
        assert!(p.multi);
        let pos = |v: &str| p.visible().iter().position(|c| c.value == v).unwrap();
        let (mic_b, system) = (pos("Mic B"), pos(audio::SYSTEM_AUDIO));
        a.picker_choose(mic_b);
        a.picker_choose(system);
        assert!(a.modal.is_some(), "checking an item keeps the list open");
        a.picker_apply();
        assert!(a.modal.is_none());
        assert_eq!(a.cfg.devices(), vec![audio::SYSTEM_AUDIO, "Mic B"], "saved in the list's order");
        assert_eq!(a.device_label(), format!("{} + Mic B", audio::SYSTEM_AUDIO_LABEL));
        // Unchecking one leaves the other.
        a.open_field_picker(Scope::General, &f);
        a.picker_choose(system);
        a.picker_apply();
        assert_eq!(a.cfg.devices(), vec!["Mic B"]);
    }

    #[test]
    fn providers_and_features_are_grouped_in_the_sidebar() {
        let a = app();
        let nav = a.nav();
        let labels: Vec<String> = nav
            .iter()
            .map(|n| match n {
                Nav::Group(g) => format!("[{g}]"),
                Nav::Page { scope, nested, .. } => format!("{}{scope:?}", if *nested { "  " } else { "" }),
            })
            .collect();
        let n = a.providers.iter().filter(|p| p.mode() != providers::Mode::Local).count();
        assert_eq!(labels[0], "General");
        assert_eq!(labels[1], "[Providers]");
        assert!(labels[2..2 + n].iter().all(|l| l.starts_with("  Provider(")), "{labels:?}");
        assert_eq!(labels[2 + n], "[Features]");
        assert_eq!(labels[3 + n], "  Feature(\"mcp\")");
        // Page indexes line up with sections(), which Tab and the number keys use.
        for n in &nav {
            if let Nav::Page { scope, index, .. } = n {
                assert_eq!(a.tab_scope(*index), *scope);
            }
        }
    }

    fn screen(a: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        t.draw(|f| crate::ui::draw(f, a)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>()).collect()
    }

    #[test]
    fn long_provider_list_scrolls_in_the_sidebar() {
        let mut a = app();
        a.open_settings();
        let last = a.sections().iter().rposition(|s| matches!(s, Scope::Provider(_))).unwrap();
        let name = a
            .provider_by_id(&match a.tab_scope(last) {
                Scope::Provider(id) => id,
                _ => unreachable!(),
            })
            .unwrap()
            .name();
        a.settings.as_mut().unwrap().tab = last;
        let lines = screen(&mut a, 120, 30);
        if std::env::var_os("MURMUR_PRINT_SCREEN").is_some() {
            println!("{}", lines.join("\n"));
        }
        let sidebar: Vec<String> = lines.iter().map(|l| l.chars().take(22).collect()).collect();
        assert!(sidebar.iter().any(|l| l.contains(name)), "{name} not visible:\n{}", sidebar.join("\n"));
        assert!(sidebar.iter().any(|l| l.contains("↑ more")), "{}", sidebar.join("\n"));
        // At the top, General shows and the list continues below.
        a.settings.as_mut().unwrap().tab = 0;
        let lines = screen(&mut a, 120, 30);
        let sidebar: Vec<String> = lines.iter().map(|l| l.chars().take(22).collect()).collect();
        assert!(sidebar.iter().any(|l| l.contains("General")));
        assert!(sidebar.iter().any(|l| l.contains("↓ more")), "{}", sidebar.join("\n"));
    }

    #[test]
    fn feature_page_has_fields_and_buttons() {
        let mut a = app();
        let tab = a.sections().iter().position(|s| *s == Scope::Feature("mcp".into())).unwrap();
        let items = a.items(tab);
        assert!(items.iter().any(|i| matches!(i, Item::Field(f) if f.key == "http_port")));
        assert!(items.iter().any(|i| matches!(i, Item::Button(b) if b.id == "copy_stdio")));
        // Without a feature context (tests, headless), changing a value only saves it.
        a.set_value(&Scope::Feature("mcp".into()), "http_port", 8000.into());
        assert_eq!(get_int(&a.cfg.feature("mcp"), "http_port"), 8000);
        assert_eq!(a.features[0].status(), features::Status::Off);
    }

    #[test]
    fn field_effects_replace_key_checks() {
        let mut a = app();
        a.cache = Some(RenderCache { key: (0, 0, false), lines: vec![] });
        a.set_value(&Scope::General, "save_dir", "~/x".into());
        assert!(a.cache.is_some(), "no effect declared");
        a.set_value(&Scope::General, "show_timestamps", false.into());
        assert!(a.cache.is_none(), "Rerender clears the cache");
    }

    #[test]
    fn chinese_setting_converts_transcript() {
        let mut a = app();
        a.transcript.push(vec![providers::Utt::new(None, "简体中文", 0.0, 1.0)]);
        a.set_value(&Scope::General, "chinese", "zh-hant".into());
        assert_eq!(a.transcript.segments[0].text, "簡體中文");
        a.transcript.push(vec![providers::Utt::new(None, "后来", 1.0, 2.0)]);
        assert_eq!(a.transcript.segments[1].text, "後來");
    }

    fn cmd(a: &mut App, c: Command) -> control::Reply {
        a.run_command(Client::Mcp, c)
    }

    #[tokio::test]
    async fn commands_drive_the_app() {
        let mut a = app();
        let st: serde_json::Value = serde_json::from_str(&cmd(&mut a, Command::Status).unwrap()).unwrap();
        assert_eq!(st["state"], "idle");
        assert_eq!(cmd(&mut a, Command::Stop).unwrap(), "Not recording.");

        cmd(&mut a, Command::Start).unwrap();
        assert_eq!(a.rec, Rec::Connecting);
        assert_eq!(cmd(&mut a, Command::Start).unwrap(), "Already recording.");
        a.abort();

        a.transcript.push(vec![providers::Utt::new(Some("0".into()), "hello there", 0.0, 1.0)]);
        a.transcript.push(vec![providers::Utt::new(Some("1".into()), "hi", 1.0, 2.0)]);
        let j: serde_json::Value = serde_json::from_str(
            &cmd(&mut a, Command::Transcript { format: Format::Json, timestamps: None, from_segment: 1, last_secs: None }).unwrap(),
        )
        .unwrap();
        assert_eq!(j["segments"].as_array().unwrap().len(), 1);
        assert_eq!(j["segments"][0]["speaker_id"], "1");
        assert_eq!(j["next_segment"], 2);

        assert!(cmd(&mut a, Command::RenameSpeaker { speaker: "9".into(), name: "X".into() }).is_err());
        cmd(&mut a, Command::RenameSpeaker { speaker: "0".into(), name: "Alice".into() }).unwrap();
        let text = cmd(&mut a, Command::Transcript { format: Format::Text, timestamps: Some(false), from_segment: 0, last_secs: None }).unwrap();
        assert!(text.starts_with("Alice: hello there"), "{text}");

        a.transcript.push(vec![providers::Utt::new(Some("0".into()), "much later", 100.0, 102.0)]);
        let recent = |a: &mut App, format, last| {
            cmd(a, Command::Transcript { format, timestamps: Some(true), from_segment: 0, last_secs: Some(last) }).unwrap()
        };
        assert_eq!(recent(&mut a, Format::Text, 30.0), "[01:40] Alice: much later\n");
        let j: serde_json::Value = serde_json::from_str(&recent(&mut a, Format::Json, 100.5)).unwrap();
        assert_eq!(j["segments"].as_array().unwrap().len(), 2, "from \"hi\", which ends at 2s, on");
        assert_eq!(j["segments"][0]["index"], 1);
        assert_eq!(recent(&mut a, Format::Markdown, 1000.0).matches("**Alice**").count(), 2, "everything");
        a.rec_total = Duration::from_secs(500);
        assert_eq!(recent(&mut a, Format::Text, 60.0), "Nothing was transcribed in that time.", "counts back from now");
        assert_eq!(
            a.run_command(Client::Cli, Command::Transcript { format: Format::Text, timestamps: None, from_segment: 9, last_secs: None }),
            Ok(String::new())
        );

        let err = cmd(&mut a, Command::Clear { force: false }).unwrap_err();
        assert!(err.contains("force: true"), "unsaved text needs force: {err}");
        let err = a.run_command(Client::Cli, Command::Clear { force: false }).unwrap_err();
        assert!(err.contains("mur clear --force"), "the command line gets its own flag: {err}");
        cmd(&mut a, Command::Clear { force: true }).unwrap();
        assert!(a.transcript.is_empty());
    }
}
