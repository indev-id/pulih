//! The commands.

use crate::backup;
use crate::catalog::{self, Manifest};
use crate::config::Config;
use crate::crypt::{self, Keys};
use crate::doctor::{self, Level};
use crate::link;
use crate::notify::Notice;
use crate::render::{self, Color, Paint};
use crate::restore::{self, Options};
use crate::state::{State, Status};
use crate::stop;
use crate::text;
use crate::verify;
use crate::watch;
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(
    version,
    about = "Light, encrypted, automatic backups for databases, S3 buckets and files",
    after_help = "Start with `pulih init`, then `pulih check`, `pulih backup` and `pulih watch`."
)]
struct Cli {
    /// Configuration file [default: pulih.yaml here, or /etc/pulih/pulih.yaml]
    #[arg(short, long, global = true, env = "PULIH_CONFIG", value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a configuration and an encryption key
    Init {
        #[arg(default_value = "pulih.yaml")]
        path: PathBuf,
    },
    /// Create an encryption key: FILE.key and FILE.pub
    Keygen {
        #[arg(default_value = "pulih")]
        file: PathBuf,
    },
    /// Test the configuration, storages, databases and key, without making a backup
    Check {
        #[command(flatten)]
        key: Key,
    },
    /// Make backups now
    Backup {
        /// All of them, unless given
        names: Vec<String>,
        /// Only the ones of this group
        #[arg(short, long)]
        group: Option<String>,
    },
    /// Run backups on schedule until stopped
    Watch,
    /// Show how every backup is doing. The exit code is 1 when something is wrong
    Status {
        /// Only the ones of this group
        #[arg(short, long)]
        group: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Like status, but live
    Monitor {
        /// Only the ones of this group
        #[arg(short, long)]
        group: Option<String>,
    },
    /// List the stored backups
    List {
        /// All of them, unless given
        names: Vec<String>,
        /// Only the ones of this group
        #[arg(short, long)]
        group: Option<String>,
        /// Only the ones with this tag
        #[arg(short, long)]
        tag: Option<String>,
        /// Only look in this storage
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Put a backup back, into the original place or another one
    Restore {
        #[command(flatten)]
        which: Which,
        #[command(flatten)]
        key: Key,
        /// Another place: a database URL, a folder, a file, or the name of an S3 storage
        #[arg(long, value_name = "PLACE")]
        to: Option<String>,
        /// Replace what is already there
        #[arg(long)]
        overwrite: bool,
        /// Do not ask
        #[arg(short, long)]
        yes: bool,
        /// More arguments for the program that restores, such as pg_restore
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// Download a backup and decrypt it, ready to import
    Download {
        #[command(flatten)]
        which: Which,
        #[command(flatten)]
        key: Key,
        /// Where to write it; - is the standard output
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Leave it encrypted
        #[arg(long)]
        encrypted: bool,
    },
    /// Decrypt a backup file that you already have
    Decrypt {
        file: PathBuf,
        #[command(flatten)]
        key: Key,
        /// Where to write it; - is the standard output
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Create a temporary link to download a backup, which stays encrypted
    Link {
        #[command(flatten)]
        which: Which,
        /// How long it works
        #[arg(short, long, default_value = "1h", value_name = "DURATION")]
        expires: String,
        /// Serve it from this computer, even when the storage can make links
        #[arg(long)]
        serve: bool,
        /// Port for serving
        #[arg(short, long, default_value_t = 7677)]
        port: u16,
        /// Address to listen on
        #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::UNSPECIFIED))]
        listen: IpAddr,
        /// How others reach this computer, when it is not its own address
        #[arg(long, value_name = "HOST[:PORT]")]
        host: Option<String>,
        /// Stop after the first complete download
        #[arg(long)]
        once: bool,
    },
    /// Download backups again and check that they can be restored
    Verify {
        /// Names or IDs. The newest of every backup, unless given
        names: Vec<String>,
        /// Only look in this storage
        #[arg(long)]
        from: Option<String>,
        #[command(flatten)]
        key: Key,
    },
    /// Delete old backups according to `keep`. This also happens after every backup
    Prune {
        /// All of them, unless given
        names: Vec<String>,
        /// Only show what would be deleted
        #[arg(long)]
        dry_run: bool,
    },
    /// Send a test message to every channel
    TestNotify,
    /// Show how every backup went in the last 24 hours, as the daily report says it
    Report {
        /// Also send it to the channels that have `report` in `on`
        #[arg(long)]
        send: bool,
    },
    /// Exit with 0 while `pulih watch` works, for Docker and Kubernetes
    #[command(hide = true)]
    Health,
}

#[derive(Args)]
struct Which {
    /// An ID from `pulih list`, or a name for the newest one
    backup: String,
    /// The storage to take it from
    #[arg(long, value_name = "STORAGE")]
    from: Option<String>,
}

#[derive(Args)]
struct Key {
    /// File with the private key [default: from the configuration]
    #[arg(short, long = "key", env = "PULIH_KEY_FILE", value_name = "FILE")]
    key: Option<PathBuf>,
}

/// Something is wrong, and it was already explained.
struct Unhealthy;

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    stop::listen();
    // The only place that chooses the cryptography for connections.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    match run(cli) {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(Unhealthy)) => ExitCode::FAILURE,
        Err(e) => {
            // `pulih list | head` closes the pipe early, which is fine.
            let broken = |e: &io::Error| e.kind() == io::ErrorKind::BrokenPipe;
            if e.downcast_ref::<io::Error>().is_some_and(broken) {
                return ExitCode::SUCCESS;
            }
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> Result<Result<(), Unhealthy>> {
    let load = || Config::load(cli.config.as_deref());
    let mut healthy = true;
    match cli.command {
        Command::Init { path } => init(&path)?,
        Command::Keygen { file } => {
            let (key, public) = keygen(&file)?;
            println!("Private key: {}", key.display());
            println!("Public key:  {}\n", public.display());
            print(&save_key(&key, &Paint::stdout()))?;
        }
        Command::Check { key } => healthy = check(&load()?, &key)?,
        Command::Backup { names, group } => healthy = back_up(&load()?.0, names, group)?,
        Command::Watch => {
            let (config, _) = load()?;
            let keys = Keys::load(None, Some(&config.encryption))?;
            watch::run(&config, &keys)?;
        }
        Command::Status { group, json } => {
            let (config, _) = load()?;
            let state = State::open(&config.data_dir)?;
            check_group(&config, group.as_deref())?;
            let all = render::health(&config, &state, |_, g| in_group(g, group.as_deref()))?;
            let watching = state.watching()?;
            if json {
                let value = serde_json::json!({"watching": watching, "backups": all});
                print(&format!("{}\n", serde_json::to_string_pretty(&value)?))?;
            } else {
                print(&format!(
                    "\n{}",
                    render::status(&all, watching, &Paint::stdout())
                ))?;
            }
            healthy = !all.iter().any(render::Health::is_bad);
        }
        Command::Monitor { group } => monitor(&load()?.0, group.as_deref())?,
        Command::List {
            names,
            group,
            tag,
            from,
            json,
        } => list(&load()?.0, &names, group, tag, from, json)?,
        Command::Restore {
            which,
            key,
            to,
            overwrite,
            yes,
            extra,
        } => {
            let options = Options {
                to: to.as_deref(),
                overwrite,
                extra: &extra,
            };
            restore(&load()?.0, &which, &key, &options, yes)?;
        }
        Command::Download {
            which,
            key,
            output,
            encrypted,
        } => download(&load()?.0, &which, &key, output, encrypted)?,
        Command::Decrypt { file, key, output } => {
            // It also works without any configuration, for a colleague who only got the file.
            let config = load().ok();
            let keys = Keys::load(key.key.as_deref(), config.as_ref().map(|c| &c.0.encryption))?;
            decrypt(&file, &keys, output)?;
        }
        Command::Link {
            which,
            expires,
            serve,
            port,
            listen,
            host,
            once,
        } => {
            let valid = text::duration(&expires).context("--expires")?;
            let place = SocketAddr::new(listen, port);
            create_link(
                &load()?.0,
                &which,
                valid,
                serve,
                place,
                host.as_deref(),
                once,
            )?;
        }
        Command::Verify { names, from, key } => {
            let (config, _) = load()?;
            let keys = Keys::load(key.key.as_deref(), Some(&config.encryption))?;
            healthy = verify_some(&config, names, from.as_deref(), &keys)?;
        }
        Command::Prune { names, dry_run } => prune(&load()?.0, names, dry_run)?,
        Command::TestNotify => {
            let (config, _) = load()?;
            if config.notifications.is_empty() {
                bail!("there are no `notifications` in the configuration");
            }
            for channel in &config.notifications {
                match channel.send(&Notice::test(&config)) {
                    Ok(()) => println!("{}: sent", channel.name()),
                    Err(e) => {
                        healthy = false;
                        println!("{}: {e:#}", channel.name());
                    }
                }
            }
        }
        Command::Report { send } => {
            let (config, _) = load()?;
            let state = State::open(&config.data_dir)?;
            let notice = Notice::of_day(
                &config,
                &state,
                chrono::Utc::now() - chrono::TimeDelta::hours(24),
            )?;
            print!("{}", notice.text());
            if send {
                if !config
                    .notifications
                    .iter()
                    .any(|c| c.hears(crate::notify::Event::Report))
                {
                    bail!("no channel has `report` in `on`");
                }
                let problems = crate::notify::send(&config, &notice);
                for problem in &problems {
                    println!("{problem}");
                }
                healthy = problems.is_empty();
            }
        }
        Command::Health => {
            let (config, _) = load()?;
            healthy = State::open(&config.data_dir)?.watching()?;
            println!("{}", if healthy { "working" } else { "not working" });
        }
    }
    Ok(if healthy { Ok(()) } else { Err(Unhealthy) })
}

/// Unlike `println!`, a closed pipe is an error here and not a crash.
fn print(text: &str) -> Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()?;
    Ok(())
}

/// Creates a file that did not exist, readable only by its owner when it is secret.
fn create(path: &Path, text: &str, mode: u32) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            // A key that is gone after a power cut would take its backups with it.
            file.sync_all()
        })
        .with_context(|| format!("cannot create {}", path.display()))
}

fn keygen(base: &Path) -> Result<(PathBuf, PathBuf)> {
    // Not `with_extension`, which would make the same files for `shop.a` and `shop.b`.
    let base = base.to_str().context("the name has invalid characters")?;
    let base = base.strip_suffix(".key").unwrap_or(base);
    let key = PathBuf::from(format!("{base}.key"));
    let public = PathBuf::from(format!("{base}.pub"));
    for path in [&key, &public] {
        if path.exists() {
            // Overwriting a key would make all its backups unreadable.
            bail!("{} already exists", path.display());
        }
    }
    let pair = crypt::generate();
    create(&key, &pair.private_file, 0o600)?;
    create(&public, &format!("{}\n", pair.public), 0o644)?;
    Ok((key, public))
}

/// Printed whenever a key was made. The key itself is not: the output may end up in a log.
fn save_key(key: &Path, paint: &Paint) -> String {
    let file = key.display().to_string();
    // Safe to paste, whatever the folder is called.
    let quoted = if file
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c))
    {
        file.clone()
    } else {
        format!("'{}'", file.replace('\'', "'\\''"))
    };
    let line = paint.color(Color::Yellow, &"━".repeat(76));
    let title = paint.color(Color::Bold, &format!("SAVE THIS KEY NOW: {file}"));
    format!(
        "{line}
  {title}

  It is the only thing that opens your backups. If it is lost, they are lost:
  nobody can reset it. Whoever has it can read all of them, so never send it by
  chat or email. Put a copy into one of these before you go on:

    1Password   op document create {quoted} --title 'Pulih backup key'
    Vault       vault kv put secret/pulih key=@{quoted}
    By hand     cat {quoted}
                and copy all of it into your password manager

  Then see whether the copy is good:  pulih check --key COPY
{line}
"
    )
}

fn init(path: &Path) -> Result<()> {
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    let folder = path.parent().unwrap_or(Path::new(""));
    if !folder.as_os_str().is_empty() {
        fs::create_dir_all(folder)?;
    }
    let key = folder.join("pulih.key");
    let new_key = !key.exists();
    if new_key {
        keygen(&folder.join("pulih"))?;
    }
    crate::state::private_folder(&folder.join("backups"))?;
    // It may get passwords later.
    create(path, include_str!("../packaging/pulih.yaml"), 0o600)?;
    println!("Created {}\n", path.display());
    if new_key {
        print(&save_key(&key, &Paint::stdout()))?;
    } else {
        println!("{} was there already, and is used.", key.display());
    }
    println!(
        "\nThen:\n\n  1. Add your databases and storage to {}",
        path.display()
    );
    println!("  2. pulih check");
    println!("  3. pulih backup");
    println!("  4. pulih watch");
    Ok(())
}

fn check((config, path): &(Config, PathBuf), key: &Key) -> Result<bool> {
    let keys = Keys::load(key.key.as_deref(), Some(&config.encryption))?;
    let paint = Paint::stdout();
    let good = doctor::run(config, path, &keys, &mut |finding| {
        let mark = match finding.level {
            Level::Good => paint.color(Color::Green, "✓"),
            Level::Warning => paint.color(Color::Yellow, "!"),
            Level::Bad => paint.color(Color::Red, "✗"),
        };
        println!("{mark} {}: {}", finding.subject, finding.text);
    });
    if config.backups.is_empty() {
        println!(
            "\nThere are no backups yet. Add one to `backups` in {}.",
            path.display()
        );
    } else if good {
        println!("\nEverything works.");
    }
    Ok(good)
}

fn in_group(group: Option<&str>, wanted: Option<&str>) -> bool {
    wanted.is_none() || group == wanted
}

fn check_group(config: &Config, group: Option<&str>) -> Result<()> {
    if let Some(group) = group
        && !config
            .backups
            .values()
            .any(|b| b.group.as_deref() == Some(group))
    {
        bail!("no backup has the group `{group}`");
    }
    Ok(())
}

/// The given names, or all of the group, or all.
fn choose(config: &Config, names: Vec<String>, group: Option<&str>) -> Result<Vec<String>> {
    check_group(config, group)?;
    let names = if names.is_empty() {
        config.backups.keys().cloned().collect()
    } else {
        names
    };
    let mut chosen = Vec::new();
    for name in names {
        let backup = config.backup(&name)?;
        if in_group(backup.group.as_deref(), group) {
            chosen.push(name);
        }
    }
    if chosen.is_empty() {
        bail!("there are no backups to choose from");
    }
    Ok(chosen)
}

fn back_up(config: &Config, names: Vec<String>, group: Option<String>) -> Result<bool> {
    let mut healthy = true;
    for name in choose(config, names, group.as_deref())? {
        if stop::stopped() {
            bail!("stopped");
        }
        crate::log!("{name}: started");
        match backup::run(config, &name) {
            Ok(run) => {
                watch::report(config, &run);
                healthy &= run.status == Status::Ok;
                if let Some(id) = run.id {
                    println!("{id}");
                }
            }
            Err(e) => {
                healthy = false;
                eprintln!("error: {e:#}");
            }
        }
    }
    Ok(healthy)
}

fn monitor(config: &Config, group: Option<&str>) -> Result<()> {
    if !io::stdout().is_terminal() {
        bail!("monitor needs a terminal. Use `pulih status`, perhaps with --json");
    }
    check_group(config, group)?;
    let state = State::open(&config.data_dir)?;
    let paint = Paint::stdout();
    // A second screen, so that the text before comes back at the end.
    print("\x1b[?1049h\x1b[?25l")?;
    let work = || -> Result<()> {
        while !stop::stopped() {
            let all = render::health(config, &state, |_, g| in_group(g, group))?;
            let now = chrono::Utc::now().with_timezone(&config.zone()?);
            let title = format!(
                "{}  {}  {}",
                paint.color(Color::Bold, "Pulih"),
                config.server,
                now.format("%Y-%m-%d %H:%M:%S %Z")
            );
            let body = render::status(&all, state.watching()?, &paint);
            let end = paint.color(Color::Dim, "Ctrl-C to leave");
            let screen = format!("\n  {title}\n\n{body}\n  {end}\n");
            // Clearing only the rest of each line does not flicker.
            let screen = screen.replace('\n', "\x1b[K\n");
            print(&format!("\x1b[H{screen}\x1b[J"))?;
            stop::sleep(Duration::from_secs(1));
        }
        Ok(())
    };
    let result = work();
    print("\x1b[?25h\x1b[?1049l")?;
    result
}

fn list(
    config: &Config,
    names: &[String],
    group: Option<String>,
    tag: Option<String>,
    from: Option<String>,
    json: bool,
) -> Result<()> {
    if let Some(from) = &from
        && !config.storage.contains_key(from)
    {
        bail!("there is no storage `{from}` in the configuration");
    }
    let wanted = |name: &str| names.is_empty() || names.iter().any(|n| n == name);
    let (all, problems) = catalog::overview(config, wanted, from.as_deref());
    let items: Vec<(&Manifest, &[String])> = all
        .values()
        .flat_map(|ids| ids.values().rev())
        .map(|(manifest, places)| (manifest, places.as_slice()))
        .filter(|(m, _)| in_group(m.group.as_deref(), group.as_deref()))
        .filter(|(m, _)| tag.as_ref().is_none_or(|t| m.tags.contains(t)))
        .collect();
    if json {
        let values: Vec<serde_json::Value> = items
            .iter()
            .map(|(manifest, places)| {
                let mut value = serde_json::to_value(manifest)?;
                value["stored_in"] = serde_json::to_value(places)?;
                Ok(value)
            })
            .collect::<Result<_>>()?;
        print(&format!("{}\n", serde_json::to_string_pretty(&values)?))?;
    } else if !items.is_empty() {
        print(&format!(
            "\n{}",
            render::list(&items, config.zone()?, &Paint::stdout())
        ))?;
    } else if problems.is_empty() {
        println!("There are no backups yet.");
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("\nerror: "));
    }
    Ok(())
}

fn restore(config: &Config, which: &Which, key: &Key, options: &Options, yes: bool) -> Result<()> {
    let keys = Keys::load(key.key.as_deref(), Some(&config.encryption))?;
    let found = catalog::find(config, &which.backup, which.from.as_deref())?;
    let target = restore::target(config, &found, options.to)?;
    let m = &found.manifest;
    let made = m.created_at.with_timezone(&config.zone()?);
    let paint = Paint::stderr();
    let label = |text| paint.color(Color::Dim, text);
    let id = paint.color(Color::Bold, &m.id);
    eprintln!(
        "{}  {id} ({}, {})",
        label("Restore"),
        m.kind,
        text::size(m.size)
    );
    eprintln!("{}     {}", label("Made"), made.format("%Y-%m-%d %H:%M %Z"));
    eprintln!("{}     {}", label("From"), found.storage_name);
    eprintln!("{}       {}", label("To"), target.describe());
    if options.overwrite {
        let text = "This replaces what is there now.";
        eprintln!("\n{}", paint.color(Color::Yellow, text));
    }
    if !yes {
        if !io::stdin().is_terminal() {
            bail!("add --yes to restore without a question");
        }
        eprint!("\nType yes to go on: ");
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if answer.trim() != "yes" {
            bail!("nothing was changed");
        }
    }
    for warning in restore::run(config, &found, &keys, &target, options)? {
        eprintln!("{} {warning}", paint.color(Color::Yellow, "warning:"));
    }
    eprintln!("\n{}", paint.color(Color::Green, "Restored."));
    Ok(())
}

/// Writes to a file that only exists when everything worked, or to the standard output.
fn write_to(output: &Path, work: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    if output == Path::new("-") {
        let mut out = io::stdout().lock();
        work(&mut out)?;
        out.flush()?;
        return Ok(());
    }
    if output.exists() {
        bail!("{} already exists", output.display());
    }
    let folder = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Temporary files are only readable by their owner. Good, because it is not encrypted.
    let mut file = tempfile::Builder::new()
        .prefix(".pulih-")
        .tempfile_in(folder)
        .with_context(|| format!("cannot write to {}", folder.display()))?;
    work(&mut file)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(output)?;
    Ok(())
}

fn download(
    config: &Config,
    which: &Which,
    key: &Key,
    output: Option<PathBuf>,
    encrypted: bool,
) -> Result<()> {
    let found = catalog::find(config, &which.backup, which.from.as_deref())?;
    verify::check_origin(&found, config, &State::open(&config.data_dir)?)?;
    let m = &found.manifest;
    if encrypted {
        let output = output.unwrap_or_else(|| m.file().into());
        write_to(&output, |out| verify::copy_to(&found, out))?;
        if output != Path::new("-") {
            eprintln!("Saved {}", output.display());
        }
        return Ok(());
    }
    let keys = Keys::load(key.key.as_deref(), Some(&config.encryption))?;
    let output = output.unwrap_or_else(|| format!("{}.{}", m.id, m.extension).into());
    write_to(&output, |out| verify::decrypt_to(&found, &keys, out))?;
    if output != Path::new("-") {
        eprintln!("Saved {}, which is NOT encrypted", output.display());
        if let Some(hint) =
            restore::import_hint(&m.kind, &m.extension, &output.display().to_string())
        {
            eprintln!("Import it with: {hint}");
        }
    }
    Ok(())
}

fn decrypt(file: &Path, keys: &Keys, output: Option<PathBuf>) -> Result<()> {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .context("no file name")?;
    let output = match output {
        Some(output) => output,
        None => name
            .strip_suffix(".zst.age")
            .or_else(|| name.strip_suffix(".zst"))
            .context("the name does not end with .zst.age, so choose a name with --output")?
            .into(),
    };
    let input = File::open(file).with_context(|| format!("cannot read {}", file.display()))?;
    let encrypted = name.ends_with(".age");
    write_to(&output, |out| {
        io::copy(&mut crypt::open(input, keys, encrypted)?, out).context("the file is damaged")?;
        Ok(())
    })?;
    if output != Path::new("-") {
        eprintln!("Saved {}, which is NOT encrypted", output.display());
    }
    Ok(())
}

fn create_link(
    config: &Config,
    which: &Which,
    valid: Duration,
    serve: bool,
    place: SocketAddr,
    host: Option<&str>,
    once: bool,
) -> Result<()> {
    let found = catalog::find(config, &which.backup, which.from.as_deref())?;
    let m = &found.manifest;
    let file = m.file();
    let open = if m.encrypted {
        "It is encrypted. Open it with:"
    } else {
        "WARNING: it is NOT encrypted. Everybody with the link can read it. Unpack it with:"
    };
    let instructions = |url: &str| {
        eprintln!(
            "\nWorks for {}. Download it with:\n\n  curl -o {file} '{url}'\n",
            text::seconds(valid.as_secs())
        );
        eprintln!("{open}\n\n  pulih decrypt {file} --key pulih.key\n");
    };
    if !serve && let Some(url) = found.storage.link(&m.key(), valid) {
        if valid > Duration::from_secs(7 * 86400) {
            bail!("a link to S3 can work for 7 days at most");
        }
        let url = url?;
        println!("{url}");
        instructions(&url);
        return Ok(());
    }
    let server = link::Server::new(place, &file, valid, once.then_some(1))?;
    let url = server.url(host)?;
    println!("{url}");
    instructions(&url);
    eprintln!("Keep this running. Ctrl-C ends it, and the link stops working.");
    server.run(&found)
}

fn verify_some(
    config: &Config,
    names: Vec<String>,
    from: Option<&str>,
    keys: &Keys,
) -> Result<bool> {
    let names = if names.is_empty() {
        choose(config, names, None)?
    } else {
        names
    };
    let state = State::open(&config.data_dir)?;
    let paint = Paint::stdout();
    let mut healthy = true;
    for name in names {
        let check = || -> Result<String> {
            let found = catalog::find(config, &name, from)?;
            let result = verify::verify(&found, config, keys, &state)?;
            Ok(format!(
                "{} in {}: {result}",
                found.manifest.id, found.storage_name
            ))
        };
        match check() {
            Ok(text) => println!("{} {text}", paint.color(Color::Green, "✓")),
            Err(e) => {
                healthy = false;
                println!("{} {name}: {e:#}", paint.color(Color::Red, "✗"));
            }
        }
    }
    Ok(healthy)
}

fn prune(config: &Config, names: Vec<String>, dry_run: bool) -> Result<()> {
    let state = State::open(&config.data_dir)?;
    for name in choose(config, names, None)? {
        let Some(_lock) = state.lock(&name)? else {
            bail!("{name} is being backed up right now");
        };
        let backup = config.backup(&name)?;
        for place in config.destinations(backup) {
            let storage = config.storage[place].open()?;
            let keep = config.keep(backup, place);
            let plan = backup::plan(storage.as_ref(), &name, &keep, config)?;
            let word = if dry_run { "would delete" } else { "deleted" };
            if !dry_run {
                plan.execute(storage.as_ref())?;
            }
            println!(
                "{name} in {place}: keeps {}, {word} {} (rule: {keep})",
                plan.keep.len(),
                plan.delete.len()
            );
            for id in &plan.delete {
                println!("  {id}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_new_key_comes_with_a_warning_but_is_not_printed() {
        let dir = tempfile::tempdir().unwrap();
        let (key, public) = keygen(&dir.path().join("shop.prod")).unwrap();
        assert!(key.ends_with("shop.prod.key") && public.ends_with("shop.prod.pub"));
        // The same name again, however it is written, must not replace it.
        assert!(keygen(&dir.path().join("shop.prod.key")).is_err());
        let text = save_key(&key, &Paint::none());
        assert!(text.contains("SAVE THIS KEY NOW") && text.contains("op document create"));
        assert!(!text.contains("AGE-SECRET-KEY"));
        let text = save_key(Path::new("my key's.key"), &Paint::none());
        assert!(text.contains(r"cat 'my key'\''s.key'"), "{text}");
    }
}
