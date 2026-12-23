mod admin;
mod audio;
mod bluetooth;
mod cli;
mod hal_protocol;
mod keyboards;
mod playback;
mod run_loop;
mod stream_wake;
mod tui;
mod workarounds;

fn main() -> std::process::ExitCode {
    cli::run()
}
