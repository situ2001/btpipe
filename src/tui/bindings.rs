use crate::keyboards::{Key, Registry, Scope};
use crossterm::event::KeyCode;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Context {
    Devices,
    Takeover,
    DevicesUnavailable,
    Starting,
    Reconnecting,
    Streaming,
    Busy,
    MoreActions,
    Menu,
    Settings,
    SettingsDirty,
    HalDialog,
    HalDialogChoices,
    ApplyingHal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Quit,
    SwitchFocus,
    FocusDevices,
    MoveDevice(isize),
    StartStream,
    StopStream,
    OpenMenu,
    MoveMenu(isize),
    ChooseMenuItem,
    CloseMenu,
    Probe,
    TestTone,
    RefreshDevices,
    OpenSettings,
    ToggleAutoOutput,
    ToggleAutoReconnect,
    ToggleFollowRate,
    ToggleTakeover,
    SwitchInput,
    SwitchBackend,
    ManageHal,
    MoveSetting(isize),
    AdjustSetting(isize),
    ApplySettings,
    CancelSettings,
    MoveHalChoice(isize),
    ConfirmHal,
    CloseHal,
}

pub(super) fn registry() -> Registry<Context, Action> {
    use Action as Act;
    use Context as At;
    use KeyCode::{Down, Enter, Esc, Left, Right, Tab, Up};
    use Scope::{Context as Local, Global};

    let mut registry = Registry::new();
    registry.register(Global, "Quit", [(Key::control('c'), Act::Quit)]);

    for context in [At::Devices, At::Takeover, At::DevicesUnavailable] {
        registry.register(
            Local(context),
            "Select device",
            [(Up, Act::MoveDevice(-1)), (Down, Act::MoveDevice(1))],
        );
    }
    registry.register(Local(At::Devices), "Start", [(Enter, Act::StartStream)]);
    registry.register(
        Local(At::Takeover),
        "Take over & start",
        [(Enter, Act::StartStream)],
    );
    for context in [At::Starting, At::Streaming, At::Reconnecting] {
        registry.register(Local(context), "Stop", [(Enter, Act::StopStream)]);
    }
    for context in [
        At::Devices,
        At::Takeover,
        At::DevicesUnavailable,
        At::Streaming,
    ] {
        registry.register(Local(context), "Settings", [(Tab, Act::SwitchFocus)]);
    }
    for context in [At::Starting, At::Busy] {
        registry.register(Local(context), "More actions", [(Tab, Act::SwitchFocus)]);
    }

    let more = Local(At::MoreActions);
    registry.register(more, "Open menu", [(Enter, Act::OpenMenu)]);
    registry.register(more, "Devices", [(Tab, Act::SwitchFocus)]);
    registry.register(more, "Back", [(Esc, Act::FocusDevices)]);

    let menu = Local(At::Menu);
    registry.register(
        menu,
        "Select action",
        [(Up, Act::MoveMenu(-1)), (Down, Act::MoveMenu(1))],
    );
    registry.register(menu, "Choose", [(Enter, Act::ChooseMenuItem)]);
    registry.register(menu, "Close", [(Esc, Act::CloseMenu)]);

    for context in [At::Settings, At::SettingsDirty] {
        registry.register(
            Local(context),
            "Select",
            [(Up, Act::MoveSetting(-1)), (Down, Act::MoveSetting(1))],
        );
        registry.register(
            Local(context),
            "Adjust",
            [
                (Left, Act::AdjustSetting(-1)),
                (Right, Act::AdjustSetting(1)),
            ],
        );
    }
    registry.register(
        Local(At::Settings),
        "More actions",
        [(Tab, Act::SwitchFocus)],
    );
    registry.register(Local(At::Settings), "Back", [(Esc, Act::CancelSettings)]);

    registry.register(
        Local(At::SettingsDirty),
        "Apply",
        [(Enter, Act::ApplySettings)],
    );
    registry.register(
        Local(At::SettingsDirty),
        "Discard",
        [(Esc, Act::CancelSettings)],
    );

    registry.register(
        Local(At::HalDialogChoices),
        "Select",
        [(Up, Act::MoveHalChoice(-1)), (Down, Act::MoveHalChoice(1))],
    );
    for context in [At::HalDialog, At::HalDialogChoices] {
        registry.register(Local(context), "Confirm", [(Enter, Act::ConfirmHal)]);
        registry.register(Local(context), "Back", [(Esc, Act::CloseHal)]);
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::{Action, Context, registry};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn enter_and_escape_follow_the_focused_view() {
        let registry = registry();
        let enter = KeyEvent::from(KeyCode::Enter);
        let escape = KeyEvent::from(KeyCode::Esc);

        for (context, enter_action, escape_action) in [
            (Context::Devices, Some(Action::StartStream), None),
            (Context::DevicesUnavailable, None, None),
            (Context::Starting, Some(Action::StopStream), None),
            (Context::Reconnecting, Some(Action::StopStream), None),
            (Context::Streaming, Some(Action::StopStream), None),
            (
                Context::MoreActions,
                Some(Action::OpenMenu),
                Some(Action::FocusDevices),
            ),
            (
                Context::Menu,
                Some(Action::ChooseMenuItem),
                Some(Action::CloseMenu),
            ),
            (Context::Settings, None, Some(Action::CancelSettings)),
            (
                Context::SettingsDirty,
                Some(Action::ApplySettings),
                Some(Action::CancelSettings),
            ),
            (
                Context::HalDialog,
                Some(Action::ConfirmHal),
                Some(Action::CloseHal),
            ),
            (
                Context::HalDialogChoices,
                Some(Action::ConfirmHal),
                Some(Action::CloseHal),
            ),
            (Context::ApplyingHal, None, None),
        ] {
            assert_eq!(registry.resolve(context, enter), enter_action);
            assert_eq!(registry.resolve(context, escape), escape_action);
        }
        assert_eq!(
            registry.resolve(Context::HalDialog, KeyEvent::from(KeyCode::Down)),
            None
        );
        assert_eq!(
            registry.resolve(Context::HalDialogChoices, KeyEvent::from(KeyCode::Down)),
            Some(Action::MoveHalChoice(1))
        );
    }

    #[test]
    fn tab_changes_main_screen_focus_and_only_control_c_is_a_letter_shortcut() {
        let registry = registry();
        let tab = KeyEvent::from(KeyCode::Tab);
        let quit = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

        for context in [Context::Devices, Context::Settings, Context::MoreActions] {
            assert_eq!(registry.resolve(context, tab), Some(Action::SwitchFocus));
        }
        for context in [
            Context::Menu,
            Context::SettingsDirty,
            Context::ApplyingHal,
            Context::Reconnecting,
        ] {
            assert_eq!(registry.resolve(context, tab), None);
            assert_eq!(registry.resolve(context, quit), Some(Action::Quit));
        }
        for key in "qptxicsrh".chars() {
            assert_eq!(
                registry.resolve(Context::Devices, KeyEvent::from(KeyCode::Char(key))),
                None
            );
        }
    }
}
