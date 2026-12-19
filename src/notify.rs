//! Tells people that a backup was made, or that it failed.

use crate::config::Config;
use crate::http;
use crate::state::{Run, Status};
use crate::storage::s3::retry;
use crate::text;
use anyhow::{Context, Result, bail};
use lettre::message::Mailbox;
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
}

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
    /// All details, for webhooks.
    pub run: Option<Run>,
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
            run: None,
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

    fn icon(&self) -> &'static str {
        match (self.event, self.warnings.is_empty()) {
            (Event::Failure, _) => "❌",
            (Event::Success, false) => "⚠️",
            (Event::Success, true) => "✅",
        }
    }

    /// Every line after the title.
    fn lines(&self, bold: impl Fn(&str) -> String, plain: impl Fn(&str) -> String) -> Vec<String> {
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

fn slack(notice: &Notice) -> Value {
    let lines = notice.lines(|n| format!("*{n}*"), escape_slack).join("\n");
    json!({
        // Shown in the notification of the phone.
        "text": format!("{} {}", notice.icon(), escape_slack(&notice.title)),
        "blocks": [{
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": format!("{} *{}*\n{lines}", notice.icon(), escape_slack(&notice.title)),
            },
        }],
        "unfurl_links": false,
    })
}

fn discord(notice: &Notice) -> Value {
    let lines = notice
        .lines(|n| format!("**{n}**"), discord_text)
        .join("\n");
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
            Self::Slack(c) | Self::Discord(c) => http::check_url(&c.webhook_url),
            Self::Webhook(c) => http::check_url(&c.url),
            Self::Telegram(c) if !c.chat_id.is_number() && !c.chat_id.is_string() => {
                bail!("chat_id must be a number or @name")
            }
            Self::Telegram(_) => Ok(()),
            Self::Email(c) => {
                if c.to.is_empty() {
                    bail!("`to` is empty");
                }
                c.message("test", String::new()).map(drop)
            }
        }
    }

    fn wants(&self, notice: &Notice) -> bool {
        let (on, groups) = self.rules();
        on.contains(&notice.event)
            && (groups.is_empty() || notice.group.as_ref().is_some_and(|g| groups.contains(g)))
    }

    pub fn send(&self, notice: &Notice) -> Result<()> {
        match self {
            Self::Slack(c) => http::post(&c.webhook_url, &[], &slack(notice)),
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
                let lines = notice
                    .lines(|n| format!("<b>{n}</b>"), escape_slack)
                    .join("\n");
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
                let lines = notice.lines(str::to_string, str::to_string).join("\n");
                let title = format!("{} {}", notice.icon(), notice.title);
                c.send(&c.message(&title, format!("{}\n\n{lines}\n", notice.title))?)
            }
        }
    }
}

impl Email {
    fn message(&self, subject: &str, body: String) -> Result<Mail> {
        let address = |text: &str| -> Result<Mailbox> {
            text.parse()
                .ok()
                .with_context(|| format!("`{text}` is not an email address"))
        };
        let mut mail = Mail::builder().from(address(&self.from)?).subject(subject);
        for to in &self.to {
            mail = mail.to(address(to)?);
        }
        Ok(mail.body(body)?)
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

/// Sends to every channel that wants it. Returns what did not work.
pub fn send(config: &Config, notice: &Notice) -> Vec<String> {
    config
        .notifications
        .iter()
        .filter(|channel| channel.wants(notice))
        .filter_map(|channel| {
            retry(3, || channel.send(notice))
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
  shop: {group: Shop <b>, source: {type: files, paths: [/a]}}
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
        let text = slack(&notice)["blocks"][0]["text"]["text"].to_string();
        assert!(text.contains("*Pulih: Backup of shop failed*"), "{text}");
        assert!(text.contains("Shop &lt;b&gt;") && text.contains("no &lt;space&gt;"));
        assert!(!text.contains("Size"));
        assert_eq!(discord(&notice)["allowed_mentions"]["parse"], json!([]));
        let notice = Notice::of_run(&config(), &run("shop", Status::Ok));
        assert!(slack(&notice).to_string().contains("1.0 KB (data: 5.0 KB)"));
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
