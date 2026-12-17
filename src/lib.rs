//! Pulih: light, encrypted, automatic backups. *Pulih* is Indonesian for "recovered".

pub mod backup;
pub mod catalog;
pub mod cli;
pub mod config;
pub mod crypt;
pub mod doctor;
pub mod http;
pub mod link;
pub mod notify;
pub mod process;
pub mod render;
pub mod restore;
pub mod retention;
pub mod source;
pub mod state;
pub mod stop;
pub mod storage;
pub mod text;
pub mod verify;
pub mod watch;

/// Writes a line with the time to the standard error.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} {}", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"), format_args!($($arg)*))
    };
}
