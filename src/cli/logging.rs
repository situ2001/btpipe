use std::io::{self, Write};
use tracing::{Dispatch, dispatcher};
use tracing_appender::non_blocking::{ErrorCounter, WorkerGuard};
use tracing_subscriber::{EnvFilter, filter::LevelFilter};

pub struct Logs {
    worker: WorkerGuard,
    dropped: ErrorCounter,
}

impl Logs {
    pub fn start() -> Self {
        let filter = EnvFilter::builder()
            .with_default_directive(LevelFilter::INFO.into())
            .from_env_lossy();
        let (dispatch, logs) = capture(filter, io::stderr());
        #[expect(
            clippy::expect_used,
            reason = "the CLI installs its global logger once"
        )]
        dispatcher::set_global_default(dispatch).expect("logging must be initialized once");
        logs
    }

    pub fn finish(self) {
        drop(self.worker);
        let dropped = self.dropped.dropped_lines();
        if dropped != 0 {
            eprintln!("ldac-mac: dropped {dropped} log lines");
        }
    }
}

fn capture(filter: EnvFilter, output: impl Write + Send + 'static) -> (Dispatch, Logs) {
    // The writer can lag behind playback; never apply log backpressure.
    let (writer, worker) = tracing_appender::non_blocking(output);
    let dropped = writer.error_counter();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(filter)
        .with_writer(writer)
        .finish();
    (Dispatch::new(subscriber), Logs { worker, dropped })
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "the log fixture needs a valid filter and a working socket pair"
)]
mod tests {
    use super::*;
    use std::{io::Read, os::unix::net::UnixStream, time::Duration};

    #[test]
    fn opt_in_trace_records_timing_fields_and_flushes_on_finish() {
        let collect = |directives: &str| {
            let (output, mut reader) = UnixStream::pair().unwrap();
            reader
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let filter = EnvFilter::builder()
                .with_default_directive(LevelFilter::INFO.into())
                .parse(directives)
                .unwrap();
            let (dispatch, logs) = capture(filter, output);
            dispatcher::with_default(&dispatch, || {
                tracing::info!(target: "ldac_mac::playback", target_kbps = 660, "LDAC ABR target changed");
                tracing::trace!(target: "ldac_mac::playback", elapsed_us = 166_271_u128, "PCM poll wait");
            });
            logs.finish();
            let mut text = String::new();
            reader.read_to_string(&mut text).unwrap();
            text
        };

        let normal = collect("");
        assert!(normal.contains("target_kbps=660"));
        assert!(!normal.contains("PCM poll wait"));
        let trace = collect("ldac_mac=trace");
        assert!(trace.contains("target_kbps=660"));
        assert!(trace.contains("PCM poll wait elapsed_us=166271"));
    }
}
