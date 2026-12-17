//! Which backups to keep. This only decides; `backup::prune` deletes.

use anyhow::{Result, bail};
use chrono::{DateTime, Datelike, TimeDelta, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value;

/// How many backups to keep: the newest of each hour, day, week, month and year.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "Value")]
pub enum Keep {
    All,
    Some(Counts),
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Counts {
    pub last: usize,
    pub hourly: usize,
    pub daily: usize,
    pub weekly: usize,
    pub monthly: usize,
    pub yearly: usize,
    /// Everything newer than this, such as `14d`.
    pub within: Option<String>,
}

/// The recommendation: every day of the last week, then thinner, half a year back.
impl Default for Keep {
    fn default() -> Self {
        Self::Some(Counts {
            last: 3,
            daily: 7,
            weekly: 4,
            monthly: 6,
            ..Counts::default()
        })
    }
}

impl TryFrom<Value> for Keep {
    type Error = anyhow::Error;

    fn try_from(value: Value) -> Result<Self> {
        if value.as_str() == Some("all") {
            return Ok(Self::All);
        }
        if !value.is_mapping() {
            bail!("keep must be `all`, or numbers such as `{{daily: 7, weekly: 4}}`");
        }
        let counts: Counts = serde_yaml_ng::from_value(value)?;
        if let Some(within) = &counts.within {
            crate::text::duration(within)?;
        }
        let Counts {
            last,
            hourly,
            daily,
            weekly,
            monthly,
            yearly,
            within,
        } = &counts;
        if last + hourly + daily + weekly + monthly + yearly == 0 && within.is_none() {
            bail!("keep would delete everything. Use `keep: all` to never delete");
        }
        Ok(Self::Some(counts))
    }
}

impl std::fmt::Display for Keep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Some(c) = self else {
            return f.write_str("everything");
        };
        let mut parts: Vec<String> = [
            (c.last, "last"),
            (c.hourly, "hourly"),
            (c.daily, "daily"),
            (c.weekly, "weekly"),
            (c.monthly, "monthly"),
            (c.yearly, "yearly"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, name)| format!("{n} {name}"))
        .collect();
        parts.extend(c.within.as_ref().map(|w| format!("all of the last {w}")));
        f.write_str(&parts.join(", "))
    }
}

/// For each time, whether that backup stays. The newest one always does.
pub fn decide(times: &[DateTime<Utc>], keep: &Keep, zone: Tz, now: DateTime<Utc>) -> Vec<bool> {
    let Keep::Some(counts) = keep else {
        return vec![true; times.len()];
    };
    let mut order: Vec<usize> = (0..times.len()).collect();
    order.sort_by_key(|i| std::cmp::Reverse(times[*i]));
    let mut result = vec![false; times.len()];

    for i in order.iter().take(counts.last.max(1)) {
        result[*i] = true;
    }
    if let Some(within) = counts
        .within
        .as_deref()
        .and_then(|w| crate::text::duration(w).ok())
    {
        let oldest = now - TimeDelta::from_std(within).unwrap_or(TimeDelta::MAX);
        for i in &order {
            result[*i] |= times[*i] >= oldest;
        }
    }
    type Period = fn(&DateTime<Tz>) -> (i32, u32, u32);
    let periods: [(usize, Period); 5] = [
        (counts.hourly, |t| (t.year(), t.ordinal(), t.hour())),
        (counts.daily, |t| (t.year(), t.ordinal(), 0)),
        (counts.weekly, |t| {
            (t.iso_week().year(), t.iso_week().week(), 0)
        }),
        (counts.monthly, |t| (t.year(), t.month(), 0)),
        (counts.yearly, |t| (t.year(), 0, 0)),
    ];
    for (count, period) in periods {
        let mut left = count;
        let mut previous = None;
        for i in &order {
            let current = Some(period(&times[*i].with_timezone(&zone)));
            if current != previous {
                if left == 0 {
                    break;
                }
                left -= 1;
                result[*i] = true;
                previous = current;
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
    }

    fn keep(yaml: &str) -> Keep {
        serde_yaml_ng::from_str(yaml).unwrap()
    }

    fn kept(times: &[DateTime<Utc>], yaml: &str) -> Vec<DateTime<Utc>> {
        let now = at(2026, 12, 17, 12);
        decide(times, &keep(yaml), Tz::UTC, now)
            .into_iter()
            .zip(times)
            .filter_map(|(k, t)| k.then_some(*t))
            .collect()
    }

    #[test]
    fn newest_of_each_period() {
        let times = [
            at(2026, 12, 17, 2),
            at(2026, 12, 17, 1),
            at(2026, 12, 16, 2),
            at(2026, 12, 13, 2), // the Sunday of the week before
            at(2026, 11, 30, 2),
            at(2025, 12, 31, 2),
        ];
        assert_eq!(kept(&times, "daily: 2"), [times[0], times[2]]);
        assert_eq!(kept(&times, "weekly: 2"), [times[0], times[3]]);
        assert_eq!(kept(&times, "monthly: 2"), [times[0], times[4]]);
        assert_eq!(kept(&times, "yearly: 5"), [times[0], times[5]]);
        assert_eq!(kept(&times, "last: 2"), times[..2]);
        assert_eq!(kept(&times, "within: 2d"), times[..3]);
        assert_eq!(kept(&times, "all"), times);
    }

    #[test]
    fn a_year_of_daily_backups_with_the_default() {
        let times: Vec<_> = (0..365)
            .map(|d| at(2026, 12, 17, 2) - TimeDelta::days(d))
            .collect();
        let stays = decide(&times, &Keep::default(), Tz::UTC, at(2026, 12, 17, 12));
        let count = stays.iter().filter(|k| **k).count();
        // 7 days, 4 weeks and 6 months, where some are the same backup.
        assert!((13..=16).contains(&count), "{count}");
        let oldest = times
            .iter()
            .zip(&stays)
            .filter(|(_, k)| **k)
            .map(|(t, _)| *t)
            .min();
        assert_eq!(oldest.unwrap(), at(2026, 7, 31, 2));
    }

    #[test]
    fn order_does_not_matter_and_the_newest_stays() {
        let times = [at(2020, 1, 1, 0), at(2021, 1, 1, 0), at(2019, 1, 1, 0)];
        assert_eq!(kept(&times, "within: 1d"), [times[1]]);
        assert!(kept(&[], "daily: 1").is_empty());
    }

    #[test]
    fn days_follow_the_time_zone() {
        // One evening and the next morning in UTC are the same day in Jakarta.
        let times = [at(2026, 12, 17, 2), at(2026, 12, 16, 18)];
        let stays = |zone| decide(&times, &keep("daily: 5"), zone, times[0]);
        assert_eq!(stays(Tz::UTC), [true, true]);
        assert_eq!(stays(Tz::Asia__Jakarta), [true, false]);
    }

    #[test]
    fn dangerous_settings_are_refused() {
        for wrong in ["{}", "daily: 0", "none", "7", "dayly: 7", "within: soon"] {
            assert!(serde_yaml_ng::from_str::<Keep>(wrong).is_err(), "{wrong}");
        }
    }
}
