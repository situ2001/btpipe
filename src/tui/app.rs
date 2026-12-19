use super::{
    bindings::{Action, Context},
    devices::Devices,
    hal::{self, HalAction, HalStatus},
    preferences::Preferences,
    process::{Operation, Options, Update, Worker},
    protocol::Event,
    settings::{SettingsEditor, Slider},
    trends::Trends,
};
use crate::{
    audio::{capture::Input, encoder::ldac::ChannelMode, pcm::SampleRate},
    bluetooth::{Backend, Device, avdtp::Sink},
    playback::{
        self, StreamConfig, VolumeState,
        telemetry::{FLOOR_DB, LevelReading, SPECTRUM_BANDS},
    },
};
use std::{
    collections::HashMap,
    io,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

pub(super) struct App {
    pub(super) devices: Devices,
    pub(super) trends: Trends,
    pub(super) last_takeover: Option<String>,
    pub(super) active: Option<Active>,
    pub(super) dialog: Option<HalDialog>,
    pub(super) settings_editor: Option<SettingsEditor>,
    pub(super) notice: Option<&'static str>,
    pub(super) last_error: Option<String>,
    quit_deadline: Option<Instant>,
    focus: Focus,
    settings: Settings,
    device_profiles: HashMap<String, StreamConfig>,
    preferences: Preferences,
    probes: HashMap<String, Vec<Sink>>,
    hal_status: Option<HalStatus>,
    next_refresh: Instant,
    started_at: Instant,
}

#[derive(Clone, Copy)]
enum Focus {
    Devices,
    MoreActions,
    Menu(Action),
}

pub(super) struct MenuItem {
    pub(super) label: &'static str,
    pub(super) value: Option<&'static str>,
    pub(super) action: Action,
}

pub(super) struct Menu {
    pub(super) items: Vec<MenuItem>,
    pub(super) selected: usize,
}

pub(super) struct Active {
    pub(super) operation: Operation,
    pub(super) device: Device,
    pub(super) options: Options,
    pub(super) phase: Phase,
    pub(super) target_kbps: Option<u32>,
    pub(super) endpoint: Option<u8>,
    pub(super) media_mtu: Option<u16>,
    pub(super) source_rate_hz: Option<u32>,
    pub(super) delay_tenths_ms: Option<u16>,
    pub(super) volume: Option<VolumeState>,
    pub(super) meter: MeterState,
    pub(super) sent: Duration,
    pub(super) applying_settings: bool,
    rates: Vec<SampleRate>,
    channel_modes: Vec<ChannelMode>,
    worker: Worker,
    stop_handler_ready: bool,
    failed: bool,
}

const PEAK_HOLD_DURATION: Duration = Duration::from_millis(1200);
const HOLD_DECAY_DB_PER_SEC: f32 = 24.0;
const METER_STALE_AFTER: Duration = Duration::from_millis(200);
const LEVEL_DECAY_DB_PER_SEC: f32 = 45.0;
const SPECTRUM_DECAY_DB_PER_SEC: f32 = 48.0;

pub(super) struct MeterState {
    pub(super) has_reading: bool,
    pub(super) left_peak_db: f32,
    pub(super) right_peak_db: f32,
    pub(super) left_rms_db: f32,
    pub(super) right_rms_db: f32,
    pub(super) left_hold_db: f32,
    pub(super) right_hold_db: f32,
    pub(super) clip_count: u64,
    pub(super) spectrum_db: [f32; SPECTRUM_BANDS],
    pub(super) ultrasonic_db: Option<i8>,
    left_hold_at: Instant,
    right_hold_at: Instant,
    updated_at: Instant,
    last_tick: Instant,
}

impl MeterState {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            has_reading: false,
            left_peak_db: FLOOR_DB,
            right_peak_db: FLOOR_DB,
            left_rms_db: FLOOR_DB,
            right_rms_db: FLOOR_DB,
            left_hold_db: FLOOR_DB,
            right_hold_db: FLOOR_DB,
            clip_count: 0,
            spectrum_db: [FLOOR_DB; SPECTRUM_BANDS],
            ultrasonic_db: None,
            left_hold_at: now,
            right_hold_at: now,
            updated_at: now,
            last_tick: now,
        }
    }

    pub(super) fn record(&mut self, reading: LevelReading, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated_at).as_secs_f32();
        let level_falloff = LEVEL_DECAY_DB_PER_SEC * elapsed;
        let spectrum_falloff = SPECTRUM_DECAY_DB_PER_SEC * elapsed;
        self.has_reading = true;
        self.left_peak_db = smooth_falloff(self.left_peak_db, reading.left_peak_db, level_falloff);
        self.right_peak_db =
            smooth_falloff(self.right_peak_db, reading.right_peak_db, level_falloff);
        self.left_rms_db = smooth_falloff(self.left_rms_db, reading.left_rms_db, level_falloff);
        self.right_rms_db = smooth_falloff(self.right_rms_db, reading.right_rms_db, level_falloff);
        self.clip_count += u64::from(reading.clipped);
        self.ultrasonic_db = reading.ultrasonic_db;
        for (current, &next) in self.spectrum_db.iter_mut().zip(reading.spectrum_db.iter()) {
            *current = smooth_falloff(*current, f32::from(next), spectrum_falloff);
        }
        if reading.left_peak_db >= self.left_hold_db {
            self.left_hold_db = reading.left_peak_db;
            self.left_hold_at = now;
        }
        if reading.right_peak_db >= self.right_hold_db {
            self.right_hold_db = reading.right_peak_db;
            self.right_hold_at = now;
        }
        self.updated_at = now;
        self.last_tick = now;
    }

    pub(super) fn silence(&mut self, now: Instant) {
        self.left_peak_db = FLOOR_DB;
        self.right_peak_db = FLOOR_DB;
        self.left_rms_db = FLOOR_DB;
        self.right_rms_db = FLOOR_DB;
        self.spectrum_db.fill(FLOOR_DB);
        if self.ultrasonic_db.is_some() {
            self.ultrasonic_db = Some(FLOOR_DB as i8);
        }
        self.updated_at = now;
        self.last_tick = now;
    }

    fn decay(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;
        if elapsed <= 0.0 || !self.has_reading {
            return;
        }
        if now.saturating_duration_since(self.updated_at) >= METER_STALE_AFTER {
            let drop = LEVEL_DECAY_DB_PER_SEC * elapsed;
            self.left_peak_db = (self.left_peak_db - drop).max(FLOOR_DB);
            self.right_peak_db = (self.right_peak_db - drop).max(FLOOR_DB);
            self.left_rms_db = (self.left_rms_db - drop).max(FLOOR_DB);
            self.right_rms_db = (self.right_rms_db - drop).max(FLOOR_DB);
            let spec_drop = SPECTRUM_DECAY_DB_PER_SEC * elapsed;
            for band in &mut self.spectrum_db {
                *band = (*band - spec_drop).max(FLOOR_DB);
            }
        }
        if now.saturating_duration_since(self.left_hold_at) >= PEAK_HOLD_DURATION {
            self.left_hold_db = (self.left_hold_db - HOLD_DECAY_DB_PER_SEC * elapsed)
                .max(self.left_peak_db)
                .max(FLOOR_DB);
        }
        if now.saturating_duration_since(self.right_hold_at) >= PEAK_HOLD_DURATION {
            self.right_hold_db = (self.right_hold_db - HOLD_DECAY_DB_PER_SEC * elapsed)
                .max(self.right_peak_db)
                .max(FLOOR_DB);
        }
    }
}

fn smooth_falloff(current_db: f32, next_db: f32, falloff_db: f32) -> f32 {
    next_db.max((current_db - falloff_db).max(FLOOR_DB))
}

struct Settings {
    input: Input,
    stream: StreamConfig,
    follow_rate: bool,
    auto_output: bool,
    reconnect: bool,
    classic_xpc: bool,
    takeover: bool,
}

pub(super) enum Phase {
    Connecting,
    Reconnecting(String),
    Negotiating,
    Configured,
    StartingTap,
    WaitingForAudio(Input),
    Suspended,
    Sending,
    Closed,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HalChoice {
    Run(HalAction),
    ContinueStream,
    UseProcessTap,
}

pub(super) enum HalFeedback {
    Warning(&'static str),
    Error(String),
}

struct RunningHal {
    action: HalAction,
    result: Receiver<io::Result<()>>,
}

pub(super) struct HalDialog {
    pub(super) status: HalStatus,
    pub(super) choices: Vec<HalChoice>,
    pub(super) selected: usize,
    pub(super) resume_stream: bool,
    pub(super) feedback: Option<HalFeedback>,
    task: Option<RunningHal>,
}

impl HalDialog {
    pub(super) fn applying(&self) -> bool {
        self.task.is_some()
    }

    pub(super) fn running_action(&self) -> Option<HalAction> {
        self.task.as_ref().map(|task| task.action)
    }

    pub(super) fn selected_choice(&self) -> HalChoice {
        self.choices[self.selected]
    }

    fn select_non_admin_fallback(&mut self) -> bool {
        if let Some(index) = self
            .choices
            .iter()
            .position(|choice| !matches!(choice, HalChoice::Run(_)))
        {
            self.selected = index;
            true
        } else {
            false
        }
    }

    fn move_selection(&mut self, direction: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(direction)
            .min(self.choices.len() - 1);
    }
}

impl App {
    pub(super) fn new() -> io::Result<Self> {
        let preferences = Preferences::open()?;
        let last_takeover = preferences.last_takeover();
        let device_profiles = preferences.load_device_profiles();
        let follow_rate = preferences.follow_source_rate();
        let auto_output = preferences.auto_output();
        Ok(Self {
            devices: Devices::default(),
            trends: Trends::default(),
            focus: Focus::Devices,
            settings: Settings {
                input: Input::Hal,
                stream: StreamConfig::default(),
                follow_rate,
                auto_output,
                reconnect: preferences.auto_reconnect(),
                classic_xpc: true,
                takeover: true,
            },
            device_profiles,
            last_takeover,
            active: None,
            dialog: None,
            settings_editor: None,
            notice: None,
            last_error: None,
            quit_deadline: None,
            preferences,
            probes: HashMap::new(),
            hal_status: None,
            next_refresh: Instant::now(),
            started_at: Instant::now(),
        })
    }

    pub(super) fn animation_secs(&self) -> f32 {
        self.started_at.elapsed().as_secs_f32()
    }

    pub(super) fn turbo_active(&self) -> bool {
        self.settings_editor
            .as_ref()
            .map_or(self.settings.stream.bitrate, |editor| editor.draft.bitrate)
            .is_turbo()
    }

    pub(super) fn tick(&mut self) {
        self.poll_playback();
        self.poll_hal_change();
        if self.quitting() {
            return;
        }
        let now = Instant::now();
        if let Some(active) = &mut self.active {
            active.meter.decay(now);
        }
        let active_device = self.active.as_ref().map(|active| &active.device);
        if now >= self.next_refresh && self.dialog.is_none() {
            self.devices
                .refresh(active_device, self.last_takeover.as_deref());
            self.next_refresh = Instant::now() + Duration::from_secs(2);
        }
        let tracked = active_device
            .or_else(|| self.devices.selected())
            .map(Device::normalized_address);
        self.trends.update(now, tracked.as_deref());
    }

    pub(super) fn options(&self) -> Options {
        let backend = if self.settings.classic_xpc {
            Backend::ClassicXpc {
                takeover: self.settings.takeover,
            }
        } else {
            Backend::Public
        };
        Options {
            backend,
            input: self.settings.input,
            stream: self.resolved_stream_settings().0,
            follow_rate: self.settings.follow_rate,
            auto_output: self.settings.auto_output,
            reconnect: self.settings.reconnect,
        }
    }

    pub(super) fn quitting(&self) -> bool {
        self.quit_deadline.is_some()
    }

    pub(super) fn done(&self) -> bool {
        let Some(deadline) = self.quit_deadline else {
            return false;
        };
        // A live worker is killed and reaped on drop after its grace period.
        (self.active.is_none() || Instant::now() >= deadline)
            && !self.dialog.as_ref().is_some_and(HalDialog::applying)
    }

    pub(super) fn probe_result(&self) -> Option<&[Sink]> {
        let address = self.devices.selected()?.normalized_address();
        self.probes.get(&address).map(Vec::as_slice)
    }

    pub(super) fn settings_dirty(&self) -> bool {
        matches!(
            (&self.active, &self.settings_editor),
            (Some(active), Some(editor)) if editor.draft != active.options.stream
        )
    }

    fn can_start_selected(&self) -> bool {
        self.devices.selected().is_some_and(|device| device.paired)
    }

    pub(super) fn key_context(&self) -> Context {
        if let Some(dialog) = &self.dialog {
            return if dialog.applying() {
                Context::ApplyingHal
            } else if dialog.choices.len() > 1 {
                Context::HalDialogChoices
            } else {
                Context::HalDialog
            };
        }
        if self.settings_editor.is_some() {
            return if self.settings_dirty() {
                Context::SettingsDirty
            } else {
                Context::Settings
            };
        }
        match self.focus {
            Focus::Devices => match &self.active {
                Some(active) if matches!(active.phase, Phase::Reconnecting(_)) => {
                    Context::Reconnecting
                }
                Some(active)
                    if active.operation == Operation::Stream
                        && !matches!(active.phase, Phase::Stopping) =>
                {
                    if self.can_edit_settings() {
                        Context::Streaming
                    } else {
                        Context::Starting
                    }
                }
                Some(_) => Context::Busy,
                None if self.devices.entries.is_empty() => Context::Busy,
                None if !self.can_start_selected() => Context::DevicesUnavailable,
                None if self.options().uses_takeover() => Context::Takeover,
                None => Context::Devices,
            },
            Focus::MoreActions => Context::MoreActions,
            Focus::Menu(_) => Context::Menu,
        }
    }

    pub(super) fn menu(&self) -> Option<Menu> {
        match self.focus {
            Focus::Menu(action) => Some(self.menu_for(action)),
            _ => None,
        }
    }

    fn menu_for(&self, action: Action) -> Menu {
        let mut items = Vec::new();
        if self.can_edit_settings() {
            items.push(MenuItem {
                label: "LDAC settings",
                value: None,
                action: Action::OpenSettings,
            });
        }
        if self.active.is_none() {
            let test = if self.options().uses_takeover() {
                "Take over & play test tone"
            } else {
                "Play test tone"
            };
            let input_value = match self.settings.input {
                Input::Hal => "HAL",
                Input::Tap => "Process Tap",
            };
            let backend_value = if self.settings.classic_xpc {
                "Classic XPC"
            } else {
                "Public"
            };
            let takeover_value = if self.options().uses_takeover() {
                "On"
            } else if !self.settings.classic_xpc {
                "Off (XPC)"
            } else {
                "Off"
            };
            items.extend([
                MenuItem {
                    label: "Probe LDAC support",
                    value: None,
                    action: Action::Probe,
                },
                MenuItem {
                    label: test,
                    value: None,
                    action: Action::TestTone,
                },
                MenuItem {
                    label: "Refresh devices",
                    value: None,
                    action: Action::RefreshDevices,
                },
                MenuItem {
                    label: "Audio input",
                    value: Some(input_value),
                    action: Action::SwitchInput,
                },
                MenuItem {
                    label: "Auto output",
                    value: Some(if self.settings.auto_output {
                        "On"
                    } else {
                        "Off"
                    }),
                    action: Action::ToggleAutoOutput,
                },
                MenuItem {
                    label: "Auto reconnect",
                    value: Some(if self.settings.reconnect { "On" } else { "Off" }),
                    action: Action::ToggleAutoReconnect,
                },
                MenuItem {
                    label: "Follow source rate",
                    value: Some(if self.settings.follow_rate {
                        "On"
                    } else {
                        "Off"
                    }),
                    action: Action::ToggleFollowRate,
                },
                MenuItem {
                    label: "Bluetooth backend",
                    value: Some(backend_value),
                    action: Action::SwitchBackend,
                },
                MenuItem {
                    label: "Takeover",
                    value: Some(takeover_value),
                    action: Action::ToggleTakeover,
                },
                MenuItem {
                    label: "HAL driver",
                    value: self.hal_status.map(HalStatus::menu_label),
                    action: Action::ManageHal,
                },
            ]);
        }
        items.push(MenuItem {
            label: "Quit",
            value: None,
            action: Action::Quit,
        });
        let selected = items
            .iter()
            .position(|item| item.action == action)
            .unwrap_or(0);
        Menu { items, selected }
    }

    pub(super) fn perform(&mut self, action: Action) {
        match action {
            Action::Quit => {
                let now = Instant::now();
                if self.quitting() {
                    self.quit_deadline = Some(now);
                } else {
                    self.quit_deadline = Some(now + Duration::from_secs(2));
                    self.stop_active();
                }
            }
            Action::SwitchFocus => self.switch_focus(),
            Action::FocusDevices | Action::CloseMenu => self.focus = Focus::Devices,
            Action::MoveDevice(direction) => {
                let previous = self.devices.list.selected();
                self.devices.move_selection(direction);
                if self.devices.list.selected() != previous {
                    self.notice = None;
                    self.last_error = None;
                }
            }
            Action::StartStream => self.start(Operation::Stream),
            Action::StopStream => self.stop_stream(),
            Action::OpenMenu => {
                if self.active.is_none() {
                    self.hal_status = hal::status().ok();
                }
                let menu = self.menu_for(Action::OpenSettings);
                self.focus = Focus::Menu(menu.items[menu.selected].action);
            }
            Action::MoveMenu(direction) => {
                let Some(menu) = self.menu() else {
                    unreachable!("menu navigation requires an open menu");
                };
                let next = menu
                    .selected
                    .saturating_add_signed(direction)
                    .min(menu.items.len() - 1);
                self.focus = Focus::Menu(menu.items[next].action);
            }
            Action::ChooseMenuItem => {
                let Some(menu) = self.menu() else {
                    unreachable!("choosing a menu item requires an open menu");
                };
                let chosen = menu.items[menu.selected].action;
                let keep_open = matches!(
                    chosen,
                    Action::ToggleAutoOutput
                        | Action::ToggleAutoReconnect
                        | Action::ToggleFollowRate
                        | Action::ToggleTakeover
                        | Action::SwitchInput
                        | Action::SwitchBackend
                );
                if keep_open {
                    self.perform(chosen);
                    self.focus = Focus::Menu(chosen);
                } else {
                    self.focus = Focus::Devices;
                    self.perform(chosen);
                }
            }
            Action::Probe => self.start(Operation::Probe),
            Action::TestTone => self.start(Operation::Test),
            Action::RefreshDevices => self.next_refresh = Instant::now(),
            Action::OpenSettings => self.open_settings(),
            Action::ToggleAutoOutput => {
                self.settings.auto_output = !self.settings.auto_output;
                self.preferences.set_auto_output(self.settings.auto_output);
            }
            Action::ToggleAutoReconnect => {
                self.settings.reconnect = !self.settings.reconnect;
                self.preferences.set_auto_reconnect(self.settings.reconnect);
            }
            Action::ToggleFollowRate => {
                self.settings.follow_rate = !self.settings.follow_rate;
                self.preferences
                    .set_follow_source_rate(self.settings.follow_rate);
            }
            Action::ToggleTakeover => {
                self.settings.takeover = !self.options().uses_takeover();
                self.settings.classic_xpc = true;
            }
            Action::SwitchInput => {
                self.settings.input = match self.settings.input {
                    Input::Hal => Input::Tap,
                    Input::Tap => Input::Hal,
                };
            }
            Action::SwitchBackend => self.settings.classic_xpc = !self.settings.classic_xpc,
            Action::ManageHal => {
                if let Err(error) = self.open_hal_manager() {
                    self.set_error(error.to_string());
                }
            }
            Action::MoveSetting(direction) => self.settings_editor_mut().focus(direction),
            Action::AdjustSetting(direction) => {
                self.settings_editor_mut().adjust(direction);
                if self.active.is_none()
                    && let Some(editor) = &self.settings_editor
                {
                    let focus = editor.focus;
                    let draft = editor.draft;
                    match focus {
                        Slider::Rate => self.settings.stream.sample_rate = draft.sample_rate,
                        Slider::Depth => self.settings.stream.bit_depth = draft.bit_depth,
                        Slider::Bitrate => self.settings.stream.bitrate = draft.bitrate,
                        Slider::Channel => self.settings.stream.channel_mode = draft.channel_mode,
                        Slider::Crossfeed => self.settings.stream.crossfeed = draft.crossfeed,
                    }
                    self.save_selected_device_field(focus, draft);
                }
            }
            Action::ApplySettings => self.apply_settings(),
            Action::CancelSettings => {
                self.settings_editor = None;
                self.focus = Focus::Devices;
            }
            Action::MoveHalChoice(direction) => {
                if let Some(dialog) = &mut self.dialog {
                    dialog.move_selection(direction);
                }
            }
            Action::ConfirmHal => self.confirm_hal_choice(),
            Action::CloseHal => self.dialog = None,
        }
    }

    fn switch_focus(&mut self) {
        if self.settings_editor.is_some() {
            self.settings_editor = None;
            self.focus = Focus::MoreActions;
            return;
        }
        match self.focus {
            Focus::Devices => {
                if self.can_edit_settings() {
                    self.open_settings();
                }
                if self.settings_editor.is_none() {
                    self.focus = Focus::MoreActions;
                }
            }
            Focus::MoreActions => self.focus = Focus::Devices,
            Focus::Menu(_) => unreachable!("the menu has its own navigation"),
        }
    }

    fn settings_editor_mut(&mut self) -> &mut SettingsEditor {
        let Some(editor) = &mut self.settings_editor else {
            unreachable!("settings navigation requires an open editor");
        };
        editor
    }

    fn can_edit_settings(&self) -> bool {
        let supported = !self.resolved_stream_settings().1.is_empty();
        match &self.active {
            Some(active) => {
                active.operation == Operation::Stream
                    && !active.applying_settings
                    && matches!(
                        active.phase,
                        Phase::Sending | Phase::WaitingForAudio(_) | Phase::Suspended
                    )
                    && supported
            }
            None => self.devices.selected().is_some() && supported,
        }
    }

    fn resolved_stream_settings(&self) -> (StreamConfig, Vec<SampleRate>, Vec<ChannelMode>) {
        if let Some(active) = &self.active
            && active.operation != Operation::Probe
        {
            let rates = if active.rates.is_empty() {
                vec![active.options.stream.sample_rate]
            } else {
                active.rates.clone()
            };
            let modes = if active.channel_modes.is_empty() {
                vec![active.options.stream.channel_mode]
            } else {
                active.channel_modes.clone()
            };
            return (active.options.stream, rates, modes);
        }
        let (rates, modes) = match self.probe_result() {
            Some(sinks) => {
                let rates = SampleRate::OPTIONS
                    .into_iter()
                    .filter(|&rate| sinks.iter().any(|sink| sink.supports_stereo(rate)))
                    .collect();
                let modes: Vec<ChannelMode> = ChannelMode::OPTIONS
                    .into_iter()
                    .filter(|&mode| sinks.iter().any(|sink| sink.supports_mode(mode)))
                    .collect();
                (
                    rates,
                    if modes.is_empty() {
                        vec![ChannelMode::Stereo]
                    } else {
                        modes
                    },
                )
            }
            None => (SampleRate::OPTIONS.to_vec(), ChannelMode::OPTIONS.to_vec()),
        };
        let mut config = self
            .devices
            .selected()
            .and_then(|device| {
                self.device_profiles
                    .get(&device.normalized_address())
                    .copied()
            })
            .unwrap_or(self.settings.stream);
        if !rates.is_empty() && !rates.contains(&config.sample_rate) {
            config.sample_rate = if rates.contains(&SampleRate::Hz48000) {
                SampleRate::Hz48000
            } else {
                rates[0]
            };
        }
        if !modes.contains(&config.channel_mode) {
            config.channel_mode = modes[0];
        }
        (config, rates, modes)
    }

    fn save_selected_device_field(&mut self, slider: Slider, draft: StreamConfig) {
        let Some(address) = self.devices.selected().map(Device::normalized_address) else {
            return;
        };
        let profile = self
            .device_profiles
            .entry(address)
            .or_insert(self.settings.stream);
        match slider {
            Slider::Rate => profile.sample_rate = draft.sample_rate,
            Slider::Depth => profile.bit_depth = draft.bit_depth,
            Slider::Bitrate => profile.bitrate = draft.bitrate,
            Slider::Channel => profile.channel_mode = draft.channel_mode,
            Slider::Crossfeed => profile.crossfeed = draft.crossfeed,
        }
        self.preferences.save_device_profiles(&self.device_profiles);
    }

    pub(super) fn settings_preview(&self) -> SettingsEditor {
        let (config, rates, modes) = self.resolved_stream_settings();
        let rates = if rates.is_empty() {
            vec![config.sample_rate]
        } else {
            rates
        };
        SettingsEditor::new(config, rates, modes)
    }

    fn open_settings(&mut self) {
        let (config, rates, modes) = self.resolved_stream_settings();
        if rates.is_empty() {
            self.notice = Some("No supported stereo LDAC sample rates.");
            return;
        }
        self.settings_editor = Some(SettingsEditor::new(config, rates, modes));
    }

    fn apply_settings(&mut self) {
        let Some(settings) = self.settings_editor.take() else {
            return;
        };
        self.focus = Focus::Devices;
        let config = settings.draft;
        if let Some(active) = &mut self.active
            && config != active.options.stream
        {
            match active.worker.configure(config) {
                Ok(()) => {
                    self.last_error = None;
                    active.applying_settings = true;
                }
                Err(error) => self.last_error = Some(error.to_string()),
            }
        }
    }

    fn start(&mut self, operation: Operation) {
        if let Err(error) = self.start_operation(operation) {
            self.set_error(error.to_string());
        }
    }

    fn launch_stream(&mut self) {
        self.notice = None;
        self.last_error = None;
        let options = self.options();
        if let Err(error) = self.launch_operation(Operation::Stream, options) {
            self.set_error(error.to_string());
        }
    }

    fn start_operation(&mut self, operation: Operation) -> io::Result<()> {
        self.notice = None;
        self.last_error = None;
        let options = self.options();
        if operation == Operation::Stream
            && matches!(options.input, Input::Hal)
            && !self.ensure_hal()?
        {
            return Ok(());
        }
        self.launch_operation(operation, options)
    }

    fn launch_operation(&mut self, operation: Operation, mut options: Options) -> io::Result<()> {
        let Some(device) = self.devices.selected().cloned() else {
            return Ok(());
        };
        if !device.paired {
            return Err(io::Error::other(
                "Pair this device in Bluetooth settings first.",
            ));
        }
        let address = device.normalized_address();
        if operation == Operation::Probe && matches!(options.backend, Backend::ClassicXpc { .. }) {
            options.backend = Backend::ClassicXpc { takeover: false };
        }
        let worker = Worker::start(operation, &device.address, options)?;
        if operation == Operation::Probe {
            self.probes.remove(&address);
        }
        if operation == Operation::Stream {
            self.trends = Trends::default();
        }
        if options.uses_takeover() {
            self.preferences.remember_takeover(&address);
            self.last_takeover = Some(address);
        }
        self.active = Some(Active {
            operation,
            device,
            options,
            phase: Phase::Connecting,
            target_kbps: None,
            endpoint: None,
            media_mtu: None,
            source_rate_hz: None,
            delay_tenths_ms: None,
            volume: None,
            meter: MeterState::new(Instant::now()),
            sent: Duration::ZERO,
            applying_settings: false,
            rates: Vec::new(),
            channel_modes: Vec::new(),
            worker,
            stop_handler_ready: false,
            failed: false,
        });
        Ok(())
    }

    fn stop_stream(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        if active.operation == Operation::Stream && !matches!(active.phase, Phase::Stopping) {
            if active.stop_handler_ready
                && let Err(error) = active.worker.stop()
            {
                self.last_error = Some(error.to_string());
                return;
            }
            active.phase = Phase::Stopping;
        }
    }

    fn stop_active(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        if active.operation == Operation::Stream {
            self.stop_stream();
            return;
        }
        if !matches!(active.phase, Phase::Stopping) {
            if let Err(error) = active.worker.stop() {
                self.last_error = Some(error.to_string());
                return;
            }
            active.phase = Phase::Stopping;
        }
    }

    fn set_notice(&mut self, notice: &'static str) {
        self.last_error = None;
        self.notice = Some(notice);
    }

    fn set_error(&mut self, error: impl Into<String>) {
        self.notice = None;
        self.last_error = Some(error.into());
    }

    fn open_hal_manager(&mut self) -> io::Result<()> {
        let status = hal::status()?;
        self.hal_status = Some(status);
        let choices = match status {
            HalStatus::NotInstalled { loaded: false } => vec![HalChoice::Run(HalAction::Install)],
            HalStatus::NotInstalled { loaded: true } => vec![
                HalChoice::Run(HalAction::Install),
                HalChoice::Run(HalAction::Uninstall),
            ],
            HalStatus::UpdateAvailable { .. } => vec![
                HalChoice::Run(HalAction::Update),
                HalChoice::Run(HalAction::Uninstall),
            ],
            HalStatus::NeedsReload | HalStatus::Ready => vec![
                HalChoice::Run(HalAction::Reload),
                HalChoice::Run(HalAction::Uninstall),
            ],
        };
        self.open_hal_dialog(status, choices, false);
        Ok(())
    }

    fn ensure_hal(&mut self) -> io::Result<bool> {
        let status = hal::status()?;
        self.hal_status = Some(status);
        let choices = match status {
            HalStatus::Ready => return Ok(true),
            HalStatus::NotInstalled { loaded: false } => {
                vec![HalChoice::Run(HalAction::Install), HalChoice::UseProcessTap]
            }
            HalStatus::NotInstalled { loaded: true } => vec![
                HalChoice::Run(HalAction::Install),
                HalChoice::ContinueStream,
            ],
            HalStatus::UpdateAvailable { loaded: true } => {
                vec![HalChoice::Run(HalAction::Update), HalChoice::ContinueStream]
            }
            HalStatus::UpdateAvailable { loaded: false } => {
                vec![HalChoice::Run(HalAction::Update), HalChoice::UseProcessTap]
            }
            HalStatus::NeedsReload => {
                vec![HalChoice::Run(HalAction::Reload), HalChoice::UseProcessTap]
            }
        };
        self.open_hal_dialog(status, choices, true);
        Ok(false)
    }

    fn open_hal_dialog(
        &mut self,
        status: HalStatus,
        choices: Vec<HalChoice>,
        resume_stream: bool,
    ) {
        self.dialog = Some(HalDialog {
            status,
            choices,
            selected: 0,
            resume_stream,
            feedback: None,
            task: None,
        });
    }

    fn poll_playback(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        loop {
            match active.worker.poll() {
                Ok(Some(Update::Event(Event::Playback(playback::Event::TrendSample(sample))))) => {
                    self.trends.record(sample)
                }
                Ok(Some(Update::Event(Event::Playback(playback::Event::SettingsRejected(
                    error,
                ))))) => {
                    self.last_error = Some(error);
                    active.applying_settings = false;
                }
                Ok(Some(Update::Event(Event::Playback(event)))) => {
                    let save_profile = matches!(
                        event,
                        playback::Event::Configured { .. } | playback::Event::SettingsChanged { .. }
                    );
                    if matches!(event, playback::Event::Reconnecting { .. }) {
                        self.settings_editor = None;
                        self.focus = Focus::Devices;
                        self.last_error = None;
                    }
                    if matches!(event, playback::Event::CaptureReady { .. }) {
                        self.trends
                            .ensure_started(Instant::now(), &active.device.normalized_address());
                    }
                    if let Err(error) = active.report(event) {
                        self.last_error = Some(error.to_string());
                    }
                    if active.operation == Operation::Stream {
                        let applied = active.options.stream;
                        let address = active.device.normalized_address();
                        self.settings.stream = applied;
                        if save_profile && self.device_profiles.get(&address) != Some(&applied) {
                            self.device_profiles.insert(address, applied);
                            self.preferences.save_device_profiles(&self.device_profiles);
                        }
                    }
                }
                Ok(Some(Update::Event(Event::Probe { sinks, .. }))) => {
                    self.probes
                        .insert(active.device.normalized_address(), sinks);
                }
                Ok(Some(Update::Event(Event::Error(error)))) => {
                    self.last_error = Some(error);
                    active.failed = true;
                }
                Ok(Some(Update::Finished(status))) => {
                    if !status.success()
                        && !active.failed
                        && !matches!(active.phase, Phase::Stopping)
                    {
                        self.last_error = Some(format!("Playback process exited with {status}"));
                    }
                    self.trends.stop_stream();
                    self.active = None;
                    self.settings_editor = None;
                    self.next_refresh = Instant::now();
                    return;
                }
                Ok(None) => return,
                Err(error) => {
                    self.last_error = Some(error.to_string());
                    active.failed = true;
                    return;
                }
            }
        }
    }

    fn confirm_hal_choice(&mut self) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        match dialog.selected_choice() {
            HalChoice::ContinueStream => {
                self.dialog = None;
                self.launch_stream();
            }
            HalChoice::UseProcessTap => {
                self.dialog = None;
                self.settings.input = Input::Tap;
                self.launch_stream();
            }
            HalChoice::Run(action) => {
                let (sender, receiver) = mpsc::channel();
                match thread::Builder::new().spawn(move || {
                    let _ = sender.send(hal::apply(action));
                }) {
                    Ok(_) => {
                        dialog.feedback = None;
                        dialog.task = Some(RunningHal {
                            action,
                            result: receiver,
                        });
                    }
                    Err(error) => dialog.feedback = Some(HalFeedback::Error(error.to_string())),
                }
            }
        }
    }

    fn poll_hal_change(&mut self) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        let Some(task) = &dialog.task else { return };
        let result = match task.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err(io::Error::other("HAL setup thread stopped unexpectedly"))
            }
        };
        let action = task.action;
        let resume_stream =
            self.quit_deadline.is_none() && dialog.resume_stream && action != HalAction::Uninstall;
        dialog.task = None;
        match result {
            Ok(()) => {
                self.hal_status = Some(match action {
                    HalAction::Uninstall => HalStatus::NotInstalled { loaded: false },
                    HalAction::Install | HalAction::Update | HalAction::Reload => HalStatus::Ready,
                });
                self.dialog = None;
                if resume_stream {
                    self.launch_stream();
                } else {
                    self.set_notice(action.success_notice());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                if dialog.select_non_admin_fallback() {
                    dialog.feedback = Some(HalFeedback::Warning(
                        "Administrator authorization was not granted.",
                    ));
                } else {
                    self.dialog = None;
                    self.set_notice(action.declined_notice());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                dialog.select_non_admin_fallback();
                dialog.feedback = Some(HalFeedback::Error(error.to_string()));
            }
            Err(error) => dialog.feedback = Some(HalFeedback::Error(error.to_string())),
        }
    }
}

impl Active {
    fn report(&mut self, event: playback::Event) -> io::Result<()> {
        use playback::Event as Playback;
        if matches!(self.phase, Phase::Stopping) {
            if matches!(event, Playback::Connecting) {
                self.stop_handler_ready = true;
                self.worker.stop()?;
            }
            return Ok(());
        }
        match event {
            Playback::Connecting => {
                self.stop_handler_ready = true;
                self.phase = Phase::Connecting;
            }
            Playback::Reconnecting { reason, .. } => {
                self.target_kbps = None;
                self.source_rate_hz = None;
                self.volume = None;
                self.applying_settings = false;
                self.meter.silence(Instant::now());
                self.phase = Phase::Reconnecting(reason);
            }
            Playback::Negotiating => self.phase = Phase::Negotiating,
            Playback::AvailableRates(rates) => {
                self.rates = rates;
            }
            Playback::AvailableChannelModes(modes) => {
                self.channel_modes = modes;
            }
            Playback::Configured {
                target_kbps,
                config,
                endpoint,
                media_mtu,
                ..
            } => {
                self.endpoint = Some(endpoint);
                self.media_mtu = Some(media_mtu);
                self.delay_tenths_ms = None;
                self.set_applied_settings(config, target_kbps);
                self.phase = Phase::Configured;
            }
            Playback::SettingsChanged {
                config,
                target_kbps,
            } => {
                self.set_applied_settings(config, target_kbps);
            }
            Playback::SettingsRejected(_) => unreachable!("settings errors are routed to App"),
            Playback::StartingTap => self.phase = Phase::StartingTap,
            Playback::CaptureReady {
                input,
                source_rate_hz,
            } => {
                self.source_rate_hz = Some(source_rate_hz);
                self.phase = Phase::WaitingForAudio(input);
            }
            Playback::SourceRateChanged { source_rate_hz } => {
                self.source_rate_hz = Some(source_rate_hz);
            }
            Playback::WaitingForAudio(input) => {
                self.meter.silence(Instant::now());
                self.phase = Phase::WaitingForAudio(input);
            }
            Playback::Suspended => {
                self.meter.silence(Instant::now());
                self.phase = Phase::Suspended;
            }
            Playback::DelayReported { delay_tenths_ms } => {
                self.delay_tenths_ms = Some(delay_tenths_ms);
            }
            Playback::VolumeChanged(volume) => {
                self.volume = Some(volume);
            }
            Playback::AudioLevel(reading) => {
                self.meter.record(reading, Instant::now());
            }
            Playback::Progress { sent } => {
                self.sent = sent;
                self.phase = Phase::Sending;
            }
            Playback::BitrateChanged { target_kbps } => {
                self.target_kbps = Some(target_kbps);
            }
            Playback::TrendSample(_) => unreachable!("trend samples are routed to Trends"),
            Playback::Closed { sent } => {
                self.sent = sent;
                self.phase = Phase::Closed;
            }
        }
        Ok(())
    }

    fn set_applied_settings(&mut self, config: StreamConfig, target_kbps: u32) {
        self.options.stream = config;
        self.target_kbps = Some(target_kbps);
        self.applying_settings = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_state_attacks_immediately_and_decays_smoothly_on_active_readings() {
        let start = Instant::now();
        let mut meter = MeterState::new(start);
        meter.record(
            LevelReading {
                left_peak_db: -4.0,
                right_peak_db: -6.0,
                left_rms_db: -10.0,
                right_rms_db: -12.0,
                ..LevelReading::default()
            },
            start,
        );
        assert_eq!(meter.left_peak_db, -4.0);
        assert_eq!(meter.left_rms_db, -10.0);

        let after_100ms = start + Duration::from_millis(100);
        meter.record(LevelReading::default(), after_100ms);
        assert!((meter.left_peak_db - (-8.5)).abs() < 0.01);
        assert!((meter.right_peak_db - (-10.5)).abs() < 0.01);
        assert!((meter.left_rms_db - (-14.5)).abs() < 0.01);
        assert!((meter.right_rms_db - (-16.5)).abs() < 0.01);
        assert_eq!(meter.left_hold_db, -4.0);
    }
}
