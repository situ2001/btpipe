use super::{App, Choice, Dialog, Focus, Setup};
use crate::workarounds::awdl::{self, Action, Status};

pub(super) fn menu_label(status: Status) -> &'static str {
    match status {
        Status::NotInstalled => "Not installed",
        Status::UpdateAvailable => "Update",
        Status::Stopped => "Stopped",
        Status::Ready => "Ready",
    }
}

fn helper_dialog(status: Status, enable: bool) -> Option<Dialog> {
    let action = match status {
        Status::NotInstalled => Action::Install,
        Status::UpdateAvailable => Action::Update,
        Status::Ready if enable => return None,
        Status::Stopped | Status::Ready => Action::Restart,
    };
    let mut choices = vec![Choice::Awdl(action)];
    if !enable && status != Status::NotInstalled {
        choices.push(Choice::Awdl(Action::Uninstall));
    }
    Some(Dialog::new(Setup::Awdl { status, enable }, choices))
}

impl App {
    pub(in crate::tui) fn awdl_unavailable(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.awdl_unavailable)
    }

    fn set_pause_awdl(&mut self, enabled: bool) {
        if let Some(active) = &mut self.active
            && let Err(error) = active.set_pause_awdl(enabled)
        {
            self.set_error(error.to_string());
            return;
        }
        self.settings.set_pause_awdl(enabled);
    }

    pub(super) fn toggle_pause_awdl(&mut self) {
        if self.settings.pause_awdl() {
            self.set_pause_awdl(false);
        } else {
            self.open_awdl_manager(true);
        }
    }

    pub(super) fn open_awdl_manager(&mut self, enable: bool) {
        let status = match awdl::status() {
            Ok(status) => status,
            Err(error) => {
                self.focus = Focus::Devices;
                self.set_error(error.to_string());
                return;
            }
        };
        self.awdl_status = Some(status);
        if let Some(dialog) = helper_dialog(status, enable) {
            self.focus = Focus::Devices;
            self.dialog = Some(dialog);
        } else {
            self.set_pause_awdl(true);
        }
    }

    pub(super) fn finish_awdl(&mut self, action: Action, enable: bool) {
        self.set_notice(match action {
            Action::Install => "AWDL helper installed.",
            Action::Update => "AWDL helper updated.",
            Action::Restart => "AWDL helper restarted.",
            Action::Uninstall => "AWDL helper uninstalled.",
        });
        if action == Action::Uninstall {
            self.awdl_status = Some(Status::NotInstalled);
            self.set_pause_awdl(false);
        } else {
            self.awdl_status = Some(Status::Ready);
            if enable {
                self.set_pause_awdl(true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabling_pauses_for_setup_only_when_needed() {
        assert!(helper_dialog(Status::Ready, true).is_none());
        for (status, action) in [
            (Status::NotInstalled, Action::Install),
            (Status::UpdateAvailable, Action::Update),
            (Status::Stopped, Action::Restart),
        ] {
            let Some(dialog) = helper_dialog(status, true) else {
                panic!("expected setup for {status:?}");
            };
            assert_eq!(dialog.choices, [Choice::Awdl(action)]);
        }
    }

    #[test]
    fn helper_manager_offers_uninstall_for_installed_helpers() {
        for status in [Status::Ready, Status::UpdateAvailable, Status::Stopped] {
            let Some(dialog) = helper_dialog(status, false) else {
                panic!("expected manager for {status:?}");
            };
            assert!(dialog.choices.contains(&Choice::Awdl(Action::Uninstall)));
            assert!(!dialog.selected_choice().uninstalls());
        }
    }
}
