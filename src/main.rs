mod audio;
mod bluetooth;
mod cli;
mod keyboards;
mod playback;
mod run_loop;
mod tui;

fn main() -> std::process::ExitCode {
    cli::run()
}
