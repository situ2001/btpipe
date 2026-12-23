use super::{App, Choice, Dialog, Setup};
use crate::tui::hal::{self, HalAction, HalStatus};
use std::io;

impl App {
    pub(super) fn open_hal_manager(&mut self) -> io::Result<()> {
        let status = hal::status()?;
        self.hal_status = Some(status);
        let choices = match status {
            HalStatus::NotInstalled { loaded: false } => vec![Choice::Hal(HalAction::Install)],
            HalStatus::NotInstalled { loaded: true } => vec![
                Choice::Hal(HalAction::Install),
                Choice::Hal(HalAction::Uninstall),
            ],
            HalStatus::UpdateAvailable { .. } => vec![
                Choice::Hal(HalAction::Update),
                Choice::Hal(HalAction::Uninstall),
            ],
            HalStatus::NeedsReload | HalStatus::Ready => vec![
                Choice::Hal(HalAction::Reload),
                Choice::Hal(HalAction::Uninstall),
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
                vec![Choice::Hal(HalAction::Install), Choice::UseProcessTap]
            }
            HalStatus::NotInstalled { loaded: true } => {
                vec![Choice::Hal(HalAction::Install), Choice::ContinueStream]
            }
            HalStatus::UpdateAvailable { loaded: true } => {
                vec![Choice::Hal(HalAction::Update), Choice::ContinueStream]
            }
            HalStatus::UpdateAvailable { loaded: false } => {
                vec![Choice::Hal(HalAction::Update), Choice::UseProcessTap]
            }
            HalStatus::NeedsReload => {
                vec![Choice::Hal(HalAction::Reload), Choice::UseProcessTap]
            }
        };
        self.open_hal_dialog(status, choices, true);
        Ok(false)
    }

    fn open_hal_dialog(&mut self, status: HalStatus, choices: Vec<Choice>, resume_stream: bool) {
        self.dialog = Some(Dialog::new(
            Setup::Hal {
                status,
                resume_stream,
            },
            choices,
        ));
    }

    pub(super) fn finish_hal(&mut self, action: HalAction, resume_stream: bool) {
        self.hal_status = Some(match action {
            HalAction::Uninstall => HalStatus::NotInstalled { loaded: false },
            HalAction::Install | HalAction::Update | HalAction::Reload => HalStatus::Ready,
        });
        if resume_stream && !self.quitting() && action != HalAction::Uninstall {
            self.launch_stream();
        } else {
            self.set_notice(action.success_notice());
        }
    }
}
