mod awdl_dialog;
mod configuration;
mod dialog;
mod hal_dialog;
mod meter;
mod operation;

pub(super) use dialog::{Choice, Dialog, Feedback, Setup};
pub(super) use meter::MeterState;
pub(super) use operation::{Active, Phase};

use super::{
    bindings::{Action, Context},
    devices::Devices,
    hal::{self, HalStatus},
    preferences::Preferences,
    process::{Operation, Options},
    settings::SettingsEditor,
    trends::Trends,
};
use crate::{
    audio::capture::Input,
    bluetooth::{Device, avdtp::Sink},
    playback::StreamConfig,
    workarounds::awdl,
};
use std::{
    collections::HashMap,
    io,
    time::{Duration, Instant},
};

pub(super) struct App {
    pub(super) devices: Devices,
    pub(super) trends: Trends,
    pub(super) last_takeover: Option<String>,
    pub(super) active: Option<Active>,
    pub(super) dialog: Option<Dialog>,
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
    awdl_status: Option<awdl::Status>,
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

struct Settings {
    input: Input,
    stream: StreamConfig,
    follow_rate: bool,
    auto_output: bool,
    reconnect: bool,
    pause_awdl: bool,
    takeover: bool,
}

impl App {
    pub(super) fn new() -> io::Result<Self> {
        let preferences = Preferences::open()?;
        let last_takeover = preferences.last_takeover();
        let device_profiles = preferences.load_device_profiles();
        let follow_rate = preferences.follow_source_rate();
        let auto_output = preferences.auto_output();
        Ok(Self {
            devices: Devices::new()?,
            trends: Trends::default(),
            focus: Focus::Devices,
            settings: Settings {
                input: Input::Hal,
                stream: StreamConfig::default(),
                follow_rate,
                auto_output,
                reconnect: preferences.auto_reconnect(),
                pause_awdl: preferences.pause_awdl(),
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
            awdl_status: None,
        })
    }

    pub(super) fn tick(&mut self) {
        self.poll_playback();
        self.poll_dialog();
        if self.quitting() {
            return;
        }
        let now = Instant::now();
        if let Some(active) = &mut self.active {
            active.meter.decay(now);
        }
        let active_device = self.active.as_ref().map(|active| &active.device);
        if self.dialog.is_none() {
            self.devices
                .tick(now, active_device, self.last_takeover.as_deref());
        }
        let tracked = active_device
            .or_else(|| self.devices.selected())
            .map(Device::normalized_address);
        self.trends.update(now, tracked.as_deref());
    }

    pub(super) fn options(&self) -> Options {
        Options {
            takeover: self.settings.takeover,
            input: self.settings.input,
            stream: self.resolved_stream_settings().0,
            follow_rate: self.settings.follow_rate,
            auto_output: self.settings.auto_output,
            reconnect: self.settings.reconnect,
            pause_awdl: self.settings.pause_awdl,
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
            && !self.dialog.as_ref().is_some_and(Dialog::applying)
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

    pub(super) fn key_context(&self) -> Context {
        if let Some(dialog) = &self.dialog {
            return if dialog.applying() {
                Context::Applying
            } else if dialog.choices.len() > 1 {
                Context::DialogChoices
            } else {
                Context::Dialog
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
                Some(active) if matches!(active.phase(), Phase::Reconnecting(_)) => {
                    Context::Reconnecting
                }
                Some(active)
                    if active.operation == Operation::Stream
                        && !matches!(active.phase(), Phase::Stopping) =>
                {
                    if self.can_edit_settings() {
                        Context::Streaming
                    } else {
                        Context::Starting
                    }
                }
                Some(_) => Context::Busy,
                None if self.devices.entries.is_empty() => Context::Busy,
                None if self.devices.selected().is_none() => Context::DevicesUnavailable,
                None if self.settings.takeover => Context::Takeover,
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

    fn refresh_helper_statuses(&mut self) {
        self.hal_status = hal::status().ok();
        self.awdl_status = awdl::status().ok();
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
            let test = if self.settings.takeover {
                "Take over & play test tone"
            } else {
                "Play test tone"
            };
            let input_value = match self.settings.input {
                Input::Hal => "HAL",
                Input::Tap => "Process Tap",
            };
            let takeover_value = if self.settings.takeover { "On" } else { "Off" };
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
                    label: "Takeover",
                    value: Some(takeover_value),
                    action: Action::ToggleTakeover,
                },
                MenuItem {
                    label: "Pause AWDL",
                    value: Some(if self.settings.pause_awdl {
                        "On"
                    } else {
                        "Off"
                    }),
                    action: Action::TogglePauseAwdl,
                },
                MenuItem {
                    label: "AWDL helper",
                    value: self.awdl_status.map(awdl_dialog::menu_label),
                    action: Action::ManageAwdl,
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
                    self.refresh_helper_statuses();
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
                        | Action::TogglePauseAwdl
                        | Action::SwitchInput
                );
                self.focus = if keep_open {
                    Focus::Menu(chosen)
                } else {
                    Focus::Devices
                };
                self.perform(chosen);
            }
            Action::Probe => self.start(Operation::Probe),
            Action::TestTone => self.start(Operation::Test),
            Action::RefreshDevices => self.devices.refresh_now(),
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
                self.settings.takeover = !self.settings.takeover;
            }
            Action::TogglePauseAwdl => self.toggle_pause_awdl(),
            Action::ManageAwdl => self.open_awdl_manager(false),
            Action::SwitchInput => {
                self.settings.input = match self.settings.input {
                    Input::Hal => Input::Tap,
                    Input::Tap => Input::Hal,
                };
            }
            Action::ManageHal => {
                if let Err(error) = self.open_hal_manager() {
                    self.set_error(error.to_string());
                }
            }
            Action::MoveSetting(direction) => self.settings_editor_mut().focus(direction),
            Action::AdjustSetting(direction) => self.adjust_setting(direction),
            Action::ApplySettings => self.apply_settings(),
            Action::CancelSettings => {
                self.settings_editor = None;
                self.focus = Focus::Devices;
            }
            Action::MoveChoice(direction) => {
                if let Some(dialog) = &mut self.dialog {
                    dialog.move_selection(direction);
                }
            }
            Action::ConfirmChoice => self.confirm_choice(),
            Action::CloseDialog => self.dialog = None,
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

    fn set_notice(&mut self, notice: &'static str) {
        self.last_error = None;
        self.notice = Some(notice);
    }

    fn set_error(&mut self, error: impl Into<String>) {
        self.notice = None;
        self.last_error = Some(error.into());
    }
}
