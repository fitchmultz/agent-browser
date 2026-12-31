use std::time::{Duration, Instant};

mod args;
mod discovery;
#[cfg(unix)]
mod process;
mod profiles;
mod startup;
#[cfg(unix)]
mod sweep;

#[cfg(target_os = "macos")]
pub(crate) use process::exited_chrome_with_unreaped_helper;

fn test_deadline() -> Instant {
    Instant::now() + Duration::from_secs(60)
}
