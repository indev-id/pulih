# Pulih

**Lose a server, not your data.**

Pulih backs up your databases and files every night, encrypts them, stores them in S3, on a disk, on a
server with SSH or in Google Drive, and tells you when something goes wrong. One command brings them back.

## Start

**1. Create the configuration and a key**, in a new, empty folder:

```bash
docker run --rm -v "$PWD:/etc/pulih" -w /etc/pulih indevid/pulih init
```

On Linux, if `id -u` doesn't print 1000, run `sudo chown 1000 .` first.

**Copy `pulih.key` to your password manager now.** It's the only thing that opens your backups.

**2. Say what to back up, and where to**, in `pulih.yaml`:
[a complete example](https://github.com/indev-id/pulih#your-first-backup).

**3. Start it** with this
[docker-compose.yml](https://github.com/indev-id/pulih/blob/main/docker-compose.yml) in the same folder:

```bash
docker compose up -d
```

```bash
docker compose exec pulih pulih check
```

## About the image

| | |
| --- | --- |
| Tags | `0.5.0` (exact), `0.5` (with fixes), `latest` |
| Platforms | `linux/amd64`, `linux/arm64` |
| Contains | Pulih, and the programs of PostgreSQL, MySQL, MariaDB and MongoDB |
| Security | Runs as user 1000, works read-only and without capabilities. No open port, except during `pulih link --serve` |

Pulih is at 0.x: commands and configuration can still change.

## Links

[Source and documentation](https://github.com/indev-id/pulih) ·
[Configuration](https://github.com/indev-id/pulih/blob/main/docs/configuration.md) ·
[Restore](https://github.com/indev-id/pulih/blob/main/docs/restore.md) ·
[Report a problem](https://github.com/indev-id/pulih/issues)

Free software under the GPL-3.0-or-later. Made by [Indev](https://indev.id/en), from Developer to
Developer.
