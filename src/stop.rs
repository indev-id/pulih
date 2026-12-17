//! Stops long work: on Ctrl-C, when the service stops, or when a backup takes too long.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

/// Lets Ctrl-C and SIGTERM end the work cleanly. A second one ends the program at once.
pub fn listen() {
    // This only fails when called twice.
    let _ = ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::SeqCst) {
            std::process::exit(130);
        }
    });
}

pub fn stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Sleeps, but wakes up when the program should stop.
pub fn sleep(duration: Duration) {
    let end = Instant::now() + duration;
    while !stopped() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Deadline {
    end: Option<Instant>,
    /// Goes on when the program should stop.
    stubborn: bool,
}

impl Deadline {
    pub fn after(duration: Duration) -> Self {
        Self {
            end: Instant::now().checked_add(duration),
            stubborn: false,
        }
    }

    /// For cleaning up, which must also happen after Ctrl-C.
    pub fn only_time(duration: Duration) -> Self {
        Self {
            stubborn: true,
            ..Self::after(duration)
        }
    }

    pub fn none() -> Self {
        Self {
            end: None,
            stubborn: false,
        }
    }

    pub fn check(self) -> io::Result<()> {
        if stopped() && !self.stubborn {
            return Err(io::Error::other("stopped"));
        }
        if self.end.is_some_and(|end| Instant::now() > end) {
            return Err(io::Error::other(
                "it took longer than `timeout` allows, and was stopped",
            ));
        }
        Ok(())
    }
}
