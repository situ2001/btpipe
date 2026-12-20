mod admin;
mod audio;
mod awdl;
mod bluetooth;
mod cli;
mod hal_protocol;
mod keyboards;
mod playback;
mod run_loop;
mod stream_wake;
mod tui;

fn main() -> std::process::ExitCode {
    cli::run()
}
