# Configuration

Pulih reads `pulih.yaml` in the current folder, or `/etc/pulih/pulih.yaml`. Use another file with
`--config` or `PULIH_CONFIG`. After a change, run `pulih check` and restart `pulih watch`.

[Secrets](#secrets) · [Sources](#sources) · [Storage](#storage) · [Schedule](#schedule) ·
[Retention](#retention) · [Groups and tags](#groups-and-tags) · [Hooks](#hooks) ·
[Notifications](#notifications) · [Encryption](#encryption) · [Everything else](#everything-else)

## Secrets

Don't write passwords into the file. Any value can contain:

| Write | To get |
| --- | --- |
| `${NAME}` | An environment variable, or else a [systemd credential](security.md#credentials) of that name. Pulih doesn't start when it is missing |
| `${NAME:-default}` | The same, with a default |
| `${file:/run/secrets/db}` | The content of a file, such as a Docker or Kubernetes secret |

Give Pulih a database user that can only read. [Keeping passwords safe](security.md#credentials)
explains this and more.

In a URL, special characters in a password must be encoded: `@` is `%40`, `:` is `%3A`, `/` is `%2F`.

## Sources

```yaml
storage:
  disk: {type: local, path: backups}

backups:
  shop-db:
    source: {type: postgres, url: "postgres://me:secret@db/shop?sslmode=require"}
  whole-postgres:
    source: {type: postgres, url: "postgres://postgres:secret@db", all_databases: true}
  blog-db:
    source: {type: mysql, url: "mysql://me:secret@db/blog"}
  events:
    source: {type: mongodb, url: "mongodb://me:secret@mongo/events?authSource=admin"}
  cache:
    source: {type: redis, url: "rediss://:secret@redis:6379"}
  app:
    source: {type: sqlite, path: /srv/app/app.db}
  stats:
    source: {type: clickhouse, url: "https://me:secret@clickhouse:8443/stats"}
  search:
    source: {type: elasticsearch, url: "https://me:secret@search:9200", indices: ["shop-*"]}
  typesense:
    source: {type: typesense, url: "http://typesense:8108", api_key: "${TYPESENSE_API_KEY}"}
  algolia:
    source: {type: algolia, app_id: ABC123XYZ, api_key: "${ALGOLIA_API_KEY}", indices: ["shop*"]}
  kubernetes:
    source:
      type: etcd
      url: https://127.0.0.1:2379
      ca_file: /etc/kubernetes/pki/etcd/ca.crt
      cert_file: /etc/kubernetes/pki/etcd/healthcheck-client.crt
      key_file: /etc/kubernetes/pki/etcd/healthcheck-client.key
  secrets:
    source: {type: vault, url: "https://vault:8200", token: "${VAULT_TOKEN}"}
  services:
    source: {type: consul, url: "https://consul:8501", token: "${CONSUL_TOKEN}"}
  queues:
    source: {type: rabbitmq, url: "https://admin:secret@rabbitmq:15671"}
  uploads:
    source: {type: files, paths: [/srv/uploads], exclude: ["*.tmp", "**/node_modules"]}
  photos:
    source: {type: s3, bucket: photos, region: ap-southeast-3}
```

| `type` | Also called | What is saved | Needs |
| --- | --- | --- | --- |
| `postgres` | `postgresql` | One database, or all and their roles with `all_databases` | `pg_dump`, `pg_restore`, `psql`, at least as new as the server |
| `mysql` | `mariadb` | One database with views, triggers and procedures, or all with `all_databases`, but without the users | `mariadb-dump` and `mariadb`, or `mysqldump` and `mysql` |
| `mongodb` | `mongo` | One database, or all when the URL names none | `mongodump`, `mongorestore` |
| `redis` | `valkey` | Every database of the server | Nothing. The user needs the right to `SYNC` |
| `sqlite` | | One file, also while it is in use | Nothing |
| `clickhouse` | | One database, or all when the URL names none: tables, views and dictionaries | Nothing. The HTTP port, not the native one |
| `elasticsearch` | `opensearch` | Indices with settings, mappings, aliases and documents. All, or those in `indices` | Nothing. A login, or `api_key` |
| `typesense` | | Collections with schema and documents, and their aliases, synonyms, curations, stopwords and presets. All, or those in `collections` | Nothing. An `api_key` |
| `algolia` | | Indices with records, settings, synonyms and rules. Replicas of the chosen ones too. All, or those in `indices` | Nothing. An `api_key`, see below |
| `etcd` | | Everything, such as the state of Kubernetes | Nothing |
| `consul` | | Everything: keys, services, rules | Nothing. A `token` with management rights |
| `vault` | `openbao` | Everything, still sealed. Only with the raft storage | Nothing. A `token` that may read `sys/storage/raft/snapshot` |
| `rabbitmq` | | Users, queues, exchanges and policies, but **no messages** | Nothing. The management plugin, and an administrator |
| `files` | `folder`, `snapshot` | Files and folders with their permissions, links, ACLs and attributes. `one_filesystem: true` leaves out what is mounted inside | Nothing |
| `s3` | | Every object with its content type and metadata | Nothing. The same settings as [S3 storage](#s3) |
| `command` | | What a program prints | That program |

The Docker image contains all of these programs.

**Docker databases without open ports:** `container: name` uses the programs inside that container.
It works for `postgres` and `mysql`, when Pulih runs on the same computer outside Docker.

**More options for the dump program**, for `postgres`, `mysql` and `mongodb`:

```yaml
storage:
  disk: {type: local, path: backups}

backups:
  shop-db:
    source:
      type: postgres
      url: postgres://me@db/shop
      options: ["--exclude-table-data=sessions"]
```

**Good to know**

- Many hosted Redis services don't allow `SYNC`. `pulih check` tells you.
- Files are read one after the other. If programs change them meanwhile, take a snapshot in a
  [hook](#hooks).
- Every backup of a bucket is complete, so a large one costs time and traffic.
- ClickHouse and Elasticsearch are read table after table, and index after index. What changes
  meanwhile may be in one and not in the other. For many terabytes, use their own backups to S3.
- Elasticsearch: data streams, templates and users aren't saved. You get a warning about data streams.
- Search indices are often built from your database. A backup still helps when building them again
  takes hours, or when they hold what the database doesn't, such as synonyms and rules.
- Typesense: API keys and analytics rules aren't saved, because Typesense doesn't show keys again.
  With `collections`, only the synonym and curation sets that those collections use are saved, and
  all stopwords and presets, because any search may use them. Collections that reference others
  are restored after them.
- Algolia: for backups, a key with only `listIndexes`, `browse` and `settings` is enough. A restore
  needs the admin key. Give it only then, for example `ALGOLIA_API_KEY=… pulih restore algolia`.
  Algolia shows attributes in `unretrievableAttributes` only to the admin key. If an index has them,
  back it up with the admin key, or they are missing from the backup. Pulih warns about this.
  Records count as operations in your plan, both when they are read and when they are restored.
- All that are reached over `https://` take a `ca_file`, if their certificate isn't a public one.

### Part of a bucket

A big bucket takes long to copy every night. Choose what matters:

```yaml
storage:
  disk: {type: local, path: backups}

backups:
  invoices:
    source:
      type: s3
      bucket: shop-files
      prefixes: [invoices/, contracts/]    # only these folders
      exclude: ["*.tmp", "cache/**"]       # and not these
  photos-recent:
    schedule: "0 2 * * *"                  # every night, small
    source: {type: s3, bucket: photos, newer_than: 7d}
  photos-all:
    schedule: "0 3 1 * *"                  # once a month, everything
    source: {type: s3, bucket: photos}
```

| Setting | Meaning |
| --- | --- |
| `prefixes` | Only keys that start with one of these. Instead of `prefix`. Pulih lists only these parts, so the rest of the bucket costs nothing |
| `exclude` | Keys to leave out. `*.tmp` means at any depth, a pattern with a slash means from the start of the key |
| `newer_than` | Only objects changed in this time, such as `7d`, `12w` or `52w` |

With `newer_than`, older objects are in no backup, and `pulih check` reminds you of that. That is
fine when you chose it, for example because the whole bucket is too big to keep twice. If you want
everything safe, add a complete backup less often, like `photos-all` above. Each backup can be
restored on its own, and a restore leaves objects that aren't in it alone.

### Any command

For everything else, such as LDAP, files on another server, or a hosted service. `restore` gets the
backup on its standard input.

```yaml
storage:
  disk: {type: local, path: backups}

backups:
  directory:
    source:
      type: command
      run: [slapcat, -n, "1"]
      restore: [slapadd, -n, "1"]
      extension: ldif
  other-server:
    source:
      type: command
      run: [ssh, web-2, "tar -C /srv -c uploads"]
      extension: tar
```

**A whole server:** see [its own page](server.md).

**Docker volumes:** mount them into the container of Pulih, read-only, and save them as `files`.

## Storage

Name as many as you like. Every backup goes to all of them, unless it has its own `to`. If one is
down, the others still get it, and you are told.

### S3

```yaml
storage:
  amazon:
    type: s3
    bucket: my-backups
    region: ap-southeast-3
    prefix: office
    storage_class: STANDARD_IA
  r2:
    type: s3
    endpoint: https://ACCOUNT.r2.cloudflarestorage.com
    region: auto
    bucket: my-backups
    access_key_id: ${file:/run/secrets/r2_key}
    secret_access_key: ${file:/run/secrets/r2_secret}
    object_lock_days: 14
```

| Setting | Meaning |
| --- | --- |
| `access_key_id`, `secret_access_key` | Without them, Pulih uses the AWS environment variables, or the role of the pod or machine |
| `endpoint` | For anything but Amazon. `https://`, except in a private network |
| `path_style` | `false` puts the bucket into the host name. The default fits most services |
| `object_lock_days` | Nobody can delete a backup for so many days, not even with your keys. The bucket must be created with object lock |

The key needs to list, read, write and delete objects.

### Folder

A folder on this computer, a USB disk or a network share. It must exist: when a disk isn't mounted,
Pulih stops instead of filling the wrong one.

```yaml
storage:
  nas: {type: local, path: /mnt/nas/backups}
```

### Another server

Anything with SSH and SFTP. The folder must exist there.

```yaml
storage:
  server:
    type: sftp
    host: backup.example.com
    user: pulih
    path: /srv/backups
    identity_file: /etc/pulih/ssh_key
    known_hosts: /etc/pulih/known_hosts
```

The host key must be known, because otherwise somebody else could answer. Compare what this prints
with the real server:

```bash
ssh-keyscan backup.example.com >> known_hosts
```

### Google Drive, OneDrive and others

Pulih uses [rclone](https://rclone.org), which knows
[dozens of services](https://rclone.org/overview/): Google Drive, OneDrive, Dropbox, Box, pCloud,
WebDAV, SMB and more. It's in the Docker image. Without Docker, [install it](https://rclone.org/install/).

```yaml
storage:
  drive:
    type: rclone
    remote: "gdrive:backups/pulih"     # name in rclone, then the folder
    config_file: /data/rclone.conf     # the login that rclone made
    keep: {daily: 7, weekly: 4}
```

| Setting | Meaning |
| --- | --- |
| `remote` | The name you gave it in `rclone config`, a colon, and a folder. The folder is created |
| `config_file` | Where rclone keeps the login. Without it, rclone looks in its usual place |

**Sign in once.** Give the remote a name such as `gdrive`, and choose your service:

```bash
docker compose run --rm --entrypoint rclone pulih config --config /data/rclone.conf
```

A server has no browser, so answer `n` when rclone asks to use one. It then shows a command to run on
your own computer. Without Docker, run `rclone config` as the user that runs Pulih. Keep the file in
the data folder, because rclone writes a renewed login into it. Whoever has the file can use your
drive. Then run `pulih check`.

**Good to know**

- **Google Drive needs your own client ID.** The one built into rclone is being switched off, and
  until then it is slow and often refuses to work, because everybody shares its limits.
  [Create one](https://rclone.org/drive/#making-your-own-client-id), and set its app to "In
  production": in "Testing", Google ends the login after 7 days.
- Use it as a second place, next to S3 or another server. A login can end, for example after a new
  password, and there is no [object lock](security.md#object-lock). When it ends, you are told. To sign
  in again, use the command above with `config reconnect gdrive:` instead of `config`.
- Many services move deleted files to a trash that still counts. For Google Drive, `use_trash = false`
  in the configuration of rclone deletes them at once.
- Google's service accounts have no space of their own. They need a shared drive.

## Schedule

`schedule` is a cron expression of five fields, in `timezone`. `manual` means only when you run
`pulih backup`. After a restart, a missed backup is made up for at once.

## Retention

`keep` has `last`, `hourly`, `daily`, `weekly`, `monthly`, `yearly` and `within` (such as `14d`). A
backup stays when any of them wants it. `keep: all` never deletes. The most specific one wins: the
backup, then the storage, then `defaults`.

The default is `{last: 3, daily: 7, weekly: 4, monthly: 6}`. Pulih deletes old backups only

- after a new one was stored in the same place,
- when the new one isn't suddenly less than half the size, which can mean that data was lost. You
  get a warning then, and can run `pulih prune` yourself,
- and never the newest one.

## Groups and tags

```yaml
storage:
  disk: {type: local, path: backups}

backups:
  shop-db:
    group: shop
    tags: [production, customer-a]
    source: {type: sqlite, path: shop.db}
```

They are stored with each backup, so they are still known on another computer. `backup`, `status`,
`monitor` and `list` take `--group`, `list` also takes `--tag`, and each notification channel can have
its own `groups`.

## Hooks

`before` runs first, and the backup only starts if it succeeds. `after` always runs. This example
saves a ZFS snapshot instead of files that still change:

```yaml
storage:
  disk: {type: local, path: backups}

backups:
  data:
    before: [zfs, snapshot, tank/data@pulih]
    source: {type: files, paths: [/tank/data/.zfs/snapshot/pulih]}
    after: [zfs, destroy, tank/data@pulih]
```

## Notifications

Every message starts with "Pulih:". `on` says what a channel hears about:

| `on` | When | Default |
| --- | --- | --- |
| `success` | After each backup that worked | On |
| `failure` | When a backup fails, isn't stored everywhere, or a check finds it broken | On |
| `report` | Once a day, how every backup went in the last 24 hours | Off |

Many backups a day can make a busy channel. `on: [failure, report]` is quieter: one report a day,
and a message at once only when something is wrong. The report comes at 18:00 in your `timezone`;
`report_schedule` changes that. `pulih report` shows it now, and `pulih report --send` sends it.
In Slack and email, the report is a table: status, backup, server, where the last backup is
stored, how many of the tries in 24 hours made one, when the last one was, and why one failed.

A backup can have a `note`, shown in its messages, such as who owns it or where its runbook is. It
is plain text, so `@name` doesn't call anybody.

In Slack, a failure calls the whole channel with `@channel`, so it isn't missed among quiet
messages. So does a daily report with a failure in it. Successes and reports where all went well
call nobody. `mention` changes who is called:

| `mention` | Who is called |
| --- | --- |
| `channel` | Everyone in the channel. The default |
| `here` | Only those online now |
| `U012ABCDEF` | One person, by their Slack member ID |
| `S012ABCDEF` | A user group, such as an on-call group |
| `none` | Nobody |

A member ID is in the person's Slack profile, under ⋮ → Copy member ID.

Test every channel with `pulih test-notify`.

```yaml
storage:
  disk: {type: local, path: backups}

backups:
  shop:
    source: {type: postgres, url: "${SHOP_DATABASE_URL}"}
    note: "Owner: Dina. Runbook: https://wiki.example.com/shop-restore"

report_schedule: "0 8 * * *"   # each morning instead

notifications:
  - type: slack
    webhook_url: ${SLACK_WEBHOOK_URL}
    on: [failure, report]
    mention: here       # instead of @channel
  - type: discord
    webhook_url: ${DISCORD_WEBHOOK_URL}
  - type: telegram
    bot_token: ${TELEGRAM_TOKEN}
    chat_id: -1001234567890
  - type: email
    host: smtp.example.com
    username: pulih
    password: ${SMTP_PASSWORD}
    from: pulih@example.com
    to: [ops@example.com]
  - type: webhook
    url: https://example.com/backups
    headers: {authorization: "Bearer ${HOOK_TOKEN}"}

ping_url: https://hc-ping.com/your-id
```

A webhook gets JSON with `event` (`success`, `failure` or `report`), `title`, `server`, `backup`,
`group`, `tags`, `error`, `warnings`, `note` and `run`. A report has `report` instead: for each
backup `backup`, `group`, `made`, `tries`, `failed`, `size`, `last_problem`, `last_backup` and
`stored_in`. A channel with `groups` sees
only those backups in it.

**If Pulih itself stops, it can't tell you.** Set `ping_url` to an uptime service such as
healthchecks.io. It is requested every minute while `pulih watch` works.

## Encryption

```yaml
encryption:
  recipients_file: pulih.pub
  recipients:
    - age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kudm8s4hqvhkyfu
  key_file: pulih.key
```

Each matching private key can open the backups, so a second person can have their own. `key_file` is
only needed to restore and verify. [Why you may want to leave it out](security.md#the-private-key).

`enabled: false` switches encryption off. Everybody who gets a file can read it then.

## Everything else

```yaml
server: web-1
timezone: Asia/Jakarta
data_dir: /var/lib/pulih
work_dir: /mnt/big/pulih
parallel: 2
verify_schedule: "0 5 * * 0"

storage:
  disk: {type: local, path: backups}

defaults:
  schedule: "30 1 * * *"
  to: [disk]
  timeout: 6h
  retries: 2
  compression: 3
```

| Setting | Meaning | Default |
| --- | --- | --- |
| `server` | Name in notifications | The host name |
| `data_dir` | History and locks, not backups | `PULIH_DATA_DIR`, or `.pulih` beside the configuration |
| `work_dir` | A backup waits here, encrypted, until it is uploaded. Needs space for the largest one | Inside `data_dir` |
| `parallel` | Backups at the same time | 1 |
| `verify_schedule` | When to download the newest backups and check them | Never |
| `report_schedule` | When the daily report goes to channels with `report` in `on` | `0 18 * * *` |
| `timeout` | A backup that takes longer is stopped | `6h` |
| `retries` | How often a failed backup or upload is tried again | 2 |
| `compression` | 1 is fast, 19 is small | 3 |

`schedule`, `to`, `keep`, `timeout`, `retries` and `compression` can also be set for a single backup.
