# Restore

Try it once before you need it: a backup that was never restored is only a hope.

## Put it back

```bash
pulih list shop-db
```

```bash
pulih restore shop-db-20261217T020000Z
```

With only the name, `pulih restore shop-db` takes the newest. Pulih shows what it will do and asks.

| Option | Meaning |
| --- | --- |
| `--to` | Another place: a database URL, a folder, a file, or the name of an S3 storage |
| `--overwrite` | Replace what is already there |
| `--from` | Take it from this storage |
| `--key` | The private key, when it isn't in the configuration |
| `--yes` | Don't ask, for scripts |

Pulih downloads the backup, checks it completely, and only then starts.

| Kind | When something goes wrong halfway | With `--overwrite` |
| --- | --- | --- |
| PostgreSQL, one database | Everything is as it was | Replaces what is in the backup, and leaves other tables alone |
| PostgreSQL, all databases | A part is restored | Not possible. Use a new, empty server |
| MySQL, MongoDB | A part is restored | Replaces what is in the backup |
| ClickHouse, Elasticsearch, Typesense | A part is restored. Typesense makes each collection again right before its documents, so the ones after a failure stay as they were | Replaces the tables, indices or collections that are in the backup |
| Algolia | Each index is as it was: it is filled anew and then replaces the old one in one step, so searches keep working. If one index fails, those before it are already replaced | Replaces the indices that are in the backup |
| Consul, Vault | Everything is as it was | Always needed, because it replaces everything |
| RabbitMQ | A part is restored | Adds to what is there |
| Redis | A part is restored | Empties the server first |
| SQLite | Everything is as it was | Replaces the file |
| Files, S3 | A part is restored | Replaces the same names, and leaves others alone |

**PostgreSQL, missing roles:** create them first, or leave owners and rights out. Everything after
`--` goes to `pg_restore`:

```bash
pulih restore shop-db --to postgres://me@localhost/test -- --no-owner --no-privileges
```

**All databases of PostgreSQL:** the user you connect with keeps the password of the new server.

**Vault:** afterwards, unseal it with the keys of the old server. For another one, put its token into the
URL: `--to https://:TOKEN@vault-2:8200`.

**etcd** only takes a snapshot back while it is stopped. Get the file with `pulih download`, and run this
on every member, with the options of your cluster:

```bash
etcdutl snapshot restore kubernetes.snapshot --data-dir /var/lib/etcd-new
```

**Redis:** if the server is too old for a data type, use `pulih download` and start a server with the
file as `dump.rdb`.

## On a new computer

You need the private key and access to the storage. Nothing else: no history, no old server.

1. Install Pulih, and write a `pulih.yaml` with the same `storage`
2. Run `pulih list`. It shows everything that is stored there
3. Run `pulih restore shop-db --to … --key pulih.key`

## Import it yourself

`pulih download shop-db` gives you the usual file of that program:

| Kind | File | Import with |
| --- | --- | --- |
| PostgreSQL | `.dump` | `pg_restore --dbname=shop shop.dump` |
| PostgreSQL, all databases | `.sql` | `psql -f all.sql postgres` |
| MySQL | `.sql` | `mariadb shop < shop.sql` |
| ClickHouse | `.sql` | `clickhouse-client --insert_allow_materialized_columns=1 --queries-file=stats.sql` |
| Consul | `.tgz` | `consul snapshot restore consul.tgz` |
| Vault | `.tgz` | `vault operator raft snapshot restore -force vault.tgz` |
| RabbitMQ | `.json` | `rabbitmqctl import_definitions queues.json` |
| Elasticsearch | `.ndjson` | The documents are in the format of `_bulk`, after the definitions of the indices |
| Typesense, Algolia | `.jsonl` | One JSON line for each definition, then the documents of each collection or index, each followed by a line that counts them |
| MongoDB | `.archive` | `mongorestore --archive=shop.archive` |
| Redis | `.rdb` | Start Redis with it as `dump.rdb` |
| SQLite | `.db` | Use it as it is |
| Files, S3 | `.tar` | `tar xf files.tar` |

## Without Pulih

A backup is a [zstd](https://facebook.github.io/zstd/) file inside an
[age](https://age-encryption.org) file. Keys of `pulih keygen` need age 1.3 or newer.

```bash
age -d -i pulih.key shop-db-20261217T020000Z.dump.zst.age | zstd -d > shop.dump
```

The small `.json` file beside each backup says what it is, and holds its checksum.
