use super::{App, Focus};
use crate::{
    audio::capture::Input,
    tui::{
        hal::{self, HalAction, HalStatus},
        settings::Slider,
    },
    workarounds::awdl,
};
use std::{
    io,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

#[derive(Clone, Copy)]
pub(in crate::tui) enum Setup {
    Stuttering,
    Hal {
        status: HalStatus,
        resume_stream: bool,
    },
    Awdl {
        status: awdl::Status,
        enable: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum Choice {
    AdjustBitrate,
    TogglePauseAwdl,
    Hal(HalAction),
    Awdl(awdl::Action),
    ContinueStream,
    UseProcessTap,
}

impl Choice {
    pub(in crate::tui) fn uninstalls(self) -> bool {
        matches!(
            self,
            Self::Hal(HalAction::Uninstall) | Self::Awdl(awdl::Action::Uninstall)
        )
    }
}

pub(in crate::tui) enum Feedback {
    Warning(&'static str),
    Error(String),
}

pub(in crate::tui) struct Dialog {
    pub(in crate::tui) setup: Setup,
    pub(in crate::tui) choices: Vec<Choice>,
    pub(in crate::tui) selected: usize,
    pub(in crate::tui) feedback: Option<Feedback>,
    task: Option<Receiver<io::Result<()>>>,
}

impl Dialog {
    pub(super) fn new(setup: Setup, choices: Vec<Choice>) -> Self {
        Self {
            setup,
            choices,
            selected: 0,
            feedback: None,
            task: None,
        }
    }

    pub(in crate::tui) fn applying(&self) -> bool {
        self.task.is_some()
    }

    pub(in crate::tui) fn selected_choice(&self) -> Choice {
        self.choices[self.selected]
    }

    fn select_non_admin_fallback(&mut self) -> bool {
        if let Some(index) = self
            .choices
            .iter()
            .position(|choice| matches!(choice, Choice::UseProcessTap | Choice::ContinueStream))
        {
            self.selected = index;
            true
        } else {
            false
        }
    }

    pub(super) fn move_selection(&mut self, direction: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(direction)
            .min(self.choices.len() - 1);
    }

    fn apply(&mut self, operation: impl FnOnce() -> io::Result<()> + Send + 'static) {
        let (sender, receiver) = mpsc::channel();
        match thread::Builder::new().spawn(move || {
            let _ = sender.send(operation());
        }) {
            Ok(_) => {
                self.feedback = None;
                self.task = Some(receiver);
            }
            Err(error) => self.feedback = Some(Feedback::Error(error.to_string())),
        }
    }
}

pub(super) fn dismiss_stutter_help(dialog: &mut Option<Dialog>) {
    dialog.take_if(|dialog| matches!(dialog.setup, Setup::Stuttering));
}

impl App {
    pub(super) fn open_stutter_help(&mut self) {
        let mut choices = Vec::new();
        if self.can_edit_settings() {
            choices.push(Choice::AdjustBitrate);
        }
        choices.push(Choice::TogglePauseAwdl);
        self.dialog = Some(Dialog::new(Setup::Stuttering, choices));
    }

    pub(super) fn confirm_choice(&mut self) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        match dialog.selected_choice() {
            Choice::AdjustBitrate => {
                self.dialog = None;
                self.focus = Focus::Devices;
                if self.settings_editor.is_none() {
                    self.open_settings();
                }
                self.settings_editor_mut().focus = Slider::Bitrate;
            }
            Choice::TogglePauseAwdl => {
                self.dialog = None;
                self.toggle_pause_awdl();
            }
            Choice::ContinueStream => {
                self.dialog = None;
                self.launch_stream();
            }
            Choice::UseProcessTap => {
                self.dialog = None;
                self.settings.input = Input::Tap;
                self.launch_stream();
            }
            Choice::Hal(action) => dialog.apply(move || hal::apply(action)),
            Choice::Awdl(action) => dialog.apply(move || awdl::apply(action)),
        }
    }

    pub(super) fn poll_dialog(&mut self) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        let Some(task) = &dialog.task else { return };
        let result = match task.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err(io::Error::other("Setup thread stopped unexpectedly"))
            }
        };
        dialog.task = None;
        let choice = dialog.selected_choice();
        match result {
            Ok(()) => {
                let setup = dialog.setup;
                self.dialog = None;
                match (setup, choice) {
                    (Setup::Hal { resume_stream, .. }, Choice::Hal(action)) => {
                        self.finish_hal(action, resume_stream)
                    }
                    (Setup::Awdl { enable, .. }, Choice::Awdl(action)) => {
                        self.finish_awdl(action, enable)
                    }
                    _ => unreachable!("only the selected setup action runs in the background"),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                if dialog.select_non_admin_fallback() {
                    dialog.feedback = Some(Feedback::Warning(
                        "Administrator authorization was not granted.",
                    ));
                } else {
                    self.dialog = None;
                    self.set_notice(match choice {
                        Choice::Hal(action) => action.declined_notice(),
                        _ => "Administrator authorization declined.",
                    });
                }
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::PermissionDenied {
                    dialog.select_non_admin_fallback();
                }
                dialog.feedback = Some(Feedback::Error(error.to_string()));
            }
        }
    }
}
