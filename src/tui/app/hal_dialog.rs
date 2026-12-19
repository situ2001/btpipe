use super::App;
use crate::{
    audio::capture::Input,
    tui::hal::{self, HalAction, HalStatus},
};
use std::{
    io,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum HalChoice {
    Run(HalAction),
    ContinueStream,
    UseProcessTap,
}

pub(in crate::tui) enum HalFeedback {
    Warning(&'static str),
    Error(String),
}

struct RunningHal {
    action: HalAction,
    result: Receiver<io::Result<()>>,
}

pub(in crate::tui) struct HalDialog {
    pub(in crate::tui) status: HalStatus,
    pub(in crate::tui) choices: Vec<HalChoice>,
    pub(in crate::tui) selected: usize,
    pub(in crate::tui) resume_stream: bool,
    pub(in crate::tui) feedback: Option<HalFeedback>,
    task: Option<RunningHal>,
}

impl HalDialog {
    pub(in crate::tui) fn applying(&self) -> bool {
        self.task.is_some()
    }

    pub(in crate::tui) fn running_action(&self) -> Option<HalAction> {
        self.task.as_ref().map(|task| task.action)
    }

    pub(in crate::tui) fn selected_choice(&self) -> HalChoice {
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

    pub(super) fn move_selection(&mut self, direction: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(direction)
            .min(self.choices.len() - 1);
    }
}

impl App {
    pub(super) fn open_hal_manager(&mut self) -> io::Result<()> {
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

    pub(super) fn ensure_hal(&mut self) -> io::Result<bool> {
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

    fn open_hal_dialog(&mut self, status: HalStatus, choices: Vec<HalChoice>, resume_stream: bool) {
        self.dialog = Some(HalDialog {
            status,
            choices,
            selected: 0,
            resume_stream,
            feedback: None,
            task: None,
        });
    }

    pub(super) fn confirm_hal_choice(&mut self) {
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

    pub(super) fn poll_hal_change(&mut self) {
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
