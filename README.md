<p align="center">
  <a href="https://github.com/indev-id/pulih"><img src="assets/brand/banner.png" alt="Pulih by Indev. Lose a server, not your data. From Developer to Developer." width="100%"></a>
</p>

# Pulih

<p>
  <a href="https://github.com/indev-id/pulih/actions/workflows/ci.yml"><img src="https://github.com/indev-id/pulih/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="https://github.com/indev-id/pulih/releases"><img src="https://img.shields.io/github/v/release/indev-id/pulih?label=release" alt="Release"></a>
  <a href="https://hub.docker.com/r/indevid/pulih"><img src="https://img.shields.io/docker/pulls/indevid/pulih?label=docker%20pulls" alt="Docker pulls"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/rust-1.89%2B-93450a?logo=rust&logoColor=white" alt="Rust 1.89 or newer"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later"></a>
  <a href="CONTRIBUTING.md"><img src="https://img.shields.io/badge/contributions-welcome-brightgreen" alt="Contributions welcome"></a>
</p>

**Lose a server, not your data.**

*Pulih* is Indonesian for "recovered". It backs up your databases and files every night, encrypts
them, stores them in as many places as you like, and tells you when something goes wrong. When you
need one back, it's one command.

<p align="center">
  <img src="assets/terminal.png" alt="Terminal: pulih status. Four backups in two groups. blog-db, sessions and shop-db are ok. shop-uploads is partial: not stored in nas, because the folder nas does not exist. Is the disk mounted?" width="768">
</p>

<p align="center"><sub>Real output, wrapped to fit. The NAS wasn't mounted, so one backup has only its copy in S3, and Pulih says so.</sub></p>

- **Encrypted before it leaves**, with a key that your server doesn't even need to have
- **Several places at once**: S3, a disk or NAS, a server with SSH, Google Drive. If one is down, the others still get it
- **Hard to lose by accident**: a restore never overwrites data unless you tell it to, and old backups
  only go after a new one is safe
- **Light**: one program of 12 MB. Backing up 1.5 GB took 10 MB of memory, or 40 MB when sent to S3
- **No lock-in**: every backup also opens [without Pulih](docs/restore.md#without-pulih), with the standard tools `age` and `zstd`

## How it works

```mermaid
flowchart LR
    data["<b>Your data</b><br/>databases, files<br/>and buckets"]
    lock["<b>Pulih locks it</b><br/>compressed and<br/>encrypted with your<br/>public key"]
    store["<b>Your storage</b><br/>S3, disk or NAS, SSH,<br/>Google Drive"]
    unlock["<b>Pulih opens it</b><br/>checked first, with your<br/>private key"]
    back["<b>Your data<br/>is back</b>"]
    chat["Slack, Discord, Telegram,<br/>email or webhook"]
    data -->|"every<br/>night"| lock
    lock -->|"to all places<br/>at once"| store
    store ==>|"<b>pulih<br/>restore</b>"| unlock
    unlock ==> back
    lock -.->|"worked,<br/>or failed"| chat
```

1. **Read.** On a schedule, with each database's own way of making a backup.
2. **Lock.** Compressed, then encrypted with your *public* key. Only your *private* key opens it, so
   whoever gets into your storage sees nothing.
3. **Store.** The same backup goes to every place you listed.
4. **Clean up.** Old backups are deleted by your rules, and the newest one never is.
5. **Bring back.** Pulih checks the whole backup first, and only then touches your database.

## Sources: what it can back up

| Source | `type` | What is saved |
| --- | --- | --- |
| **PostgreSQL** | `postgres` | One database, or all with their roles |
| **MySQL, MariaDB** | `mysql` | One database, or all |
| **SQLite** | `sqlite` | One file, also while it is in use |
| **ClickHouse** | `clickhouse` | One database, or all |
| **MongoDB** | `mongodb` | One database, or all |
| **Redis, Valkey** | `redis` | The whole server |
| **Elasticsearch, OpenSearch** | `elasticsearch` | Indices with settings, mappings and documents |
| **Typesense** | `typesense` | Collections with documents, synonyms and curations |
| **Algolia** | `algolia` | Indices with records, settings, synonyms and rules |
| **RabbitMQ** | `rabbitmq` | Users, queues, exchanges and policies, but no messages |
| **etcd** | `etcd` | Everything, such as the state of Kubernetes |
| **Consul** | `consul` | Everything: keys, services and rules |
| **Vault, OpenBao** | `vault` | Everything, still sealed |
| **Files and folders** | `files` | With permissions and links. Even [a whole server](docs/server.md) |
| **S3 buckets** | `s3` | Everything, or [only some folders](docs/configuration.md#part-of-a-bucket) |
| **Anything else** | `command` | The output of [any command](docs/configuration.md#any-command) |

[How to set up each source](docs/configuration.md#sources)

## Destinations: where it can store backups

| Destination | `type` | Good to know |
| --- | --- | --- |
| **[S3](docs/configuration.md#s3)** | `s3` | Amazon S3, Cloudflare R2, Backblaze B2, MinIO and others. The only one that can [lock backups](docs/security.md#object-lock), so that nobody can delete them |
| **[A folder](docs/configuration.md#folder)** | `local` | On this computer, a USB disk, a NAS or a network share |
| **[Another server](docs/configuration.md#another-server)** | `sftp` | Anything with SSH and SFTP |
| **[Google Drive, OneDrive, Dropbox](docs/configuration.md#google-drive-onedrive-and-others)** | `rclone` | And dozens more, through [rclone](https://rclone.org). Best as a second place |

Use several at once. Every backup goes to all of them, encrypted, unless you choose others for it.

## Install

### Let an AI do it

Give this to Claude Code or another assistant that can run commands on your server:

```text
Read https://raw.githubusercontent.com/indev-id/pulih/main/docs/ai-guide.md and set up Pulih on
this server. Show me every command that changes something before you run it. Never ask me to paste
a password or key here: tell me which file to put it in.
```

[What it is told](docs/ai-guide.md), so you can check it first.

### With Docker

The easiest way, because [indevid/pulih](https://hub.docker.com/r/indevid/pulih) also contains the
programs of the databases, such as `pg_dump`. Nothing to install: go to
[your first backup](#your-first-backup).

### Without Docker

Linux and macOS ([read the script](install.sh)). The same command updates Pulih:

```bash
curl -fsSL https://raw.githubusercontent.com/indev-id/pulih/main/install.sh | sh
```

Or build it yourself, with [Rust](https://rustup.rs) 1.89 or newer:

```bash
cargo install --locked --git https://github.com/indev-id/pulih
```

You also need the programs of your databases, such as `postgresql-client`.
[Run it as a service](docs/deployment.md#a-server-without-docker).

### On Kubernetes

There is a Helm chart: [step by step](docs/deployment.md#kubernetes).

## Your first backup

This uses Docker. Without it, leave out everything before `pulih`.

**1. Create the configuration and a key**, in a new, empty folder:

```bash
docker run --rm -v "$PWD:/etc/pulih" -w /etc/pulih indevid/pulih init
```

<sub>On Linux, if `id -u` doesn't print 1000, run `sudo chown 1000 .` first.</sub>

> [!IMPORTANT]
> **Copy `pulih.key` to your password manager now.** It's the only thing that opens your backups, and
> nobody can reset it. The command shows you how, with 1Password, Vault or by hand.

**2. Say what to back up, and where to.** This is a complete `pulih.yaml`:

```yaml
encryption:
  recipients_file: pulih.pub    # locks the backups
  key_file: pulih.key           # opens them

storage:
  offsite:
    type: s3                    # Amazon, R2, B2, MinIO and others
    bucket: my-backups
    region: ap-southeast-3
    access_key_id: ${S3_KEY}
    secret_access_key: ${S3_SECRET}

backups:
  shop-db:
    group: shop                 # what it belongs to
    source:
      type: postgres
      url: ${SHOP_DATABASE_URL}

notifications:
  - type: slack
    webhook_url: ${SLACK_WEBHOOK_URL}
```

Passwords go into a file called `.env` next to it, like in [.env.example](.env.example).

**3. Start it.** Put [docker-compose.yml](docker-compose.yml) into the same folder, then:

```bash
docker compose up -d
```

**4. Ask whether everything is fine.** This tries every database, storage and key:

```bash
docker compose exec pulih pulih check
```

**5. Make the first backup.** From now on, there is one every night at two:

```bash
docker compose exec pulih pulih backup
```

## Bring it back

Try this today, not on the day you need it. Restore into an empty test database, and nothing else is
touched:

```bash
pulih restore shop-db --to "$TEST_DATABASE_URL"
```

<p align="center">
  <img src="assets/restore.png" alt="Terminal: pulih restore shop-db --to $TEST_DATABASE_URL. It shows which backup, when it was made, where it comes from and where it goes to, with the password hidden. After typing yes: Restored." width="768">
</p>

Without `--to`, it goes back to where it came from. If there is already data, Pulih stops, unless you
add `--overwrite`. [More about restoring](docs/restore.md), also on a new computer.

## Where it can notify you

<img src="assets/channels/slack.svg" alt="" width="18" height="18" align="texttop"> Slack &nbsp;
<img src="assets/channels/discord.svg" alt="" width="18" height="18" align="texttop"> Discord &nbsp;
<img src="assets/channels/telegram.svg" alt="" width="18" height="18" align="texttop"> Telegram &nbsp;
<img src="assets/channels/email.svg" alt="" width="18" height="18" align="texttop"> Email &nbsp;
<img src="assets/channels/webhook.svg" alt="" width="18" height="18" align="texttop"> [Webhook](docs/configuration.md#notifications)

Choose for each channel whether it hears about everything or only about failures. And if Pulih itself
stops? Then [an uptime service](docs/configuration.md#notifications) can tell you.

## Commands

| Command | What it does |
| --- | --- |
| `pulih status` | How is every backup doing? Exit code 1 when something is wrong |
| `pulih monitor` | The same, live |
| `pulih backup shop-db` | Back up now |
| `pulih list --group shop` | What is stored, and where |
| `pulih restore shop-db` | Put the newest backup back |
| `pulih download shop-db` | Get the decrypted file, ready to import |
| `pulih link shop-db` | Make a download link that expires |
| `pulih verify` | Download the newest backups and check that they open |
| `pulih check` | Test the configuration, without making a backup |

The rest is in `pulih help`.

<details>
<summary><b>Share a backup</b> with a link</summary>

<br>

```bash
pulih link shop-db --expires 30m
```

For a backup in S3, you get a link from S3. For all others, Pulih serves the file on your network and
prints its address, such as `http://192.168.1.20:7677/…`. The file stays encrypted, so your colleague
also needs the key:

```bash
pulih decrypt shop-db-20261217T020000Z.dump.zst.age --key pulih.key
```

</details>

<details>
<summary><b>How long</b> backups are kept</summary>

<br>

Unless you say otherwise: the **last 3**, and one for each of the last **7 days**, **4 weeks** and
**6 months**. That is at most 20. Change it for everything, for one storage, or for one backup:

```yaml
storage:
  disk: {type: local, path: backups, keep: {last: 2}}

defaults:
  keep: {daily: 14, monthly: 12}

backups:
  ledger:
    keep: all
    source: {type: sqlite, path: ledger.db}
```

`pulih prune --dry-run` shows what would be deleted.

</details>

## Is it right for you?

**Yes, if** you run an app with a few databases and some files, and want them safe every night without
thinking about it. Each backup is complete and stands on its own, so a restore never depends on an older
one. That is on purpose: it keeps the day you need it simple.

For some jobs, another tool fits better, alone or next to Pulih:

| You need | Use |
| --- | --- |
| Only the changes saved, for hundreds of gigabytes of files | [restic](https://restic.net) |
| To go back to any second, not only to the last backup | [pgBackRest](https://pgbackrest.org) for PostgreSQL |
| An exact copy of a machine that boots by itself | The snapshots of your cloud provider or Proxmox. Pulih can [rebuild a server](docs/server.md) on a fresh install |

Pulih is at 0.x: it works, and [real servers are destroyed and restored](CONTRIBUTING.md#check-your-change)
for every change, but commands and configuration can still [change](CHANGELOG.md).

## Read more

[Configuration](docs/configuration.md) ·
[Deployment](docs/deployment.md) ·
[Restore](docs/restore.md) ·
[A whole server](docs/server.md) ·
[Security](docs/security.md) ·
[Let an AI set it up](docs/ai-guide.md)

## Join in

Found a bug, or missing a database? [Open an issue](https://github.com/indev-id/pulih/issues/new/choose).
Have a question? [Ask it here](https://github.com/indev-id/pulih/discussions). Want to help? Start with
[Contributing](CONTRIBUTING.md). Found a security problem? [Report it privately](SECURITY.md).

Pulih is free software under the [GPL-3.0-or-later](LICENSE): use it, change it and share it, also at
work. If you pass on a changed version, share its source too.

## Made by Indev

<a href="https://indev.id/en"><img src="assets/brand/indev-mark.svg" alt="Indev" width="40"></a>

Made by [Indev](https://indev.id/en), a digital product studio in Indonesia.
From Developer to Developer. Also try [Ronda](https://github.com/indev-id/ronda), which tells you which
vulnerabilities your software has, and [awas](https://github.com/indev-id/awas), which tells you when
your server is attacked.
