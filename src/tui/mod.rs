mod app;
mod bindings;
mod devices;
mod hal;
mod preferences;
mod process;
pub(crate) mod protocol;
mod settings;
mod trends;
mod view;

use crossterm::event::{self, Event};
use std::{io, time::Duration};

pub(crate) fn run() -> io::Result<()> {
    let mut app = app::App::new()?;
    let registry = bindings::registry();
    ratatui::run(|terminal| {
        while !app.done() {
            app.tick();
            terminal.draw(|frame| view::render(frame, &mut app, &registry))?;
            let poll_interval = if app.active.is_some() || app.turbo_active() {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(100)
            };
            if event::poll(poll_interval)?
                && let Event::Key(key) = event::read()?
                && let Some(action) = registry.resolve(app.key_context(), key)
                && (!app.quitting() || action == bindings::Action::Quit)
            {
                app.perform(action);
            }
        }
        Ok(())
    })
}
