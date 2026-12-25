//! Tells people that a backup was made, or that it failed, and once a day how all of them went.

use crate::config::Config;
use crate::http;
use crate::state::{Run, State, Status};
use crate::storage::s3::retry;
use crate::text;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message as Mail, SmtpTransport, Transport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Event {
    Success,
    /// Also when it was not stored everywhere, or a check failed.
    Failure,
    /// Once a day, how every backup went. Only when asked for.
    Report,
}

/// What a channel hears about when it doesn't say.
fn both() -> Vec<Event> {
    vec![Event::Success, Event::Failure]
}

#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Channel {
    Slack(Hook),
    Discord(Hook),
    Telegram(Telegram),
    Email(Email),
    Webhook(Webhook),
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    webhook_url: String,
    #[serde(default = "both")]
    on: Vec<Event>,
    /// Only backups of these groups.
    #[serde(default)]
    groups: Vec<String>,
    /// Slack only: who is called when a backup fails. `channel`, `here`, `none`, or the ID of a
    /// person (`U…`) or user group (`S…`).
    #[serde(default)]
    mention: Option<String>,
}

impl Hook {
    /// What starts a Slack message of a failure, or of a report with one, so that people are
    /// called.
    fn mention(&self, notice: &Notice) -> String {
        let failed = match notice.event {
            Event::Failure => true,
            Event::Report => notice.report.iter().any(|s| s.failed > 0),
            Event::Success => false,
        };
        if !failed {
            return String::new();
        }
        match self.mention.as_deref().unwrap_or("channel") {
            "none" => String::new(),
            "channel" | "here" | "everyone" => {
                format!("<!{}> ", self.mention.as_deref().unwrap_or("channel"))
            }
            id if id.starts_with('S') => format!("<!subteam^{id}> "),
            id => format!("<@{id}> "),
        }
    }

    fn check_mention(&self) -> Result<()> {
        let Some(mention) = &self.mention else {
            return Ok(());
        };
        let id = mention.len() > 1
            && mention.starts_with(['U', 'W', 'S'])
            && mention
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        if !id && !["channel", "here", "everyone", "none"].contains(&mention.as_str()) {
            bail!(
                "mention: `{mention}` is not channel, here, none, or a Slack ID such as U012ABCDEF"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    bot_token: String,
    chat_id: Value,
    #[serde(default = "both")]
    on: Vec<Event>,
    #[serde(default)]
    groups: Vec<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Email {
    host: String,
    /// 465 is encrypted from the start. All others use STARTTLS.
    #[serde(default = "smtp_port")]
    port: u16,
    username: Option<String>,
    password: Option<String>,
    from: String,
    to: Vec<String>,
    #[serde(default = "both")]
    on: Vec<Event>,
    #[serde(default)]
    groups: Vec<String>,
}

fn smtp_port() -> u16 {
    587
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Webhook {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default = "both")]
    on: Vec<Event>,
    #[serde(default)]
    groups: Vec<String>,
}

/// What to tell, before it is formatted for a channel.
#[derive(Debug, Clone, Serialize)]
pub struct Notice {
    pub event: Event,
    pub title: String,
    pub backup: String,
    pub group: Option<String>,
    pub tags: Vec<String>,
    pub server: String,
    /// Names and values.
    #[serde(skip)]
    pub facts: Vec<(&'static str, String)>,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    /// From the configuration of the backup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// All details, for webhooks.
    pub run: Option<Run>,
    /// Each backup, in a daily report.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub report: Vec<Summary>,
}

/// How one backup went in the time of a report.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub backup: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Backups that were stored.
    pub made: usize,
    /// Runs, stored or not.
    pub tries: usize,
    pub failed: usize,
    /// Of the backups that were stored.
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_problem: Option<String>,
    /// The last backup that was stored, also before this time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_backup: Option<DateTime<Utc>>,
    /// Where the last backup was stored.
    pub stored_in: Vec<String>,
    /// `last_backup` in the time zone of the configuration.
    #[serde(skip)]
    pub last_backup_local: String,
}

impl Summary {
    fn icon(&self) -> &'static str {
        match (self.failed, self.made) {
            (1.., _) => "❌",
            (0, 0) => "⚠️",
            _ => "✅",
        }
    }

    fn text(&self) -> String {
        let made = match self.made {
            0 => None,
            1 => Some(format!("1 backup, {}", text::size(self.size))),
            n => Some(format!("{n} backups, {}", text::size(self.size))),
        };
        let failed = match self.failed {
            0 => None,
            n => Some(format!("{n} failed")),
        };
        let what = match (made, failed) {
            (None, None) => return "did not run".into(),
            (Some(made), None) => return made,
            (None, Some(failed)) => failed,
            (Some(made), Some(failed)) => format!("{made}, {failed}"),
        };
        match &self.last_problem {
            Some(problem) => {
                let problem: String = problem.chars().take(200).collect();
                format!("{what}. Last problem: {problem}")
            }
            None => what,
        }
    }
}

impl Notice {
    fn new(config: &Config, backup: &str, event: Event, title: String) -> Self {
        let settings = config.backups.get(backup);
        Self {
            event,
            // So that nobody wonders where it comes from.
            title: format!("Pulih: {title}"),
            backup: backup.into(),
            group: settings.and_then(|b| b.group.clone()),
            tags: settings.map(|b| b.tags.clone()).unwrap_or_default(),
            server: config.server.clone(),
            facts: Vec::new(),
            error: None,
            warnings: Vec::new(),
            note: settings.and_then(|b| b.note.clone()),
            run: None,
            report: Vec::new(),
        }
    }

    pub fn of_run(config: &Config, run: &Run) -> Self {
        let name = &run.backup;
        let (event, title) = match run.status {
            Status::Ok => (Event::Success, format!("{name} is backed up")),
            Status::Partial => (Event::Failure, format!("{name} is not stored everywhere")),
            _ => (Event::Failure, format!("Backup of {name} failed")),
        };
        let mut notice = Self::new(config, name, event, title);
        if run.id.is_some() {
            let seconds = run
                .finished_at
                .map_or(0, |end| (end - run.started_at).num_seconds().unsigned_abs());
            notice.facts = vec![
                (
                    "Size",
                    format!(
                        "{} (data: {})",
                        text::size(run.size),
                        text::size(run.original_size)
                    ),
                ),
                ("Took", text::seconds(seconds)),
                ("Stored in", run.stored_in.join(", ")),
            ];
        }
        notice.error = run.error.clone();
        notice.warnings = run.warnings.clone();
        notice.run = Some(run.clone());
        notice
    }

    pub fn of_check(config: &Config, backup: &str, error: String) -> Self {
        let title = format!("The backup of {backup} may not be restorable");
        let mut notice = Self::new(config, backup, Event::Failure, title);
        notice.error = Some(error);
        notice
    }

    pub fn test(config: &Config) -> Self {
        let title = "Test message. This channel works".to_string();
        Self::new(config, "test", Event::Success, title)
    }

    /// How every backup went since `since`. Backups that run only by hand are left out when they
    /// didn't run.
    pub fn of_day(config: &Config, state: &State, since: DateTime<Utc>) -> Result<Self> {
        let zone = config.zone()?;
        let mut report = Vec::new();
        for (name, backup) in &config.backups {
            let runs = state.runs_since(name, since)?;
            if runs.is_empty() && config.schedule(backup)?.is_none() {
                continue;
            }
            let stored: Vec<&Run> = runs.iter().filter(|r| r.id.is_some()).collect();
            let failed = runs.iter().filter(|r| r.status != Status::Ok).count();
            let last = state.last_good(name)?;
            let at = last.as_ref().map(|r| r.finished_at.unwrap_or(r.started_at));
            report.push(Summary {
                backup: name.clone(),
                group: backup.group.clone(),
                made: stored.len(),
                tries: runs.len(),
                failed,
                size: stored.iter().map(|r| r.size).sum(),
                last_problem: runs.iter().find_map(|r| r.error.clone()),
                last_backup: at,
                stored_in: last.map(|r| r.stored_in).unwrap_or_default(),
                last_backup_local: at
                    .map(|at| at.with_timezone(&zone).format("%-d %b %H:%M").to_string())
                    .unwrap_or_default(),
            });
        }
        let hours = (Utc::now() - since).num_hours().max(1);
        let mut notice = Self::new(config, "", Event::Report, String::new());
        notice.facts = vec![("Time", format!("the last {hours} hours"))];
        notice.report = report;
        notice.retitle();
        Ok(notice)
    }

    /// The title of a report says how it went, also when a channel sees only some groups.
    fn retitle(&mut self) {
        let all = self.report.len();
        let failed = self.report.iter().filter(|s| s.failed > 0).count();
        let missing = self
            .report
            .iter()
            .filter(|s| s.made == 0 && s.failed == 0)
            .count();
        let made: usize = self.report.iter().map(|s| s.made).sum();
        let size: u64 = self.report.iter().map(|s| s.size).sum();
        let how = match (failed, missing) {
            (0, 0) => format!("all {all} fine"),
            (0, n) => format!("{n} of {all} made no backup"),
            (n, _) => format!("{n} of {all} had a failure"),
        };
        self.title = format!("Pulih: Daily report, {how}");
        self.facts.retain(|(name, _)| *name == "Time");
        self.facts
            .push(("Stored", format!("{made} backups, {}", text::size(size))));
    }

    fn icon(&self) -> &'static str {
        if self.event == Event::Report {
            return self
                .report
                .iter()
                .map(Summary::icon)
                .fold("✅", |worst, icon| match (worst, icon) {
                    ("❌", _) | (_, "❌") => "❌",
                    ("⚠️", _) | (_, "⚠️") => "⚠️",
                    _ => "✅",
                });
        }
        match (self.event, self.warnings.is_empty()) {
            (Event::Failure | Event::Report, _) => "❌",
            (Event::Success, false) => "⚠️",
            (Event::Success, true) => "✅",
        }
    }

    /// For a terminal, or an email.
    pub fn text(&self) -> String {
        let lines = self.lines(str::to_string, str::to_string).join("\n");
        format!("{} {}\n\n{lines}\n", self.icon(), self.title)
    }

    /// Every line after the title.
    fn lines(&self, bold: impl Fn(&str) -> String, plain: impl Fn(&str) -> String) -> Vec<String> {
        let mut lines = self.facts_lines(&bold, &plain);
        if !self.report.is_empty() {
            lines.push(String::new());
        }
        for summary in &self.report {
            lines.push(format!(
                "{} {}: {}",
                summary.icon(),
                bold(&summary.backup),
                plain(&summary.text())
            ));
        }
        lines
    }

    /// The lines after the title, without the backups of a report.
    fn facts_lines(
        &self,
        bold: &impl Fn(&str) -> String,
        plain: &impl Fn(&str) -> String,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let mut fact = |name: &str, value: &str| {
            lines.push(format!("{}: {}", bold(name), plain(value)));
        };
        if let Some(group) = &self.group {
            fact("Group", group);
        }
        if !self.tags.is_empty() {
            fact("Tags", &self.tags.join(", "));
        }
        fact("Server", &self.server);
        for (name, value) in &self.facts {
            fact(name, value);
        }
        if let Some(error) = &self.error {
            fact("Problem", error);
        }
        for warning in &self.warnings {
            fact("Warning", warning);
        }
        if let Some(note) = &self.note {
            fact("Note", note);
        }
        lines
    }
}

fn escape_slack(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn discord_text(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if "\\*_`~|>[]".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Whole lines up to `limit` characters, because longer messages are refused, and a cut line can
/// break its formatting.
fn fit(lines: Vec<String>, limit: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for (n, line) in lines.iter().enumerate() {
        let size = line.chars().count() + 1;
        // Room for the line that says how many are left out.
        if used + size > limit.saturating_sub(40) && n + 1 < lines.len() {
            out.push_str(&format!("…and {} more", lines.len() - n));
            return out;
        }
        out.push_str(line);
        out.push('\n');
        used += size;
    }
    out.pop();
    out
}

const COLUMNS: [&str; 7] = [
    "Status",
    "Backup",
    "Server",
    "Stored in",
    "Made (24h)",
    "Last backup",
    "Failed reason",
];

/// The rows of a report as a table, without the head. An empty cell is "-".
fn table_rows(notice: &Notice) -> Vec<[String; 7]> {
    let or_dash = |text: String| if text.is_empty() { "-".into() } else { text };
    notice
        .report
        .iter()
        .map(|summary| {
            let problem = match summary.tries {
                0 => "did not run".into(),
                _ => {
                    let problem = summary.last_problem.as_deref().unwrap_or_default();
                    problem.chars().take(120).collect()
                }
            };
            [
                summary.icon().to_string(),
                summary.backup.clone(),
                notice.server.clone(),
                summary.stored_in.join(", "),
                format!("{} of {}", summary.made, summary.tries),
                summary.last_backup_local.clone(),
                problem,
            ]
            .map(or_dash)
        })
        .collect()
}

/// A report as a table. Slack takes 100 rows, and 10,000 characters in all cells.
/// `mention` is already in Slack's form, such as `<!channel> `.
fn slack_table(notice: &Notice, mention: &str) -> Value {
    // Slack refuses an empty cell; table_rows has none.
    let cell = |text: &str| json!({"type": "raw_text", "text": text});
    let mut rows = vec![COLUMNS.map(cell).to_vec()];
    let mut used = 0;
    let mut left_out = 0;
    for row in table_rows(notice) {
        let size: usize = row.iter().map(|c| c.chars().count()).sum();
        if rows.len() >= 100 || used + size > 9000 {
            left_out += 1;
            continue;
        }
        used += size;
        rows.push(row.iter().map(|c| cell(c)).collect());
    }
    let mut blocks = slack_head(notice, mention);
    blocks.push(json!({"type": "table", "rows": rows, "column_settings": [
        {}, {"is_wrapped": true}, {"is_wrapped": true}, {"is_wrapped": true},
        {"align": "right"}, {}, {"is_wrapped": true},
    ]}));
    if left_out > 0 {
        blocks.push(json!({"type": "context", "elements": [
            {"type": "mrkdwn", "text": format!("…and {left_out} more. `pulih report` shows all of them")}
        ]}));
    }
    json!({
        "text": format!("{mention}{} {}", notice.icon(), escape_slack(&notice.title)),
        "blocks": blocks,
        "unfurl_links": false,
    })
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The same as the text, with the backups of a report in a table. Mail programs drop styles in
/// `<head>`, so they are on each element.
fn email_html(notice: &Notice) -> String {
    let cell = "padding:6px 10px;border:1px solid #ddd;text-align:left;vertical-align:top";
    let mut html = format!(
        "<div style=\"font-family:sans-serif;font-size:14px\"><p style=\"font-size:16px\"><b>{} {}</b></p>",
        notice.icon(),
        escape_html(&notice.title)
    );
    let facts = notice.facts_lines(
        &|n: &str| format!("<b>{}</b>", escape_html(n)),
        &escape_html,
    );
    html.push_str(&format!("<p>{}</p>", facts.join("<br>")));
    if !notice.report.is_empty() {
        html.push_str("<table style=\"border-collapse:collapse\"><tr>");
        for name in COLUMNS {
            html.push_str(&format!(
                "<th style=\"{cell};background:#f4f4f4\">{name}</th>"
            ));
        }
        html.push_str("</tr>");
        for row in table_rows(notice) {
            html.push_str("<tr>");
            for value in row {
                html.push_str(&format!(
                    "<td style=\"{cell}\">{}</td>",
                    escape_html(&value)
                ));
            }
            html.push_str("</tr>");
        }
        html.push_str("</table>");
    }
    html.push_str("</div>");
    html
}

/// Inline code in Slack. It has no way to escape a backtick, so that becomes a quote.
fn slack_code(text: &str) -> String {
    format!("`{}`", escape_slack(&text.replace('`', "'")))
}

fn cut(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// The title, the facts as a list, and what went wrong. Names are code, so they stand out.
fn slack_head(notice: &Notice, mention: &str) -> Vec<Value> {
    let mut title = escape_slack(&notice.title);
    if !notice.backup.is_empty() && notice.event != Event::Report {
        let name = escape_slack(&notice.backup);
        title = title.replacen(&name, &slack_code(&notice.backup), 1);
    }
    let codes = |values: &[String]| values.iter().map(|v| slack_code(v)).collect::<Vec<_>>();
    let mut facts = vec![format!("• *Server:* {}", slack_code(&notice.server))];
    if let Some(group) = &notice.group {
        facts.push(format!("• *Group:* {}", slack_code(group)));
    }
    if !notice.tags.is_empty() {
        facts.push(format!("• *Tags:* {}", codes(&notice.tags).join(" ")));
    }
    for (name, value) in &notice.facts {
        let value = match *name {
            "Stored in" => {
                let places: Vec<String> = value.split(", ").map(String::from).collect();
                codes(&places).join(" ")
            }
            _ => escape_slack(value),
        };
        facts.push(format!("• *{name}:* {value}"));
    }
    let mut blocks = vec![
        json!({"type": "section", "text": {"type": "mrkdwn",
            "text": format!("{mention}{} *{title}*", notice.icon())}}),
        json!({"type": "section", "text": {"type": "mrkdwn", "text": fit(facts, 2800)}}),
    ];
    if let Some(error) = &notice.error {
        // A code block keeps the message of a tool as it is.
        let error = escape_slack(&cut(error, 2500).replace("```", "` ` `"));
        blocks.push(json!({"type": "section", "text": {"type": "mrkdwn",
            "text": format!("*Problem*\n```{error}```")}}));
    }
    if !notice.warnings.is_empty() {
        let warnings = notice
            .warnings
            .iter()
            .map(|w| format!("⚠️ {}", escape_slack(&cut(w, 500))))
            .collect();
        blocks.push(json!({"type": "section", "text": {"type": "mrkdwn",
            "text": fit(warnings, 2800)}}));
    }
    blocks
}

/// `mention` is already in Slack's form, such as `<!channel> `.
fn slack(notice: &Notice, mention: &str) -> Value {
    let mut blocks = slack_head(notice, mention);
    // Only when a workspace refuses the table of a report.
    if !notice.report.is_empty() {
        let lines = notice
            .report
            .iter()
            .map(|s| {
                format!(
                    "{} {}: {}",
                    s.icon(),
                    slack_code(&s.backup),
                    escape_slack(&s.text())
                )
            })
            .collect();
        blocks
            .push(json!({"type": "section", "text": {"type": "mrkdwn", "text": fit(lines, 2800)}}));
    }
    if let Some(note) = &notice.note {
        blocks.push(json!({"type": "context", "elements": [
            {"type": "mrkdwn", "text": format!("📝 {}", escape_slack(&cut(note, 1000)))}
        ]}));
    }
    json!({
        // Shown in the notification of the phone.
        "text": format!("{mention}{} {}", notice.icon(), escape_slack(&notice.title)),
        "blocks": blocks,
        "unfurl_links": false,
    })
}

fn discord(notice: &Notice) -> Value {
    let lines = fit(notice.lines(|n| format!("**{n}**"), discord_text), 1800);
    let text = format!(
        "{} **{}**\n{lines}",
        notice.icon(),
        discord_text(&notice.title)
    );
    // Longer messages are refused. And nobody can be called with @everyone.
    let text: String = text.chars().take(2000).collect();
    json!({"content": text, "allowed_mentions": {"parse": []}})
}

impl Channel {
    fn rules(&self) -> (&[Event], &[String]) {
        match self {
            Self::Slack(c) | Self::Discord(c) => (&c.on, &c.groups),
            Self::Telegram(c) => (&c.on, &c.groups),
            Self::Email(c) => (&c.on, &c.groups),
            Self::Webhook(c) => (&c.on, &c.groups),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Slack(_) => "slack",
            Self::Discord(_) => "discord",
            Self::Telegram(_) => "telegram",
            Self::Email(_) => "email",
            Self::Webhook(_) => "webhook",
        }
    }

    pub fn check(&self, config: &Config) -> Result<()> {
        for group in self.rules().1 {
            if !config
                .backups
                .values()
                .any(|b| b.group.as_ref() == Some(group))
            {
                bail!("no backup has the group `{group}`");
            }
        }
        match self {
            Self::Slack(c) => {
                c.check_mention()?;
                http::check_url(&c.webhook_url)
            }
            Self::Discord(c) if c.mention.is_some() => {
                bail!("mention is only for Slack. Discord never calls anybody")
            }
            Self::Discord(c) => http::check_url(&c.webhook_url),
            Self::Webhook(c) => http::check_url(&c.url),
            Self::Telegram(c) if !c.chat_id.is_number() && !c.chat_id.is_string() => {
                bail!("chat_id must be a number or @name")
            }
            Self::Telegram(_) => Ok(()),
            Self::Email(c) => {
                if c.to.is_empty() {
                    bail!("`to` is empty");
                }
                c.message("test", String::new(), None).map(drop)
            }
        }
    }

    fn wants(&self, notice: &Notice) -> bool {
        let (on, groups) = self.rules();
        let group = |g: &Option<String>| {
            groups.is_empty() || g.as_ref().is_some_and(|g| groups.contains(g))
        };
        on.contains(&notice.event)
            && match notice.event {
                Event::Report => notice.report.iter().any(|s| group(&s.group)),
                _ => group(&notice.group),
            }
    }

    /// Whether it wants this kind of message at all.
    pub fn hears(&self, event: Event) -> bool {
        self.rules().0.contains(&event)
    }

    /// A report with only the backups of the groups of this channel.
    fn part(&self, notice: &Notice) -> Notice {
        let groups = self.rules().1;
        if notice.event != Event::Report || groups.is_empty() {
            return notice.clone();
        }
        let mut part = notice.clone();
        part.report
            .retain(|s| s.group.as_ref().is_some_and(|g| groups.contains(g)));
        part.retitle();
        part
    }

    pub fn send(&self, notice: &Notice) -> Result<()> {
        match self {
            // Should a workspace not take tables, the report still arrives, as a list.
            Self::Slack(c) if notice.event == Event::Report => {
                let mention = c.mention(notice);
                http::post(&c.webhook_url, &[], &slack_table(notice, &mention))
                    .or_else(|_| http::post(&c.webhook_url, &[], &slack(notice, &mention)))
            }
            Self::Slack(c) => http::post(&c.webhook_url, &[], &slack(notice, &c.mention(notice))),
            Self::Discord(c) => http::post(&c.webhook_url, &[], &discord(notice)),
            Self::Webhook(c) => {
                let headers: Vec<(&str, &str)> = c
                    .headers
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                http::post(&c.url, &headers, &serde_json::to_value(notice)?)
            }
            Self::Telegram(c) => {
                let lines = fit(notice.lines(|n| format!("<b>{n}</b>"), escape_slack), 3800);
                let title = escape_slack(&notice.title);
                http::post(
                    &format!("https://api.telegram.org/bot{}/sendMessage", c.bot_token),
                    &[],
                    &json!({
                        "chat_id": c.chat_id,
                        "text": format!("{} <b>{title}</b>\n{lines}", notice.icon()),
                        "parse_mode": "HTML",
                        "disable_web_page_preview": true,
                    }),
                )
            }
            Self::Email(c) => {
                let title = format!("{} {}", notice.icon(), notice.title);
                c.send(&c.message(&title, notice.text(), Some(email_html(notice)))?)
            }
        }
    }
}

impl Email {
    /// Plain text, and HTML for mail programs that show it.
    fn message(&self, subject: &str, body: String, html: Option<String>) -> Result<Mail> {
        let address = |text: &str| -> Result<Mailbox> {
            text.parse()
                .ok()
                .with_context(|| format!("`{text}` is not an email address"))
        };
        let mut mail = Mail::builder().from(address(&self.from)?).subject(subject);
        for to in &self.to {
            mail = mail.to(address(to)?);
        }
        Ok(match html {
            Some(html) => mail.multipart(MultiPart::alternative_plain_html(body, html))?,
            None => mail.body(body)?,
        })
    }

    fn send(&self, mail: &Mail) -> Result<()> {
        // Both refuse to go on without encryption.
        let mut transport = if self.port == 465 {
            SmtpTransport::relay(&self.host)?
        } else {
            SmtpTransport::starttls_relay(&self.host)?
        }
        .port(self.port)
        .timeout(Some(Duration::from_secs(30)));
        if let (Some(user), Some(password)) = (&self.username, &self.password) {
            transport = transport.credentials(Credentials::new(user.clone(), password.clone()));
        }
        transport
            .build()
            .send(mail)
            .map(drop)
            .map_err(|e| anyhow::anyhow!("the mail server: {}", text::clean(&e.to_string(), &[])))
    }
}

/// The daily report of the last 24 hours, to the channels that want it.
pub fn send_report(config: &Config, state: &State) -> Result<Vec<String>> {
    let notice = Notice::of_day(config, state, Utc::now() - TimeDelta::hours(24))?;
    Ok(send(config, &notice))
}

/// Sends to every channel that wants it. Returns what did not work.
pub fn send(config: &Config, notice: &Notice) -> Vec<String> {
    config
        .notifications
        .iter()
        .filter(|channel| channel.wants(notice))
        .filter_map(|channel| {
            let notice = channel.part(notice);
            retry(3, || channel.send(&notice))
                .err()
                .map(|e| format!("cannot notify {}: {e:#}", channel.name()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;
    use std::path::Path;

    fn config() -> Config {
        Config::parse(
            "
server: web-1
storage: {disk: {type: local, path: /b}}
backups:
  shop: {group: Shop <b>, note: 'Ask @dina', source: {type: files, paths: [/a]}}
  blog: {source: {type: files, paths: [/a]}}
notifications:
  - {type: slack, webhook_url: 'https://h.test/1', on: [failure]}
  - {type: webhook, url: 'https://h.test/2', groups: ['Shop <b>']}
",
            Path::new("/"),
        )
        .unwrap()
    }

    fn run(backup: &str, status: Status) -> Run {
        let now = chrono::Utc::now();
        Run {
            number: 1,
            backup: backup.into(),
            started_at: now,
            finished_at: Some(now),
            status,
            id: (status != Status::Failed).then(|| "x".into()),
            size: 1000,
            original_size: 5000,
            error: (status != Status::Ok).then(|| "no <space> @everyone".into()),
            warnings: Vec::new(),
            stored_in: vec!["disk".into()],
            phase: String::new(),
        }
    }

    #[test]
    fn daily_report() {
        let c = config();
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(dir.path()).unwrap();
        for status in [Status::Ok, Status::Failed] {
            let mut done = run("shop", status);
            done.number = state.start("shop").unwrap();
            state.finish(&done, None).unwrap();
        }
        let notice = Notice::of_day(&c, &state, Utc::now() - TimeDelta::hours(24)).unwrap();
        assert_eq!(notice.title, "Pulih: Daily report, 1 of 2 had a failure");
        assert_eq!(notice.icon(), "❌");
        let text = notice.text();
        assert!(text.contains("\n\n⚠️ blog: did not run\n"), "{text}");
        assert!(text.contains("❌ shop: 1 backup, "), "{text}");
        assert!(
            text.contains(", 1 failed. Last problem: no <space> @everyone"),
            "{text}"
        );

        // Only when asked for, and only the backups of its groups.
        let (slack, webhook) = (&c.notifications[0], &c.notifications[1]);
        assert!(!slack.wants(&notice) && !webhook.wants(&notice));
        let mut c = c;
        c.notifications = Config::parse(
            "storage: {disk: {type: local, path: /b}}\nbackups: {shop: {group: Shop <b>, source: \
             {type: files, paths: [/a]}}}\nnotifications: [{type: webhook, url: 'https://h.test/2', \
             groups: ['Shop <b>'], on: [failure, report]}]",
            Path::new("/"),
        )
        .unwrap()
        .notifications;
        let channel = &c.notifications[0];
        assert!(channel.wants(&notice) && channel.hears(Event::Report));
        let part = channel.part(&notice);
        assert_eq!(part.report.len(), 1);
        assert_eq!(part.title, "Pulih: Daily report, 1 of 1 had a failure");
    }

    #[test]
    fn a_report_is_a_table_in_slack() {
        let c = config();
        let mut notice = Notice::new(&c, "", Event::Report, String::new());
        notice.report = (0..150)
            .map(|n| Summary {
                backup: format!("b{n}"),
                group: None,
                made: n % 2,
                tries: n % 2,
                failed: 0,
                size: 10,
                last_problem: None,
                last_backup: None,
                stored_in: Vec::new(),
                last_backup_local: String::new(),
            })
            .collect();
        notice.retitle();
        let message = slack_table(&notice, "");
        let rows = message["blocks"][2]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 100);
        // Slack refuses an empty cell.
        for cell in rows.iter().flat_map(|r| r.as_array().unwrap()) {
            assert!(!cell["text"].as_str().unwrap().is_empty(), "{cell}");
        }
        assert_eq!(rows[1][6]["text"], "did not run");
        assert_eq!(rows[0][4]["text"], "Made (24h)");

        // Email gets the whole table, and nothing of a name is read as HTML.
        notice.report[0].backup = "<script>".into();
        let html = email_html(&notice);
        assert_eq!(html.matches("<tr>").count(), 151);
        assert!(html.contains("&lt;script&gt;") && !html.contains("<script>"));
        let more = message["blocks"][3]["elements"][0]["text"]
            .as_str()
            .unwrap();
        assert!(more.starts_with("…and 51 more"), "{more}");
    }

    #[test]
    fn notes_and_long_messages() {
        let c = config();
        let text = Notice::of_run(&c, &run("shop", Status::Failed)).text();
        assert!(text.ends_with("Note: Ask @dina\n"), "{text}");
        assert!(
            !Notice::of_run(&c, &run("blog", Status::Ok))
                .text()
                .contains("Note")
        );

        let lines: Vec<String> = (0..500).map(|n| format!("line {n}")).collect();
        let short = fit(lines, 1000);
        assert!(short.chars().count() <= 1000);
        assert!(short.ends_with(" more") && short.contains("line 0\n"));
        assert_eq!(fit(vec!["a".into(), "b".into()], 1000), "a\nb");
    }

    #[test]
    fn the_right_channels() {
        let c = config();
        let wants = |backup, status| -> Vec<&str> {
            let notice = Notice::of_run(&c, &run(backup, status));
            c.notifications
                .iter()
                .filter(|n| n.wants(&notice))
                .map(Channel::name)
                .collect()
        };
        assert_eq!(wants("shop", Status::Failed), ["slack", "webhook"]);
        assert_eq!(wants("shop", Status::Ok), ["webhook"]);
        assert_eq!(wants("blog", Status::Partial), ["slack"]);
        assert!(wants("blog", Status::Ok).is_empty());
    }

    #[test]
    fn messages_are_escaped() {
        let notice = Notice::of_run(&config(), &run("shop", Status::Failed));
        let text = slack(&notice, "").to_string();
        assert!(text.contains("*Pulih: Backup of `shop` failed*"), "{text}");
        assert!(text.contains("• *Server:* `"), "{text}");
        assert!(text.contains("*Problem*\\n```"), "{text}");
        assert!(text.contains("Shop &lt;b&gt;") && text.contains("no &lt;space&gt;"));
        assert!(!text.contains("Size"));
        assert_eq!(discord(&notice)["allowed_mentions"]["parse"], json!([]));
        let notice = Notice::of_run(&config(), &run("shop", Status::Ok));
        assert!(
            slack(&notice, "")
                .to_string()
                .contains("1.0 KB (data: 5.0 KB)")
        );
    }

    #[test]
    fn failures_call_people_in_slack() {
        let c = config();
        let hook = |mention: &str| -> Hook {
            serde_yaml_ng::from_str(&format!("{{webhook_url: 'https://h.test', {mention}}}"))
                .unwrap()
        };
        let failed = Notice::of_run(&c, &run("shop", Status::Failed));
        let fine = Notice::of_run(&c, &run("shop", Status::Ok));
        assert_eq!(hook("").mention(&failed), "<!channel> ");
        assert_eq!(hook("").mention(&fine), "");
        assert_eq!(hook("mention: here").mention(&failed), "<!here> ");
        assert_eq!(hook("mention: none").mention(&failed), "");
        assert_eq!(hook("mention: U012AB").mention(&failed), "<@U012AB> ");
        assert_eq!(hook("mention: S0OPS").mention(&failed), "<!subteam^S0OPS> ");
        assert!(hook("mention: '@dina'").check_mention().is_err());
        // A report calls people only when a backup in it failed.
        let mut report = Notice::new(&c, "", Event::Report, String::new());
        report.report = vec![Summary {
            backup: "shop".into(),
            group: None,
            made: 1,
            tries: 1,
            failed: 0,
            size: 1,
            last_problem: None,
            last_backup: None,
            stored_in: Vec::new(),
            last_backup_local: String::new(),
        }];
        assert_eq!(hook("").mention(&report), "");
        report.report[0].failed = 1;
        assert_eq!(hook("").mention(&report), "<!channel> ");
        let table = slack_table(&report, &hook("").mention(&report));
        assert!(table["text"].as_str().unwrap().starts_with("<!channel> "));

        let message = slack(&failed, &hook("").mention(&failed));
        assert!(
            message["text"]
                .as_str()
                .unwrap()
                .starts_with("<!channel> ❌")
        );
        // A note can't call anybody: only the mention is Slack's own markup.
        assert!(!message.to_string().contains("<!everyone>"));
    }

    #[test]
    fn mistakes() {
        for wrong in [
            "{type: slack, webhook_url: 'http://example.com/x'}",
            "{type: webhook, url: 'https://h.test', groups: [nobody]}",
            "{type: email, host: h, from: me, to: [a@b.c]}",
            "{type: email, host: h, from: a@b.c, to: []}",
            "{type: pigeon}",
        ] {
            let text = format!("notifications: [{wrong}]");
            assert!(Config::parse(&text, Path::new("/")).is_err(), "{wrong}");
        }
    }
}
