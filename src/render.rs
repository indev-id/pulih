//! Tables for people.

use crate::catalog::Manifest;
use crate::config::Config;
use crate::state::{Run, State, Status};
use crate::text;
use crate::watch;
use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use std::io::IsTerminal;

/// How late a backup may be before it counts as missed.
const GRACE: TimeDelta = TimeDelta::minutes(30);

#[derive(Clone, Copy)]
pub enum Color {
    Green,
    Yellow,
    Red,
    Dim,
    Bold,
}

pub struct Paint(bool);

impl Paint {
    pub fn stdout() -> Self {
        Self(std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none())
    }

    pub fn stderr() -> Self {
        Self(std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none())
    }

    pub fn none() -> Self {
        Self(false)
    }

    pub fn color(&self, color: Color, text: &str) -> String {
        if !self.0 {
            return text.into();
        }
        let code = match color {
            Color::Green => 32,
            Color::Yellow => 33,
            Color::Red => 31,
            Color::Dim => 2,
            Color::Bold => 1,
        };
        format!("\x1b[{code}m{text}\x1b[0m")
    }
}

type Cell = (String, Option<Color>);

/// Columns as wide as their longest cell.
pub fn table(head: &[&str], rows: &[Vec<Cell>], paint: &Paint) -> String {
    let mut widths: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (width, (cell, _)) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: &mut dyn Iterator<Item = (&str, Option<Color>)>| {
        let mut text = String::from(" ");
        let mut spaces = 0;
        for ((cell, color), width) in cells.zip(&widths) {
            text.push_str(&" ".repeat(spaces + 1));
            text.push_str(&color.map_or_else(|| cell.into(), |c| paint.color(c, cell)));
            spaces = width - cell.chars().count() + 1;
        }
        out.push_str(&text);
        out.push('\n');
    };
    line(&mut head.iter().map(|h| (*h, Some(Color::Dim))));
    for row in rows {
        line(&mut row.iter().map(|(cell, color)| (cell.as_str(), *color)));
    }
    out
}

/// How one backup is doing.
#[derive(Serialize)]
pub struct Health {
    pub backup: String,
    pub group: Option<String>,
    pub tags: Vec<String>,
    pub kind: String,
    /// `ok`, `warning`, `partial`, `failed`, `running`, `late` or `new`.
    pub state: &'static str,
    pub last_run: Option<Run>,
    pub last_good_at: Option<DateTime<Utc>>,
    /// The size of the last good one.
    pub size: Option<u64>,
    pub next_at: Option<DateTime<Utc>>,
    /// Oldest first.
    pub history: Vec<Status>,
}

impl Health {
    pub fn is_bad(&self) -> bool {
        matches!(self.state, "failed" | "partial" | "late")
    }
}

pub fn health(
    config: &Config,
    state: &State,
    wanted: impl Fn(&str, Option<&str>) -> bool,
) -> Result<Vec<Health>> {
    let mut all = Vec::new();
    for (name, backup) in &config.backups {
        if !wanted(name, backup.group.as_deref()) {
            continue;
        }
        let mut runs = state.runs(name, 10)?;
        // It was killed if it says that it runs, but nobody has the lock.
        if let Some(run) = runs.first_mut()
            && run.status == Status::Running
            && state.lock(name)?.is_some()
        {
            run.status = Status::Failed;
            run.error = Some("interrupted: Pulih or the computer was stopped".into());
        }
        let good = state.last_good(name)?;
        let next_at = match config.schedule(backup)? {
            Some(schedule) => watch::next(state, name, &schedule)?,
            None => None,
        };
        let late = next_at.is_some_and(|at| Utc::now() - at > GRACE);
        let condition = match runs.first() {
            Some(run) if run.status == Status::Running => "running",
            Some(run) if run.status == Status::Failed => "failed",
            _ if late => "late",
            Some(run) if run.status == Status::Partial => "partial",
            Some(run) if !run.warnings.is_empty() => "warning",
            Some(_) => "ok",
            None => "new",
        };
        all.push(Health {
            backup: name.clone(),
            group: backup.group.clone(),
            tags: backup.tags.clone(),
            kind: backup.source.kind().into(),
            state: condition,
            last_good_at: good.as_ref().map(|r| r.started_at),
            size: good.as_ref().map(|r| r.size),
            next_at,
            history: runs.iter().rev().map(|r| r.status).collect(),
            last_run: runs.into_iter().next(),
        });
    }
    // Groups together, and backups without one at the end.
    all.sort_by_key(|h| (h.group.is_none(), h.group.clone(), h.backup.clone()));
    Ok(all)
}

/// "3h ago" or "in 20m".
fn relative(at: DateTime<Utc>) -> String {
    let seconds = (at - Utc::now()).num_seconds();
    let short = |s: i64| {
        let text = text::seconds(s.unsigned_abs());
        // One unit is enough.
        text.split(' ').next().unwrap_or_default().to_string()
    };
    match seconds {
        -59..=0 => "just now".into(),
        ..-59 => format!("{} ago", short(seconds)),
        1.. => format!("in {}", short(seconds)),
    }
}

fn look(state: &str) -> (&'static str, Color) {
    match state {
        "ok" => ("✓", Color::Green),
        "warning" => ("!", Color::Yellow),
        "running" => ("…", Color::Yellow),
        "new" => ("·", Color::Dim),
        _ => ("✗", Color::Red),
    }
}

pub fn status(all: &[Health], watching: bool, paint: &Paint) -> String {
    if all.is_empty() {
        return "No backups here. Add one to `backups` in pulih.yaml.\n".into();
    }
    let rows: Vec<Vec<Cell>> = all
        .iter()
        .map(|h| {
            let (icon, color) = look(h.state);
            let running = h.last_run.as_ref().filter(|r| r.status == Status::Running);
            let state = match running {
                Some(run) if run.phase == "reading" && run.original_size > 0 => {
                    format!("{icon} reading, {}", text::size(run.original_size))
                }
                Some(run) if !run.phase.is_empty() => format!("{icon} {}", run.phase),
                _ => format!("{icon} {}", h.state),
            };
            let next = match h.next_at {
                // Without somebody who runs it, a time would be a lie.
                Some(_) if !watching => "-".into(),
                Some(at) if at <= Utc::now() => "now".into(),
                Some(at) => relative(at),
                None => "by hand".into(),
            };
            let history: String = h
                .history
                .iter()
                .map(|s| match s {
                    Status::Ok => '●',
                    Status::Partial => '◐',
                    Status::Failed => '✗',
                    Status::Running => '…',
                })
                .collect();
            vec![
                (h.group.clone().unwrap_or_else(|| "-".into()), None),
                (h.backup.clone(), Some(Color::Bold)),
                (h.kind.clone(), None),
                (state, Some(color)),
                (
                    h.last_good_at.map_or_else(|| "never".into(), relative),
                    None,
                ),
                (h.size.map_or_else(|| "-".into(), text::size), None),
                (next, None),
                (history, Some(Color::Dim)),
            ]
        })
        .collect();
    let head = [
        "GROUP",
        "BACKUP",
        "KIND",
        "STATE",
        "LAST GOOD",
        "SIZE",
        "NEXT",
        "HISTORY",
    ];
    let mut out = table(&head, &rows, paint);
    for h in all {
        let Some(run) = &h.last_run else { continue };
        let (icon, color) = look(h.state);
        let mark = paint.color(color, icon);
        if let Some(error) = &run.error {
            out.push_str(&format!("\n  {mark} {}: {error}\n", h.backup));
        }
        for warning in &run.warnings {
            out.push_str(&format!("\n  {mark} {}: {warning}\n", h.backup));
        }
    }
    if !watching {
        out.push_str(&format!(
            "\n  {}\n",
            paint.color(
                Color::Yellow,
                "Nothing runs on schedule, because `pulih watch` is not running."
            )
        ));
    }
    out
}

pub fn list(items: &[(&Manifest, &[String])], zone: chrono_tz::Tz, paint: &Paint) -> String {
    let rows: Vec<Vec<Cell>> = items
        .iter()
        .map(|(m, places)| {
            let at = m.created_at.with_timezone(&zone);
            vec![
                (m.id.clone(), Some(Color::Bold)),
                (m.group.clone().unwrap_or_else(|| "-".into()), None),
                (m.tags.join(", "), None),
                (m.kind.clone(), None),
                (at.format("%Y-%m-%d %H:%M").to_string(), None),
                (text::size(m.size), None),
                (if m.encrypted { "yes" } else { "NO" }.into(), None),
                (places.join(", "), None),
            ]
        })
        .collect();
    let head = [
        "ID",
        "GROUP",
        "TAGS",
        "KIND",
        "MADE",
        "SIZE",
        "ENCRYPTED",
        "IN",
    ];
    table(&head, &rows, paint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up() {
        let rows = vec![
            vec![
                ("a".to_string(), None),
                ("✓ ok".to_string(), Some(Color::Green)),
            ],
            vec![("long name".to_string(), None), ("x".to_string(), None)],
        ];
        let text = table(&["N", "STATE"], &rows, &Paint::none());
        assert_eq!(
            text,
            "  N          STATE\n  a          ✓ ok\n  long name  x\n"
        );
    }

    #[test]
    fn times() {
        assert_eq!(relative(Utc::now() - TimeDelta::minutes(90)), "1h ago");
        assert_eq!(relative(Utc::now() + TimeDelta::seconds(7205)), "in 2h");
        assert_eq!(relative(Utc::now()), "just now");
    }
}
