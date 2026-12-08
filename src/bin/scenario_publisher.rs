//! Headless CLI binary for the CI scenario-data publisher (`scenario-publisher`).
//!
//! Builds cleanly with `--no-default-features` (no GUI, SQLite, or OS-keyring dependencies).

use std::time::Duration;

use chrono::Utc;
use kovaaks_tracker::publisher::{
    LiveKovaaKsSource, ReqwestTransport, SystemGhRunner, execute_cli,
};

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let ts = Utc::now().format("%Y-%m-%d %H:%M:%S");
            eprintln!("{ts} [{}] {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

fn main() {
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Info);

    let args: Vec<String> = std::env::args().skip(1).collect();
    let env_repo = std::env::var("GITHUB_REPOSITORY").ok();
    let token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty()));

    let source = match LiveKovaaKsSource::new() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error: failed initializing HTTP client: {err}");
            std::process::exit(1);
        }
    };
    let transport = match ReqwestTransport::new() {
        Ok(t) => t,
        Err(err) => {
            eprintln!("error: failed initializing release transport: {err}");
            std::process::exit(1);
        }
    };
    let gh = SystemGhRunner;

    let code = execute_cli(
        &args,
        env_repo.as_deref(),
        token.as_deref(),
        &source,
        &transport,
        &gh,
        Duration::from_millis(100),
    );
    std::process::exit(code);
}
