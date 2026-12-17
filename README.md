# Pulih

**Automatic, encrypted backups of your databases, buckets and files. One command brings them back.**

*Pulih* is Indonesian for "recovered". It runs on a schedule, stores every backup in as many places
as you like, and tells you when one fails.

```
  GROUP  BACKUP        KIND      STATE      LAST GOOD  SIZE     NEXT    HISTORY
  shop   shop-db       postgres  ✓ ok       3h ago     814 MB   in 20h  ●●●●●●●●●●
  shop   shop-uploads  s3        ✗ partial  3h ago     4.0 GB   in 20h  ●●●●●●●●●◐
  blog   blog-db       mysql     ✗ failed   1d ago     3.5 MB   in 20h  ●●●●●●●●●✗

  ✗ shop-uploads: not stored in server: the folder backups does not exist on the server
  ✗ blog-db: the server does not answer
```

- **Backs up** PostgreSQL, MySQL, MariaDB, MongoDB, ClickHouse, Elasticsearch, OpenSearch, Redis,
  Valkey, SQLite, etcd, Consul, Vault, RabbitMQ, S3 buckets, files and folders, and the output of
  [any command](docs/configuration.md#any-command)
- **Stores** in S3 (Amazon, R2, B2, MinIO and others), in a folder or mounted disk, and on any server
  with SSH. In all of them at once, if you like
- **Safe**: encrypted before it leaves, with a key that the server doesn't need to have.
  [All layers](docs/security.md)
- **Light**: one program of 12 MB. A backup of 1.5 GB used 10 MB of memory, and 40 MB when it went to S3
- **No lock-in**: every backup also opens with the standard tools
  [`age` and `zstd`](docs/restore.md#without-pulih)

## Start with Docker

There is no release yet, so build the image first. It contains the database programs too:

```bash
docker build -t indevid/pulih https://github.com/indev-id/pulih.git
```

**1. Create the configuration and a key**, in a new folder:

```bash
docker run --rm -v "$PWD:/etc/pulih" -w /etc/pulih indevid/pulih init
```

On Linux, if `id -u` doesn't print 1000, run `sudo chown 1000 .` first.

**Copy `pulih.key` to your password manager now**, as the command tells you. Without it, nobody can
open the backups.

**2. Say what to back up, and where to**, in `pulih.yaml`:

```yaml
encryption:
  recipients_file: pulih.pub
  key_file: pulih.key

storage:
  offsite:
    type: s3
    bucket: my-backups
    region: ap-southeast-3
    access_key_id: ${S3_KEY}
    secret_access_key: ${S3_SECRET}

backups:
  shop-db:
    group: shop
    source:
      type: postgres
      url: ${SHOP_DATABASE_URL}

notifications:
  - type: slack
    webhook_url: ${SLACK_WEBHOOK_URL}
```

Passwords go into a file `.env` beside it. See [.env.example](.env.example).

**3. Start it** with [docker-compose.yml](docker-compose.yml):

```bash
docker compose up -d
```

```bash
docker compose exec pulih pulih check
```

```bash
docker compose exec pulih pulih backup
```

`check` tests every database, storage and key. From now on, a backup is made every night at two.

Kubernetes, or a server without Docker? See [deployment](docs/deployment.md).

## Every day

| Command | What it does |
| --- | --- |
| `pulih status` | How every backup is doing. Exit code 1 when something is wrong |
| `pulih monitor` | The same, live |
| `pulih list --group shop` | All stored backups of a group |
| `pulih backup shop-db` | Makes a backup now |
| `pulih restore shop-db` | Puts the newest backup back |
| `pulih download shop-db` | Gives you the decrypted file, ready to import |
| `pulih link shop-db` | Makes a download link that stops working after an hour |
| `pulih verify` | Downloads the newest backups and checks that they can be opened |

## Restore

```bash
pulih restore shop-db
```

It downloads the whole backup and checks it before it touches anything. If the target isn't empty, it
stops, unless you add `--overwrite`. To try a backup without risk, restore it to another database:

```bash
pulih restore shop-db --to postgres://me@localhost/test
```

[More about restoring](docs/restore.md), also on a new computer or without Pulih.

## Download links

```bash
pulih link shop-db --expires 30m
```

A backup in S3 gets a link from S3. For all others, Pulih serves the file on your network and prints
its address, such as `http://192.168.1.20:7677/…`. The link is secret and expires. The file stays
encrypted, so the other side also needs the key:

```bash
pulih decrypt shop-db-20261217T020000Z.dump.zst.age --key pulih.key
```

## How long backups are kept

Unless you say otherwise, Pulih keeps the **last 3**, and one for each of the last **7 days**,
**4 weeks** and **6 months**. That is at most 20 files. Change it for everything, for one storage, or
for one backup:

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

`pulih prune --dry-run` shows what would be deleted. The newest backup is never deleted.

## What it doesn't do

- **No incremental backups.** Every run stores everything again. For buckets and folders with
  hundreds of gigabytes, use restic, or the replication of your S3 provider
- **No point-in-time recovery.** You can go back to a backup, not to any second. Use pgBackRest or
  WAL-G next to it if you need that
- **No bootable copy of a system.** But you can [back up a whole server](docs/server.md) and put it on
  a new one, or save the image of a volume

Pulih is at 0.x: commands and configuration can still [change](CHANGELOG.md).

[Configuration](docs/configuration.md) · [Deployment](docs/deployment.md) ·
[Restore](docs/restore.md) · [Whole server](docs/server.md) · [Security](docs/security.md) · [Contributing](CONTRIBUTING.md) ·
[GPL-3.0-or-later](LICENSE)
