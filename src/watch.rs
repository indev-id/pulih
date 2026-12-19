//! Runs the backups on schedule until it is stopped.

use crate::backup;
use crate::catalog;
use crate::config::{Config, Schedule};
use crate::crypt::Keys;
use crate::http;
use crate::log;
use crate::notify::{self, Event, Notice};
use crate::state::{Run, State, Status};
use crate::stop;
use crate::text;
use crate::verify;
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use std::collections::HashSet;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const VERIFY: &str = "verify";
const REPORT: &str = "report";

/// When a backup should run next. A time that was missed, because the computer was off, is in
/// the past, so it runs at once.
pub fn next(state: &State, name: &str, schedule: &Schedule) -> Result<Option<DateTime<Utc>>> {
    let last = match state.runs(name, 1)?.first() {
        Some(run) => Some(run.started_at),
        None => state.noted(&format!("first:{name}"))?,
    };
    Ok(schedule.next(last.unwrap_or_else(Utc::now)))
}

/// Says in the log how it went, and tells the channels.
pub fn report(config: &Config, run: &Run) {
    let problem = run.error.as_deref().unwrap_or_default();
    match run.status {
        Status::Ok => log!(
            "{}: done, {} in {}",
            run.backup,
            text::size(run.size),
            run.stored_in.join(", ")
        ),
        Status::Partial => log!("{}: {problem}", run.backup),
        _ => log!("{}: failed: {problem}", run.backup),
    }
    for warning in &run.warnings {
        log!("{}: warning: {warning}", run.backup);
    }
    for problem in notify::send(config, &Notice::of_run(config, run)) {
        log!("{problem}");
    }
}

pub fn run(config: &Config, keys: &Keys) -> Result<()> {
    if config.backups.is_empty() {
        bail!("there are no `backups` in the configuration yet");
    }
    // A mistake here should be seen now, not at two in the night.
    config.encryption.recipients()?;
    let state = State::open(&config.data_dir)?;
    let mut schedules = Vec::new();
    for (name, backup) in &config.backups {
        let Some(schedule) = config.schedule(backup)? else {
            continue;
        };
        let first = format!("first:{name}");
        if state.noted(&first)?.is_none() {
            state.note(&first)?;
        }
        if let Some(at) = next(&state, name, &schedule)? {
            let at = at.max(Utc::now()).with_timezone(&config.zone()?);
            log!("{name}: next at {}", at.format("%Y-%m-%d %H:%M %Z"));
        }
        schedules.push((name.as_str(), schedule));
    }
    let verify = config.verify_schedule()?;
    if verify.is_some() && state.noted(VERIFY)?.is_none() {
        state.note(VERIFY)?;
    }
    let wanted = config.notifications.iter().any(|c| c.hears(Event::Report));
    let daily = wanted.then(|| config.report_schedule()).transpose()?;
    // The first report comes at its time, not when Pulih starts.
    if daily.is_some() && state.noted(REPORT)?.is_none() {
        state.note(REPORT)?;
    }

    let (done, finished) = mpsc::channel::<&str>();
    let mut running: HashSet<&str> = HashSet::new();
    let mut pinged: Option<Instant> = None;
    let mut noted: Option<Instant> = None;
    thread::scope(|scope| -> Result<()> {
        while !stop::stopped() {
            while let Ok(name) = finished.try_recv() {
                running.remove(name);
            }
            // Every write wears a small disk, so not more often than needed.
            if noted.is_none_or(|at| at.elapsed() > Duration::from_secs(30)) {
                noted = Some(Instant::now());
                state.note("heartbeat")?;
            }
            if let Some(url) = &config.ping_url
                && pinged.is_none_or(|at| at.elapsed() > Duration::from_secs(60))
            {
                pinged = Some(Instant::now());
                scope.spawn(|| {
                    if let Err(e) = http::ping(url) {
                        log!("cannot reach ping_url: {e:#}");
                    }
                });
            }
            let now = Utc::now();
            for (name, schedule) in &schedules {
                if running.len() >= config.parallel {
                    break;
                }
                let due = next(&state, name, schedule)?.is_some_and(|at| at <= now);
                if !due || running.contains(name) {
                    continue;
                }
                // Somebody may be running it by hand.
                if state.lock(name)?.is_none() {
                    continue;
                }
                running.insert(name);
                let done = done.clone();
                scope.spawn(move || {
                    log!("{name}: started");
                    match backup::run(config, name) {
                        // Being stopped is not a failure to wake somebody up for.
                        Ok(run) if stop::stopped() && run.status == Status::Failed => {
                            log!("{name}: stopped");
                        }
                        Ok(run) => report(config, &run),
                        Err(e) => log!("{name}: {e:#}"),
                    }
                    // The other end only goes away when everything ends.
                    let _ = done.send(name);
                });
            }
            if let Some(schedule) = &verify
                && running.is_empty()
                && state
                    .noted(VERIFY)?
                    .and_then(|at| schedule.next(at))
                    .is_some_and(|at| at <= now)
            {
                state.note(VERIFY)?;
                verify_all(config, keys, &state);
            }
            if let Some(schedule) = &daily
                && state
                    .noted(REPORT)?
                    .and_then(|at| schedule.next(at))
                    .is_some_and(|at| at <= now)
            {
                // Written down first, so that a failure doesn't send it again and again.
                state.note(REPORT)?;
                match notify::send_report(config, &state) {
                    Ok(problems) if problems.is_empty() => log!("daily report sent"),
                    Ok(problems) => problems.iter().for_each(|p| log!("{p}")),
                    Err(e) => log!("the daily report: {e:#}"),
                }
            }
            stop::sleep(Duration::from_secs(5));
        }
        log!("stopping");
        Ok(())
    })
}

/// Checks the newest backup of everything, and tells about the ones that are not good.
fn verify_all(config: &Config, keys: &Keys, state: &State) {
    for name in config.backups.keys() {
        if stop::stopped() {
            return;
        }
        let _ = state.note("heartbeat");
        let check = || {
            let found = catalog::find(config, name, None)?;
            verify::verify(&found, config, keys, state)
        };
        match check() {
            Ok(result) => log!("{name}: verified: {result}"),
            Err(_) if stop::stopped() => return,
            Err(e) => {
                log!("{name}: verification failed: {e:#}");
                for problem in
                    notify::send(config, &Notice::of_check(config, name, format!("{e:#}")))
                {
                    log!("{problem}");
                }
            }
        }
    }
}
